//! Eşler arası konuşulan dil. Kontrol mesajları tek bir çift yönlü akıştan,
//! ses datagramlardan, her görüntü karesi kendi tek yönlü akışından gider.
//!
//! Enum'lara yeni seçenek SADECE sona eklenir: eski sürümler tanımadığı
//! mesajı atlar, kopmaz.

use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};

pub type PeerId = EndpointId;

pub const ALPN: &[u8] = b"telsiz/1";
pub const VERSION: u16 = 1;
pub const MAX_CTRL: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RoomId(pub [u8; 16]);

impl RoomId {
    pub fn of(secret: &[u8; 16]) -> Self {
        let h = blake3::derive_key("telsiz 2026 room id", secret);
        let mut o = [0; 16];
        o.copy_from_slice(&h[..16]);
        Self(o)
    }
    pub fn hex(&self) -> String {
        data_encoding::HEXLOWER.encode(&self.0)
    }
}

impl std::fmt::Debug for RoomId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "room:{}", &self.hex()[..8])
    }
}

/// "Bu odanın gizli anahtarını biliyorum" kanıtı. Bağlantıya ve gönderene
/// kilitli olduğu için başkasına tekrar oynatılamaz.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoomProof {
    pub room: RoomId,
    pub proof: [u8; 32],
}

