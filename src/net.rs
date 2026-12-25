//! Bağlantı katmanı: arkadaşlara doğrudan, uçtan uca şifreli QUIC hattı.
//!
//! iroh iki tarafın modemini aynı anda delip doğrudan yol açar; açamazsa
//! aktarma sunucusundan geçer (o da şifreyi göremez).

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use iroh::{
    Endpoint, EndpointAddr, RelayMode, RelayUrl, SecretKey, TransportAddr,
    endpoint::{ConnectOptions, Connection, QuicTransportConfig, RecvStream, SendStream, VarInt, presets},
};
use parking_lot::Mutex;
use tokio::{
    io::AsyncWriteExt,
    sync::mpsc::{self, UnboundedReceiver, UnboundedSender},
    time::timeout,
};

use crate::{
    audio::Audio,
    cc::{Factory, Floor},
    proto::{ALPN, Ctrl, Kind, MAX_CTRL, PeerId, RoomId, RoomProof, UNI_FILE, UNI_VIDEO, VERSION, VideoHead, frame, make_proof},
    video::receiver::Receiver,
};

pub enum Ev {
    Linked(Link),
    Ctrl(PeerId, u64, Ctrl),
    Closed(PeerId, u64),
    DialFailed(PeerId, String),
    FileDone([u8; 32], std::result::Result<PathBuf, String>),
}

/// El sıkışmada kendimizi tanıtmak için gerekenler; çekirdek güncel tutar.
#[derive(Default)]
pub struct Me {
    pub name: String,
    pub hue: u8,
    pub session: u64,
    pub hevc: bool,
    pub rooms: HashMap<RoomId, [u8; 16]>,
}

pub struct Link {
    pub id: u64,
    pub peer: PeerId,
    pub conn: Connection,
    pub tx: UnboundedSender<Ctrl>,
    pub dialed_by_me: bool,
    pub session: u64,
    pub name: String,
    pub hue: u8,
    pub hevc: bool,
    pub floor: Arc<Floor>,
    channel: [u8; 32],
    proofs: Vec<RoomProof>,
}

impl Link {
    pub fn send(&self, c: Ctrl) {
        let _ = self.tx.send(c);
    }
    pub fn learn_proofs(&mut self, p: Vec<RoomProof>) {
        for x in p.into_iter().take(256) {
            self.proofs.retain(|y| y.room != x.room);
            self.proofs.push(x);
        }
    }
    /// Karşı taraf bu odanın anahtarını gerçekten biliyor mu?
    pub fn in_room(&self, room: &RoomId, secret: &[u8; 16]) -> bool {
        self.proofs.iter().any(|p| p.room == *room && p.proof == make_proof(secret, &self.channel, &self.peer))
    }
    pub fn proof(&self, me: &PeerId, room: RoomId, secret: &[u8; 16]) -> RoomProof {
        RoomProof { room, proof: make_proof(secret, &self.channel, me) }
    }
}

/// Süren bir indirme.
pub struct Transfer {
    pub size: u64,
    pub done: AtomicU64,
    pub part: PathBuf,
    pub dest: PathBuf,
    pub active: AtomicBool,
}

pub type Receivers = Arc<Mutex<HashMap<(PeerId, Kind), Arc<Receiver>>>>;
pub type Transfers = Arc<Mutex<HashMap<[u8; 32], Arc<Transfer>>>>;

#[derive(Clone)]
pub struct Net {
    pub ep: Endpoint,
    pub me: Arc<Mutex<Me>>,
    pub ev: UnboundedSender<Ev>,
    pub audio: Audio,
    pub receivers: Receivers,
    pub transfers: Transfers,
    /// Bilinen doğrudan adresler (aynı ev ağı, testler)
    pub hints: Arc<Mutex<HashMap<PeerId, Vec<SocketAddr>>>>,
    pub local_only: bool,
}

static NEXT: AtomicU64 = AtomicU64::new(1);

// Cubic her kayıp paketi tıkanıklık sayıp hızı yarıya indirir; Wi-Fi ve uzak
// hatlarda %1 kayıpla 20 Mbps'lik hattı 0,5 Mbps'e düşürüyor (ölçtük).
fn transport(floor: Arc<Floor>) -> QuicTransportConfig {
    let mb = |n: u32| VarInt::from_u32(n * 1024 * 1024);
    QuicTransportConfig::builder()
        .max_idle_timeout(Some(VarInt::from_u32(12_000).into()))
        .keep_alive_interval(Duration::from_secs(3))
        .max_concurrent_uni_streams(VarInt::from_u32(4096))
        .max_concurrent_bidi_streams(VarInt::from_u32(8))
        .stream_receive_window(mb(12))
        .receive_window(mb(24))
        .send_window(24 * 1024 * 1024)
        .congestion_controller_factory(Arc::new(Factory(floor)))
        .datagram_receive_buffer_size(Some(512 * 1024))
        // Hat dolduysa bayat ses paketini bekletmek yerine at.
        .datagram_send_buffer_size(24 * 1024)
        .build()
}

