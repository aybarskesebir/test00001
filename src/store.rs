//! Diskte duran her şey: kimlik anahtarı, ayarlar, odalar, mesaj geçmişi.

use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use iroh::SecretKey;
use serde::{Deserialize, Serialize};

use crate::proto::{Body, ChatMsg, PeerId, RoomId};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Noise {
    Off,
    Normal,
    Strong,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Quality {
    /// 4K 60'a kadar, bağlantı ne kaldırırsa
    Auto,
    Q1440,
    Q1080,
    /// Yavaş internet
    Low,
}

impl Quality {
    pub fn cap(self) -> (u32, u32) {
        match self {
            Quality::Auto => (2160, 60),
            Quality::Q1440 => (1440, 60),
            Quality::Q1080 => (1080, 60),
            Quality::Low => (720, 30),
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Quality::Auto => "Otomatik (4K 60'a kadar)",
            Quality::Q1440 => "1440p 60",
            Quality::Q1080 => "1080p 60",
            Quality::Low => "720p 30 (yavaş internet)",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub name: String,
    pub hue: u8,
    pub input: Option<String>,
    pub output: Option<String>,
    pub camera: Option<String>,
    pub noise: Noise,
    pub echo: bool,
    pub agc: bool,
    pub in_gain: f32,
    pub out_gain: f32,
    pub quality: Quality,
    pub share_audio: bool,
    pub sounds: bool,
    pub peer_gain: BTreeMap<String, f32>,
    /// Kendi aktarma sunucun varsa adresi
    pub relay: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            name: String::new(),
            hue: rand::random(),
            input: None,
            output: None,
            camera: None,
            noise: Noise::Normal,
            echo: true,
            agc: true,
            in_gain: 1.0,
            out_gain: 1.0,
            quality: Quality::Auto,
            share_audio: true,
            sounds: true,
            peer_gain: BTreeMap::new(),
            relay: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Member {
    pub name: String,
    pub hue: u8,
    pub relay: Option<String>,
    #[serde(default)]
    pub left: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoomRec {
    pub secret: String,
    pub name: String,
    pub members: BTreeMap<String, Member>,
    /// En son okunan mesajın zamanı
    #[serde(default)]
    pub read_ts: i64,
}

pub struct Store {
    pub dir: PathBuf,
}

/// Yarım kalan yazma dosyayı bozmasın diye önce yanına yaz, sonra üstüne taşı.
fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = fs::File::create(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

impl Store {
    pub fn default_dir() -> PathBuf {
        if let Ok(d) = std::env::var("TELSIZ_DIR") {
            return d.into();
        }
        dirs::data_dir().unwrap_or_else(|| ".".into()).join("Telsiz")
    }

    pub fn open(dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(dir.join("files")).with_context(|| format!("{} açılamadı", dir.display()))?;
        fs::create_dir_all(dir.join("log"))?;
        Ok(Self { dir })
    }

    pub fn key(&self) -> Result<SecretKey> {
        let p = self.dir.join("kimlik.key");
        match fs::read(&p) {
            Ok(b) => {
                let b: [u8; 32] = b.as_slice().try_into().context("kimlik.key bozuk")?;
                Ok(SecretKey::from_bytes(&b))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let k = SecretKey::generate();
                write_atomic(&p, &k.to_bytes())?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&p, fs::Permissions::from_mode(0o600))?;
                }
                Ok(k)
            }
            Err(e) => Err(e.into()),
        }
    }

    pub fn config(&self) -> Config {
        fs::read(self.dir.join("ayarlar.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save_config(&self, c: &Config) -> Result<()> {
        write_atomic(&self.dir.join("ayarlar.json"), &serde_json::to_vec_pretty(c)?)
    }

    pub fn rooms(&self) -> Vec<RoomRec> {
        let p = self.dir.join("odalar.json");
        match fs::read(&p) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                log::error!("odalar.json okunamadı: {e}");
                // Üstüne boş liste yazıp odaları kaybetmeyelim.
                let _ = fs::copy(&p, p.with_extension("bozuk"));
                vec![]
            }),
            Err(_) => vec![],
        }
    }

    pub fn save_rooms(&self, r: &[RoomRec]) -> Result<()> {
        write_atomic(&self.dir.join("odalar.json"), &serde_json::to_vec_pretty(r)?)
    }

    pub fn file_path(&self, hash: &[u8; 32], name: &str) -> PathBuf {
        let ext = Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or("bin");
        self.dir
            .join("files")
            .join(format!("{}.{}", data_encoding::HEXLOWER.encode(&hash[..16]), ext.to_lowercase()))
    }

    pub fn shares(&self) -> BTreeMap<String, PathBuf> {
        fs::read(self.dir.join("dosyalar.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save_shares(&self, m: &BTreeMap<String, PathBuf>) -> Result<()> {
        write_atomic(&self.dir.join("dosyalar.json"), &serde_json::to_vec(m)?)
    }

    fn log_path(&self, r: &RoomId) -> PathBuf {
        self.dir.join("log").join(r.hex())
    }

    pub fn load_log(&self, r: &RoomId) -> Vec<ChatMsg> {
        let mut out = vec![];
        let mut b = vec![];
        if fs::File::open(self.log_path(r)).and_then(|mut f| f.read_to_end(&mut b)).is_err() {
            return out;
        }
        let mut s = &b[..];
        while s.len() >= 4 {
            let n = u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as usize;
            let Some(body) = s.get(4..4 + n) else { break };
            match postcard::from_bytes(body) {
                Ok(m) => out.push(m),
                Err(e) => log::warn!("bozuk mesaj kaydı: {e}"),
            }
            s = &s[4 + n..];
        }
        if !s.is_empty() {
            // Son kayıt yarım kalmış (çökme, elektrik). Kırp ki sonrakiler düzgün eklensin.
            let good = (b.len() - s.len()) as u64;
            if let Ok(f) = fs::OpenOptions::new().write(true).open(self.log_path(r)) {
                let _ = f.set_len(good);
            }
        }
        out
    }

    pub fn append_log(&self, r: &RoomId, msgs: &[ChatMsg]) -> Result<()> {
        let mut buf = vec![];
        for m in msgs {
            let b = postcard::to_stdvec(m)?;
            buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
            buf.extend_from_slice(&b);
        }
        fs::OpenOptions::new().create(true).append(true).open(self.log_path(r))?.write_all(&buf)?;
        Ok(())
    }

    pub fn drop_log(&self, r: &RoomId) {
        let _ = fs::remove_file(self.log_path(r));
    }
}

/// Bir odanın mesajları. Yazar başına sıra numarası boşluksuz ilerler, böylece
/// "bende şuraya kadar var" demek eksikleri bulmaya yeter.
#[derive(Default, Clone)]
pub struct Log {
    pub msgs: Vec<ChatMsg>,
    pub heads: BTreeMap<PeerId, u64>,
    pub deleted: std::collections::HashSet<(PeerId, u64)>,
}

impl Log {
    pub fn from_disk(v: Vec<ChatMsg>) -> Self {
        let mut l = Log::default();
        for m in v {
            l.insert(m);
        }
        l
    }

    /// Sıradaki mesajsa ekler. Zaten varsa ya da arada boşluk varsa `false`.
    pub fn insert(&mut self, m: ChatMsg) -> bool {
        let head = self.heads.entry(m.author).or_insert(0);
        if m.seq != *head + 1 {
            return false;
        }
        *head = m.seq;
        if let Body::Delete(s) = m.body {
            self.deleted.insert((m.author, s));
        }
        // Çoğu mesaj sona eklenir; geç gelen eski mesaj zamanına göre yerine girer.
        let at = self.msgs.iter().rposition(|x| (x.ts, x.author, x.seq) < (m.ts, m.author, m.seq)).map_or(0, |i| i + 1);
        self.msgs.insert(at, m);
        true
    }

    pub fn heads_vec(&self) -> Vec<(PeerId, u64)> {
        self.heads.iter().map(|(k, v)| (*k, *v)).collect()
    }

    pub fn missing_for(&self, heads: &[(PeerId, u64)]) -> Vec<ChatMsg> {
        let h: BTreeMap<_, _> = heads.iter().copied().collect();
        let mut v: Vec<_> =
            self.msgs.iter().filter(|m| m.seq > h.get(&m.author).copied().unwrap_or(0)).cloned().collect();
        v.sort_by_key(|m| (m.author, m.seq));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_syncs_and_orders() {
        let (a, b) = (SecretKey::generate(), SecretKey::generate());
        let r = RoomId([3; 16]);
        let t = |s: &str| Body::Text(s.into());
        let mut x = Log::default();
        let mut y = Log::default();
        for i in 1..=5 {
            assert!(x.insert(ChatMsg::new(&r, &a, i, i as i64 * 10, t("a"))));
            assert!(y.insert(ChatMsg::new(&r, &b, i, i as i64 * 10 + 5, t("b"))));
        }
        assert!(!x.insert(ChatMsg::new(&r, &a, 9, 1, t("boşluk"))));
        for m in y.missing_for(&x.heads_vec()) {
            assert!(x.insert(m));
        }
        for m in x.missing_for(&y.heads_vec()) {
            assert!(y.insert(m));
        }
        assert_eq!(x.msgs.len(), 10);
        assert!(x.msgs.windows(2).all(|w| w[0].ts <= w[1].ts));
        assert!(x.missing_for(&y.heads_vec()).is_empty());
    }

    #[test]
    fn torn_write_does_not_lose_history() {
        let d = std::env::temp_dir().join(format!("telsiz-t-{}", rand::random::<u64>()));
        let s = Store::open(d.clone()).unwrap();
        let k = s.key().unwrap();
        assert_eq!(k.to_bytes(), s.key().unwrap().to_bytes());
        let r = RoomId([4; 16]);
        let m = |i| ChatMsg::new(&r, &k, i, i as i64, Body::Text(format!("{i}")));
        s.append_log(&r, &[m(1), m(2)]).unwrap();
        let p = s.log_path(&r);
        let mut f = fs::OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(&[200, 0, 0, 0, 1, 2, 3]).unwrap();
        assert_eq!(s.load_log(&r).len(), 2);
        s.append_log(&r, &[m(3)]).unwrap();
        assert_eq!(s.load_log(&r).len(), 3);
        fs::remove_dir_all(d).unwrap();
    }
}