pub fn make_proof(secret: &[u8; 16], channel: &[u8; 32], who: &PeerId) -> [u8; 32] {
    let key = blake3::derive_key("telsiz 2026 room proof", secret);
    let mut h = blake3::Hasher::new_keyed(&key);
    h.update(channel);
    h.update(who.as_bytes());
    *h.finalize().as_bytes()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Kind {
    Screen,
    Camera,
}

impl Kind {
    pub const ALL: [Kind; 2] = [Kind::Screen, Kind::Camera];
    pub fn idx(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Codec {
    H264,
    Hevc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamInfo {
    pub epoch: u32,
    pub audio: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceState {
    pub room: Option<RoomId>,
    pub muted: bool,
    pub deaf: bool,
    pub screen: Option<StreamInfo>,
    pub camera: Option<StreamInfo>,
}

impl VoiceState {
    pub fn stream(&self, k: Kind) -> Option<StreamInfo> {
        match k {
            Kind::Screen => self.screen,
            Kind::Camera => self.camera,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemberInfo {
    pub id: PeerId,
    pub name: String,
    pub hue: u8,
    pub relay: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMeta {
    pub name: String,
    pub size: u64,
    pub hash: [u8; 32],
    /// Görselse boyutları
    pub image: Option<(u32, u32)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Body {
    Text(String),
    File(FileMeta),
    /// Kendi mesajını silme (sıra numarası)
    Delete(u64),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatMsg {
    pub author: PeerId,
    /// Yazarın bu odadaki kaçıncı mesajı; 1'den başlar, boşluksuz artar.
    pub seq: u64,
    pub ts: i64,
    pub body: Body,
    pub sig: Signature,
}

impl ChatMsg {
    fn signed(room: &RoomId, author: &PeerId, seq: u64, ts: i64, body: &Body) -> Vec<u8> {
        postcard::to_stdvec(&("telsiz-msg", room, author, seq, ts, body)).unwrap_or_default()
    }
    pub fn new(room: &RoomId, key: &SecretKey, seq: u64, ts: i64, body: Body) -> Self {
        let author = key.public();
        let sig = key.sign(&Self::signed(room, &author, seq, ts, &body));
        Self { author, seq, ts, body, sig }
    }
    pub fn verify(&self, room: &RoomId) -> bool {
        self.author
            .verify(&Self::signed(room, &self.author, self.seq, self.ts, &self.body), &self.sig)
            .is_ok()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Ctrl {
    Hello {
        ver: u16,
        session: u64,
        name: String,
        hue: u8,
        hevc: bool,
        rooms: Vec<RoomProof>,
    },
    /// Sonradan oda eklenince
    Proofs(Vec<RoomProof>),
    RoomInfo {
        room: RoomId,
        name: String,
        members: Vec<MemberInfo>,
    },
    Profile {
        name: String,
        hue: u8,
    },
    Voice(VoiceState),
    /// Hangi yazardan kaça kadar mesajım var
    Have {
        room: RoomId,
        heads: Vec<(PeerId, u64)>,
    },
    Msgs {
        room: RoomId,
        msgs: Vec<ChatMsg>,
    },
    Typing {
        room: RoomId,
    },
    Watch {
        kind: Kind,
        on: bool,
    },
    NeedKey {
        kind: Kind,
    },
    FileReq {
        hash: [u8; 32],
        offset: u64,
    },
    FileNone {
        hash: [u8; 32],
    },
    Leave {
        room: RoomId,
    },
    /// Bilgisayarım bu yayını çözmeye yetişemiyor, küçült
    Slow {
        kind: Kind,
    },
}

/// Tek yönlü akışların ilk baytı.
pub const UNI_VIDEO: u8 = 1;
pub const UNI_FILE: u8 = 2;

/// Datagramların ilk baytı.
pub const DG_VOICE: u8 = 1;
pub const DG_SCREEN_AUDIO: u8 = 2;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct VideoHead {
    pub kind: Kind,
    pub epoch: u32,
    pub seq: u32,
    pub key: bool,
    pub codec: Codec,
    pub w: u16,
    pub h: u16,
    pub ts_us: u64,
}

/// Davet kodu: `telsiz-` + base32. İçinde odanın anahtarı ve daveti atanın
/// kimliği var; kodu bilen odaya girer.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Invite {
    pub secret: [u8; 16],
    pub name: String,
    pub host: PeerId,
    pub relay: Option<String>,
}

const PREFIX: &str = "telsiz-";

impl Invite {
    pub fn encode(&self) -> String {
        let mut b = postcard::to_stdvec(self).unwrap_or_default();
        let sum = blake3::hash(&b);
        b.extend_from_slice(&sum.as_bytes()[..2]);
        format!("{PREFIX}{}", data_encoding::BASE32_NOPAD.encode(&b).to_lowercase())
    }
    pub fn decode(s: &str) -> Option<Self> {
        // Mesajlaşma uygulamaları araya boşluk, tırnak, satır sonu sokabiliyor.
        let s: String = s.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
        let s = s.to_lowercase();
        let at = s.find(PREFIX)?;
        let body = &s[at + PREFIX.len()..];
        // Kodun ardına yapışan lafları ("... hadi gel") sondan kırparak dene.
        (0..=48.min(body.len())).find_map(|cut| Self::decode_exact(&body[..body.len() - cut]))
    }
    fn decode_exact(body: &str) -> Option<Self> {
        let b = data_encoding::BASE32_NOPAD.decode(body.to_uppercase().as_bytes()).ok()?;
        let (b, sum) = b.split_at_checked(b.len().checked_sub(2)?)?;
        if &blake3::hash(b).as_bytes()[..2] != sum {
            return None;
        }
        postcard::from_bytes(b).ok()
    }
}

/// Uzunluk önekli postcard çerçevesi.
pub fn frame(msg: &Ctrl) -> Vec<u8> {
    let body = postcard::to_stdvec(msg).unwrap_or_default();
    let mut o = Vec::with_capacity(body.len() + 4);
    o.extend_from_slice(&(body.len() as u32).to_le_bytes());
    o.extend_from_slice(&body);
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_survives_messenger_mangling() {
        let k = SecretKey::generate();
        let i = Invite {
            secret: [7; 16],
            name: "Bizim ev 🏠".into(),
            host: k.public(),
            relay: Some("https://euc1-1.relay.n0.iroh.link./".into()),
        };
        let s = i.encode();
        let messy = format!("  gel buraya: \"{}\n{}\" hadi bekliyom", &s[..40], &s[40..].to_uppercase());
        // Önündeki laf da dahil yapıştırılsa bile çözülmeli.
        let d = Invite::decode(&messy).expect("decode");
        assert_eq!(d.name, i.name);
        assert_eq!(d.secret, i.secret);
        assert_eq!(d.host, i.host);
        assert!(Invite::decode("telsiz-abcd").is_none());
        assert!(Invite::decode("").is_none());
        let mut broken = s.clone().into_bytes();
        broken[30] = if broken[30] == b'a' { b'b' } else { b'a' };
        assert!(Invite::decode(std::str::from_utf8(&broken).unwrap()).is_none());
    }

    #[test]
    fn signature_binds_room_and_text() {
        let k = SecretKey::generate();
        let r = RoomId([1; 16]);
        let mut m = ChatMsg::new(&r, &k, 1, 5, Body::Text("selam".into()));
        assert!(m.verify(&r));
        assert!(!m.verify(&RoomId([2; 16])));
        m.body = Body::Text("başka".into());
        assert!(!m.verify(&r));
    }
}