pub async fn endpoint(key: SecretKey, relay: Option<&str>, local_only: bool) -> Result<Endpoint> {
    let b = if local_only {
        Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
    } else {
        let mut b = Endpoint::builder(presets::N0);
        if let Some(r) = relay.map(str::trim).filter(|r| !r.is_empty()) {
            let u: RelayUrl = r.parse().context("aktarma sunucusu adresi geçersiz")?;
            b = b.relay_mode(RelayMode::custom([u]));
        }
        b
    };
    let ep = b
        .secret_key(key)
        .alpns(vec![ALPN.to_vec()])
        .transport_config(transport(Arc::default()))
        .bind()
        .await
        .context("ağ açılamadı")?;
    Ok(ep)
}

async fn read_frame(r: &mut RecvStream) -> Result<Option<Ctrl>> {
    let mut n = [0u8; 4];
    r.read_exact(&mut n).await?;
    let n = u32::from_le_bytes(n) as usize;
    if n > MAX_CTRL {
        bail!("çok büyük mesaj: {n}");
    }
    let mut b = vec![0; n];
    r.read_exact(&mut b).await?;
    // Daha yeni bir sürümün mesajı olabilir; tanımıyorsak geç.
    Ok(postcard::from_bytes(&b).map_err(|e| log::debug!("tanınmayan mesaj: {e}")).ok())
}

impl Net {
    fn hello(&self, channel: &[u8; 32], only: Option<&dyn Fn(&RoomId, &[u8; 16]) -> bool>) -> Ctrl {
        let me = self.me.lock();
        let id = self.ep.id();
        Ctrl::Hello {
            ver: VERSION,
            session: me.session,
            name: me.name.clone(),
            hue: me.hue,
            hevc: me.hevc,
            rooms: me
                .rooms
                .iter()
                .filter(|(r, s)| only.is_none_or(|f| f(r, s)))
                .map(|(r, s)| RoomProof { room: *r, proof: make_proof(s, channel, &id) })
                .collect(),
        }
    }

    pub fn addr_of(&self, peer: PeerId, relay: Option<&str>) -> EndpointAddr {
        let mut a = EndpointAddr::new(peer);
        if let Some(u) = relay.and_then(|r| r.parse::<RelayUrl>().ok())
            && !self.local_only
        {
            a = a.with_relay_url(u);
        }
        if let Some(h) = self.hints.lock().get(&peer) {
            a = a.with_addrs(h.iter().map(|x| TransportAddr::Ip(*x)));
        }
        a
    }

    pub fn dial(&self, addr: EndpointAddr) {
        let net = self.clone();
        tokio::spawn(async move {
            let peer = addr.id;
            let r = timeout(Duration::from_secs(20), async {
                let floor = Arc::<Floor>::default();
                let o = ConnectOptions::new().with_transport_config(transport(floor.clone()));
                let conn = net.ep.connect_with_opts(addr, ALPN, o).await?.await?;
                net.handshake(conn, true, floor).await
            })
            .await;
            match r {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    let _ = net.ev.send(Ev::DialFailed(peer, format!("{e:#}")));
                }
                Err(_) => {
                    let _ = net.ev.send(Ev::DialFailed(peer, "zaman aşımı".into()));
                }
            }
        });
    }

    pub async fn accept_loop(self) {
        while let Some(inc) = self.ep.accept().await {
            let net = self.clone();
            tokio::spawn(async move {
                let r = timeout(Duration::from_secs(15), async {
                    let floor = Arc::<Floor>::default();
                    let cfg = net
                        .ep
                        .create_server_config_builder(vec![ALPN.to_vec()])
                        .set_transport_config(transport(floor.clone()))
                        .build();
                    let conn = inc.accept_with(Arc::new(cfg))?.await?;
                    net.handshake(conn, false, floor).await
                })
                .await;
                if let Ok(Err(e)) = r {
                    log::debug!("gelen bağlantı reddedildi: {e:#}");
                }
            });
        }
    }

    async fn handshake(&self, conn: Connection, dialed: bool, floor: Arc<Floor>) -> Result<()> {
        let peer = conn.remote_id();
        let mut channel = [0u8; 32];
        conn.export_keying_material(&mut channel, b"telsiz oda kaniti", b"")
            .map_err(|_| anyhow::anyhow!("anahtar türetilemedi"))?;
        let (mut tx, mut rx);
        let hello;
        if dialed {
            (tx, rx) = conn.open_bi().await?;
            tx.write_all(&frame(&self.hello(&channel, None))).await?;
            hello = read_frame(&mut rx).await?;
        } else {
            (tx, rx) = conn.accept_bi().await?;
            hello = read_frame(&mut rx).await?;
        }
        let Some(Ctrl::Hello { ver: _, session, name, hue, hevc, rooms }) = hello else {
            conn.close(2u32.into(), b"hello");
            bail!("beklenmeyen selamlama");
        };
        let valid = |r: &RoomId, s: &[u8; 16]| {
            rooms.iter().any(|p| p.room == *r && p.proof == make_proof(s, &channel, &peer))
        };
        let shared = self.me.lock().rooms.iter().any(|(r, s)| valid(r, s));
        if !shared {
            // Tanımadığımız biri; hangi odalarda olduğumuzu bile söyleme.
            conn.close(1u32.into(), b"oda yok");
            bail!("ortak oda yok");
        }
        if !dialed {
            tx.write_all(&frame(&self.hello(&channel, Some(&valid)))).await?;
        }
        let _ = tx.set_priority(i32::MAX);
        let (ctx, crx) = mpsc::unbounded_channel();
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let name: String = name.chars().filter(|c| !c.is_control()).take(40).collect();
        let link = Link {
            id,
            peer,
            conn: conn.clone(),
            tx: ctx,
            dialed_by_me: dialed,
            session,
            name,
            hue,
            hevc,
            floor,
            channel,
            proofs: rooms,
        };
        let _ = self.ev.send(Ev::Linked(link));
        self.spawn_io(conn, peer, id, tx, rx, crx);
        Ok(())
    }

    fn spawn_io(
        &self,
        conn: Connection,
        peer: PeerId,
        id: u64,
        mut tx: SendStream,
        mut rx: RecvStream,
        mut crx: UnboundedReceiver<Ctrl>,
    ) {
        tokio::spawn(async move {
            while let Some(m) = crx.recv().await {
                if tx.write_all(&frame(&m)).await.is_err() {
                    break;
                }
            }
        });
        let (ev, c) = (self.ev.clone(), conn.clone());
        tokio::spawn(async move {
            loop {
                match read_frame(&mut rx).await {
                    Ok(Some(m)) => {
                        let _ = ev.send(Ev::Ctrl(peer, id, m));
                    }
                    Ok(None) => {}
                    Err(e) => {
                        log::debug!("kontrol akışı bitti: {e:#}");
                        c.close(0u32.into(), b"");
                        break;
                    }
                }
            }
        });
        let (audio, c) = (self.audio.clone(), conn.clone());
        tokio::spawn(async move {
            while let Ok(b) = c.read_datagram().await {
                audio.packet(peer, b);
            }
        });
        let (net, c) = (self.clone(), conn.clone());
        tokio::spawn(async move {
            while let Ok(s) = c.accept_uni().await {
                let net = net.clone();
                tokio::spawn(async move {
                    if let Err(e) = net.on_uni(peer, s).await {
                        log::debug!("akış: {e:#}");
                    }
                });
            }
        });
        let ev = self.ev.clone();
        tokio::spawn(async move {
            let why = conn.closed().await;
            log::info!("{} ayrıldı: {why}", peer.fmt_short());
            let _ = ev.send(Ev::Closed(peer, id));
        });
    }

    async fn on_uni(&self, peer: PeerId, mut s: RecvStream) -> Result<()> {
        let mut h = [0u8; 2];
        s.read_exact(&mut h).await?;
        match h[0] {
            UNI_VIDEO => {
                let mut b = [0u8; 255];
                let b = &mut b[..h[1] as usize];
                s.read_exact(b).await?;
                let head: VideoHead = postcard::from_bytes(b)?;
                let data = s.read_to_end(12 * 1024 * 1024).await?;
                let r = self.receivers.lock().get(&(peer, head.kind)).cloned();
                if let Some(r) = r.filter(|r| r.epoch == head.epoch) {
                    r.push(head, Bytes::from(data));
                }
            }
            UNI_FILE => {
                let mut b = [0u8; 40];
                s.read_exact(&mut b).await?;
                let mut hash = [0u8; 32];
                hash.copy_from_slice(&b[..32]);
                let offset = u64::from_le_bytes(b[32..].try_into()?);
                let t = self.transfers.lock().get(&hash).cloned().context("istenmemiş dosya")?;
                if t.active.swap(true, Ordering::SeqCst) {
                    bail!("bu dosya zaten iniyor");
                }
                let r = receive_file(&t, &hash, offset, &mut s).await;
                t.active.store(false, Ordering::SeqCst);
                let r = r.map_err(|e| format!("{e:#}"));
                let _ = self.ev.send(Ev::FileDone(hash, r));
            }
            _ => {}
        }
        Ok(())
    }
}

/// Yarım kaldıysa kaldığı yerden sürer, bitince özetini doğrular.
async fn receive_file(t: &Transfer, hash: &[u8; 32], offset: u64, s: &mut RecvStream) -> Result<PathBuf> {
    let mut f = tokio::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&t.part).await?;
    if f.metadata().await?.len() < offset {
        bail!("kaldığı yer uyuşmuyor");
    }
    f.set_len(offset).await?;
    tokio::io::AsyncSeekExt::seek(&mut f, std::io::SeekFrom::Start(offset)).await?;
    let mut done = offset;
    t.done.store(done, Ordering::Relaxed);
    while let Some(c) = s.read_chunk(256 * 1024).await? {
        done += c.len() as u64;
        if done > t.size {
            bail!("dosya söylenenden büyük");
        }
        f.write_all(&c).await?;
        t.done.store(done, Ordering::Relaxed);
    }
    f.flush().await?;
    drop(f);
    if done != t.size {
        bail!("yarım kaldı");
    }
    let (part, want) = (t.part.clone(), *hash);
    let ok = tokio::task::spawn_blocking(move || hash_file(&part).map(|h| h == want)).await??;
    if !ok {
        let _ = tokio::fs::remove_file(&t.part).await;
        bail!("dosya bozuk geldi");
    }
    let dest = free_name(&t.dest);
    tokio::fs::rename(&t.part, &dest).await.or_else(|_| std::fs::copy(&t.part, &dest).map(|_| ()))?;
    let _ = tokio::fs::remove_file(&t.part).await;
    Ok(dest)
}

pub fn hash_file(p: &std::path::Path) -> std::io::Result<[u8; 32]> {
    let mut h = blake3::Hasher::new();
    std::io::copy(&mut std::fs::File::open(p)?, &mut h)?;
    Ok(*h.finalize().as_bytes())
}

/// `rapor.pdf` varsa `rapor (2).pdf`
pub fn free_name(p: &std::path::Path) -> PathBuf {
    if !p.exists() {
        return p.into();
    }
    let stem = p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (2..).map(|i| p.with_file_name(format!("{stem} ({i}){ext}"))).find(|p| !p.exists()).unwrap_or_else(|| p.into())
}

/// Karşıdan gelen dosya adı diske yazılacak: yol parçaları, gizli ad,
/// Windows'un yasak karakterleri temizlenir.
pub fn safe_name(n: &str) -> String {
    let n = n.rsplit(['/', '\\']).next().unwrap_or("");
    let n: String = n.chars().filter(|c| !c.is_control() && !"<>:\"|?*".contains(*c)).collect();
    let n = n.trim().trim_start_matches('.').trim_end_matches('.').trim();
    let n: String = n.chars().take(120).collect();
    let stem = n.split('.').next().unwrap_or("").to_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
        || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")));
    if n.is_empty() || reserved { format!("dosya {n}").trim().to_string() } else { n }
}

pub async fn send_file(conn: Connection, hash: [u8; 32], path: PathBuf, offset: u64) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut f = tokio::fs::File::open(path).await?;
    f.seek(std::io::SeekFrom::Start(offset)).await?;
    let mut s = conn.open_uni().await?;
    // Dosya hep en arkada: ses ve görüntüden artan hattı kullanır.
    s.set_priority(-1000)?;
    let mut h = vec![UNI_FILE, 0];
    h.extend_from_slice(&hash);
    h.extend_from_slice(&offset.to_le_bytes());
    s.write_all(&h).await?;
    let mut b = vec![0u8; 128 * 1024];
    loop {
        let n = f.read(&mut b).await?;
        if n == 0 {
            break;
        }
        s.write_all(&b[..n]).await?;
    }
    s.finish()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_names_are_tamed() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name("..\\..\\Windows\\evil.exe"), "evil.exe");
        assert_eq!(safe_name(".bashrc"), "bashrc");
        assert_eq!(safe_name(""), "dosya");
        assert_eq!(safe_name("CON.txt"), "dosya CON.txt");
        assert_eq!(safe_name("Şarkı: son (2).mp3"), "Şarkı son (2).mp3");
    }
}
