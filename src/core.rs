//! Uygulamanın beyni: odalar, üyeler, mesajlar, kim kimi izliyor.
//! Tek bir görev bütün değişiklikleri sırayla yapar; arayüz `State`'i okur,
//! `Cmd` gönderir.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use iroh::SecretKey;
use parking_lot::Mutex;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use crate::{
    audio::{Audio, Fake, Settings, Sound},
    net::{self, Ev, Link, Me, Net, Receivers, Transfer, Transfers},
    proto::{Body, ChatMsg, Ctrl, FileMeta, Invite, Kind, MemberInfo, PeerId, RoomId, StreamInfo, VoiceState},
    store::{Config, Log, Member, RoomRec, Store},
    video::{
        FrameSlot, Target,
        receiver::Receiver,
        sender::{Live, Share},
    },
};

pub enum Cmd {
    SetConfig(Box<Config>),
    CreateRoom(String),
    JoinInvite(String),
    LeaveRoom(RoomId),
    JoinVoice(RoomId),
    LeaveVoice,
    SetMuted(bool),
    SetDeaf(bool),
    Share(Kind, Target),
    StopShare(Kind),
    Watch(PeerId, Kind, bool),
    Send(RoomId, String),
    SendFile(RoomId, PathBuf),
    /// Panodan yapıştırılan görsel
    SendImage(RoomId, Vec<u8>),
    Delete(RoomId, u64),
    Typing(RoomId),
    Read(RoomId),
    Fetch(RoomId, FileMeta),
    Quit(std::sync::mpsc::Sender<()>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LinkView {
    pub direct: bool,
    pub rtt_ms: u32,
    pub loss_permille: u32,
}

pub struct MemberView {
    pub id: PeerId,
    pub name: String,
    pub hue: u8,
    pub link: Option<LinkView>,
    /// Hat koptu ama kısa bir süre geri dönmesini bekliyoruz
    pub flaky: bool,
    pub voice: VoiceState,
}

pub struct RoomView {
    pub id: RoomId,
    pub name: String,
    /// Kopyalanacak davet kodu
    pub invite: String,
    pub members: Vec<MemberView>,
    pub log: Log,
    pub unread: usize,
    pub typing: HashMap<PeerId, Instant>,
}

pub struct ShareView {
    pub live: Arc<Live>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum NetStatus {
    Starting,
    Online,
    Offline,
}

pub struct Toast {
    pub text: String,
    pub at: Instant,
    pub bad: bool,
}

pub struct State {
    pub me: PeerId,
    pub cfg: Config,
    pub net: NetStatus,
    pub rooms: Vec<RoomView>,
    pub my: VoiceState,
    pub shares: HashMap<Kind, ShareView>,
    pub opening: HashSet<Kind>,
    pub my_cam: Option<Arc<FrameSlot>>,
    /// Elimizdeki dosyalar: özet → yol
    pub files: HashMap<[u8; 32], PathBuf>,
    pub fetch_failed: HashSet<[u8; 32]>,
    pub toasts: Vec<Toast>,
    /// Odadaki yeni mesaj/katılım arka planda pencereyi zıplatsın diye
    pub attention: bool,
}

impl State {
    pub fn room(&self, r: RoomId) -> Option<&RoomView> {
        self.rooms.iter().find(|x| x.id == r)
    }
}

#[derive(Clone)]
pub struct Handle {
    pub state: Arc<Mutex<State>>,
    pub tx: UnboundedSender<Cmd>,
    pub audio: Audio,
    pub receivers: Receivers,
    pub transfers: Transfers,
    pub net: Net,
    pub rt: Arc<tokio::runtime::Runtime>,
}

impl Handle {
    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }
}

pub struct Opts {
    pub dir: PathBuf,
    pub downloads: PathBuf,
    /// Aktarma/keşif olmadan yalnız doğrudan adres (testler)
    pub local_only: bool,
    pub fake_audio: Option<Fake>,
}

pub type Repaint = Arc<dyn Fn() + Send + Sync>;

pub fn audio_settings(c: &Config) -> Settings {
    Settings {
        input: c.input.clone(),
        output: c.output.clone(),
        noise: c.noise,
        echo: c.echo,
        agc: c.agc,
        in_gain: c.in_gain,
        out_gain: c.out_gain,
        sounds: c.sounds,
    }
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

struct Peer {
    link: Option<Link>,
    lost_at: Option<Instant>,
    voice: VoiceState,
    next_dial: Instant,
    backoff: Duration,
    dialing: bool,
    rate: (u64, u64, f32),
}

impl Peer {
    fn new() -> Self {
        Self {
            link: None,
            lost_at: None,
            voice: VoiceState::default(),
            next_dial: Instant::now(),
            backoff: Duration::from_secs(2),
            dialing: false,
            rate: (0, 0, 0.0),
        }
    }
}

struct Room {
    id: RoomId,
    secret: [u8; 16],
    name: String,
    members: BTreeMap<PeerId, Member>,
    log: Log,
    read_ts: i64,
}

enum Bg {
    ShareReady(Kind, u32, Result<Share>),
    ShareEnded(Kind, u32, String),
    FileReady(RoomId, Result<(FileMeta, PathBuf)>),
}

struct Core {
    key: SecretKey,
    me: PeerId,
    store: Store,
    cfg: Config,
    cfg_dirty: Option<Instant>,
    net: Net,
    audio: Audio,
    state: Arc<Mutex<State>>,
    repaint: Repaint,
    downloads: PathBuf,
    rooms: Vec<Room>,
    peers: HashMap<PeerId, Peer>,
    my: VoiceState,
    epoch: u32,
    opening: HashMap<Kind, u32>,
    shares: HashMap<Kind, (u32, Share)>,
    my_cam: Option<Arc<FrameSlot>>,
    watchers: HashSet<(PeerId, Kind)>,
    /// Kullanıcının kendi eliyle açtığı / kapattığı yayınlar
    want: HashMap<(PeerId, Kind), bool>,
    files: HashMap<[u8; 32], PathBuf>,
    /// Bir dosyayı kimlerden istedik
    asked: HashMap<[u8; 32], (Instant, HashSet<PeerId>)>,
    online_since: Option<Instant>,
    /// Son çizdirilen durumun özeti
    seen: u64,
    bg: UnboundedSender<Bg>,
}

pub fn start(opts: Opts, repaint: Repaint) -> Result<Handle> {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("telsiz-ag").enable_all().build()?,
    );
    let store = Store::open(opts.dir.clone())?;
    let key = store.key()?;
    let me = key.public();
    let cfg = store.config();
    let audio = Audio::start(audio_settings(&cfg), opts.fake_audio);
    let mut rooms = vec![];
    for r in store.rooms() {
        let Some(secret) =
            data_encoding::HEXLOWER.decode(r.secret.as_bytes()).ok().and_then(|b| <[u8; 16]>::try_from(b).ok())
        else {
            continue;
        };
        let id = RoomId::of(&secret);
        let members = r.members.into_iter().filter_map(|(k, v)| Some((k.parse::<PeerId>().ok()?, v))).collect();
        rooms.push(Room { id, secret, name: r.name, members, log: Log::from_disk(store.load_log(&id)), read_ts: r.read_ts });
    }
    let files: HashMap<_, _> = store
        .shares()
        .into_iter()
        .filter_map(|(h, p)| Some((<[u8; 32]>::try_from(data_encoding::HEXLOWER.decode(h.as_bytes()).ok()?).ok()?, p)))
        .filter(|(_, p)| p.exists())
        .collect();
    let state = Arc::new(Mutex::new(State {
        me,
        cfg: cfg.clone(),
        net: NetStatus::Starting,
        rooms: vec![],
        my: VoiceState::default(),
        shares: HashMap::new(),
        opening: HashSet::new(),
        my_cam: None,
        files: files.clone(),
        fetch_failed: HashSet::new(),
        toasts: vec![],
        attention: false,
    }));
    let (tx, rx) = mpsc::unbounded_channel();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (bg_tx, bg_rx) = mpsc::unbounded_channel();
    let receivers: Receivers = Arc::default();
    let transfers: Transfers = Arc::default();
    let ep = rt.block_on(net::endpoint(key.clone(), cfg.relay.as_deref(), opts.local_only))?;
    let net = Net {
        ep,
        me: Arc::new(Mutex::new(Me {
            session: rand::random(),
            hevc: crate::video::can_decode_hevc(),
            ..Default::default()
        })),
        ev: ev_tx,
        audio: audio.clone(),
        receivers: receivers.clone(),
        transfers: transfers.clone(),
        hints: Arc::default(),
        local_only: opts.local_only,
    };
    let core = Core {
        key,
        me,
        store,
        cfg,
        cfg_dirty: None,
        net: net.clone(),
        audio: audio.clone(),
        state: state.clone(),
        repaint,
        downloads: opts.downloads,
        rooms,
        peers: HashMap::new(),
        my: VoiceState::default(),
        epoch: 1,
        opening: HashMap::new(),
        shares: HashMap::new(),
        my_cam: None,
        watchers: HashSet::new(),
        want: HashMap::new(),
        files,
        asked: HashMap::new(),
        online_since: None,
        seen: 0,
        bg: bg_tx,
    };
    core.sync_me();
    core.publish(true);
    rt.spawn(net.clone().accept_loop());
    rt.spawn(core.run(rx, ev_rx, bg_rx));
    Ok(Handle { state, tx, audio, receivers, transfers, net, rt })
}

impl Core {
    async fn run(mut self, mut cmd: UnboundedReceiver<Cmd>, mut ev: UnboundedReceiver<Ev>, mut bg: UnboundedReceiver<Bg>) {
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                c = cmd.recv() => match c {
                    Some(Cmd::Quit(done)) => {
                        self.quit().await;
                        let _ = done.send(());
                        return;
                    }
                    Some(c) => self.on_cmd(c),
                    None => return,
                },
                Some(e) = ev.recv() => self.on_ev(e),
                Some(b) = bg.recv() => self.on_bg(b),
                _ = tick.tick() => self.on_tick(),
            }
        }
    }

    async fn quit(&mut self) {
        self.shares.clear();
        self.my = VoiceState::default();
        let v = self.my;
        self.broadcast(|_| Some(Ctrl::Voice(v)));
        let _ = self.store.save_config(&self.cfg);
        self.audio.stop();
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), self.net.ep.close()).await;
    }

    // ---------- yayınlama ----------

    fn publish(&self, logs: bool) {
        let relay = self.my_relay();
        let mut s = self.state.lock();
        s.cfg = self.cfg.clone();
        s.my = self.my;
        s.my_cam = self.my_cam.clone();
        s.opening = self.opening.keys().copied().collect();
        s.shares = self.shares.iter().map(|(k, (_, v))| (*k, ShareView { live: v.live.clone() })).collect();
        s.files = self.files.clone();
        let mut old: HashMap<RoomId, RoomView> = s.rooms.drain(..).map(|r| (r.id, r)).collect();
        s.rooms = self
            .rooms
            .iter()
            .map(|r| {
                let prev = old.remove(&r.id);
                let (plog, typing) = prev.map_or((None, HashMap::new()), |p| (Some(p.log), p.typing));
                let log = match plog {
                    Some(l) if !logs => l,
                    _ => r.log.clone(),
                };
                let mut members: Vec<MemberView> = r
                    .members
                    .iter()
                    .filter(|(k, m)| !m.left && **k != self.me)
                    .map(|(k, m)| {
                        let p = self.peers.get(k);
                        MemberView {
                            id: *k,
                            name: if m.name.is_empty() { "…".into() } else { m.name.clone() },
                            hue: m.hue,
                            link: p.and_then(|p| p.link.as_ref().map(|l| view(l, p.rate.2))),
                            flaky: p.is_some_and(|p| p.link.is_none() && p.lost_at.is_some()),
                            voice: p.map(|p| p.voice).unwrap_or_default(),
                        }
                    })
                    .collect();
                members.sort_by_key(|m| (m.link.is_none() && !m.flaky, m.name.to_lowercase(), m.id));
                RoomView {
                    id: r.id,
                    name: r.name.clone(),
                    invite: Invite { secret: r.secret, name: r.name.clone(), host: self.me, relay: relay.clone() }.encode(),
                    members,
                    unread: r
                        .log
                        .msgs
                        .iter()
                        .rev()
                        .take_while(|m| m.ts > r.read_ts)
                        .filter(|m| m.author != self.me && !matches!(m.body, Body::Delete(_)))
                        .count(),
                    log,
                    typing,
                }
            })
            .collect();
        drop(s);
        (self.repaint)();
    }

    fn toast(&self, text: impl Into<String>, bad: bool) {
        let text = text.into();
        log::info!("bildirim: {text}");
        let mut s = self.state.lock();
        s.toasts.retain(|t| t.text != text);
        s.toasts.push(Toast { text, at: Instant::now(), bad });
        drop(s);
        (self.repaint)();
    }

    /// Selamlamada kullanılacak kimlik bilgisi
    fn sync_me(&self) {
        let mut m = self.net.me.lock();
        m.name = self.cfg.name.clone();
        m.hue = self.cfg.hue;
        m.rooms = self.rooms.iter().map(|r| (r.id, r.secret)).collect();
    }

    fn save_rooms(&self) {
        let v: Vec<RoomRec> = self
            .rooms
            .iter()
            .map(|r| RoomRec {
                secret: data_encoding::HEXLOWER.encode(&r.secret),
                name: r.name.clone(),
                members: r.members.iter().map(|(k, m)| (k.to_string(), m.clone())).collect(),
                read_ts: r.read_ts,
            })
            .collect();
        if let Err(e) = self.store.save_rooms(&v) {
            self.toast(format!("Kaydedilemedi: {e}"), true);
        }
    }

    fn save_files(&self) {
        let m = self.files.iter().map(|(h, p)| (data_encoding::HEXLOWER.encode(h), p.clone())).collect();
        let _ = self.store.save_shares(&m);
    }

    fn broadcast(&self, f: impl Fn(&Link) -> Option<Ctrl>) {
        for l in self.peers.values().filter_map(|p| p.link.as_ref()) {
            if let Some(c) = f(l) {
                l.send(c);
            }
        }
    }

    fn to_room(&self, room: RoomId, c: Ctrl) {
        let Some(r) = self.rooms.iter().find(|r| r.id == room) else { return };
        self.broadcast(|l| l.in_room(&r.id, &r.secret).then(|| c.clone()));
    }

    fn name_of(&self, p: &PeerId) -> String {
        self.rooms
            .iter()
            .find_map(|r| r.members.get(p))
            .map(|m| m.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "Biri".into())
    }

    fn my_relay(&self) -> Option<String> {
        self.net.ep.addr().relay_urls().next().map(|u| u.to_string())
    }

    // ---------- komutlar ----------

    fn on_cmd(&mut self, c: Cmd) {
        match c {
            Cmd::SetConfig(c) => self.set_config(*c),
            Cmd::CreateRoom(name) => {
                let secret: [u8; 16] = rand::random();
                self.add_room(secret, name, None);
            }
            Cmd::JoinInvite(code) => match Invite::decode(&code) {
                Some(i) if self.rooms.iter().any(|r| r.secret == i.secret) => {
                    self.toast(format!("Zaten \"{}\" odasındasın", i.name), false)
                }
                Some(i) => {
                    let host = i.host;
                    self.add_room(i.secret, i.name, Some((host, i.relay)));
                }
                None => self.toast("Davet kodu geçersiz. Kodun tamamını kopyaladığından emin ol.", true),
            },
            Cmd::LeaveRoom(r) => self.leave_room(r),
            Cmd::JoinVoice(r) => {
                if self.my.room == Some(r) || !self.rooms.iter().any(|x| x.id == r) {
                    return;
                }
                if self.my.room.is_some() {
                    self.stop_all_shares();
                }
                self.my.room = Some(r);
                self.audio.set_active(true);
                self.audio.play(Sound::Join);
                self.want.clear();
                self.voice_changed();
            }
            Cmd::LeaveVoice => {
                if self.my.room.is_none() {
                    return;
                }
                self.stop_all_shares();
                self.my.room = None;
                self.audio.play(Sound::Leave);
                self.audio.set_active(false);
                self.voice_changed();
            }
            Cmd::SetMuted(m) => {
                self.my.muted = m;
                // Mikrofonu açmak, sağır moddan da çıkarır.
                if !m {
                    self.my.deaf = false;
                }
                self.apply_mute();
                self.audio.play(if m { Sound::Mute } else { Sound::Unmute });
                self.voice_changed();
            }
            Cmd::SetDeaf(d) => {
                self.my.deaf = d;
                self.my.muted = d;
                self.audio.play(if d { Sound::Mute } else { Sound::Unmute });
                self.apply_mute();
                self.voice_changed();
            }
            Cmd::Share(k, t) => self.start_share(k, t),
            Cmd::StopShare(k) => {
                self.stop_share(k);
                self.voice_changed();
            }
            Cmd::Watch(p, k, on) => {
                self.want.insert((p, k), on);
                self.refresh_media();
                self.publish(false);
            }
            Cmd::Send(r, t) => {
                let t = t.trim();
                if !t.is_empty() {
                    let t: String = t.chars().take(8000).collect();
                    self.post(r, Body::Text(t));
                }
            }
            Cmd::SendFile(r, p) => self.prepare_file(r, p, false),
            Cmd::SendImage(r, png) => {
                let p = self.store.dir.join("files").join(format!("yapistir-{}.png", now_ms()));
                match std::fs::write(&p, png) {
                    Ok(()) => self.prepare_file(r, p, true),
                    Err(e) => self.toast(format!("Görsel gönderilemedi: {e}"), true),
                }
            }
            Cmd::Delete(r, seq) => self.post(r, Body::Delete(seq)),
            Cmd::Typing(r) => self.to_room(r, Ctrl::Typing { room: r }),
            Cmd::Read(id) => {
                if let Some(r) = self.rooms.iter_mut().find(|r| r.id == id) {
                    let t = r.log.msgs.last().map_or(0, |m| m.ts);
                    if t > r.read_ts {
                        r.read_ts = t;
                        self.save_rooms();
                        self.publish(false);
                    }
                }
            }
            Cmd::Fetch(r, m) => {
                self.asked.remove(&m.hash);
                self.state.lock().fetch_failed.remove(&m.hash);
                self.fetch(r, &m, true);
            }
            Cmd::Quit(_) => {}
        }
    }

    fn set_config(&mut self, c: Config) {
        let who = (c.name.clone(), c.hue) != (self.cfg.name.clone(), self.cfg.hue);
        if c.relay != self.cfg.relay {
            self.toast("Aktarma sunucusu değişikliği uygulamayı yeniden açınca geçerli olur", false);
        }
        if c.quality != self.cfg.quality {
            for (_, s) in self.shares.values() {
                s.quality(c.quality);
            }
        }
        self.cfg = c;
        self.audio.set_settings(audio_settings(&self.cfg));
        self.apply_gains();
        // Kaydırıcı çekilirken saniyede 60 kez diske yazmayalım.
        self.cfg_dirty = Some(Instant::now());
        if who {
            self.sync_me();
            for r in &mut self.rooms {
                if let Some(m) = r.members.get_mut(&self.me) {
                    m.name = self.cfg.name.clone();
                    m.hue = self.cfg.hue;
                }
            }
            self.save_rooms();
            let (name, hue) = (self.cfg.name.clone(), self.cfg.hue);
            self.broadcast(|_| Some(Ctrl::Profile { name: name.clone(), hue }));
        }
        self.publish(false);
    }

    fn apply_gains(&self) {
        let g = self.cfg.peer_gain.iter().filter_map(|(k, v)| Some((k.parse::<PeerId>().ok()?, *v))).collect();
        self.audio.set_gains(g);
    }

    fn apply_mute(&self) {
        self.audio.shared.muted.store(self.my.muted, Ordering::Relaxed);
        self.audio.shared.deaf.store(self.my.deaf, Ordering::Relaxed);
    }

    fn add_room(&mut self, secret: [u8; 16], name: String, host: Option<(PeerId, Option<String>)>) {
        let id = RoomId::of(&secret);
        let name: String = name.trim().chars().filter(|c| !c.is_control()).take(40).collect();
        let mut members = BTreeMap::new();
        members.insert(self.me, Member { name: self.cfg.name.clone(), hue: self.cfg.hue, relay: None, left: false });
        if let Some((h, relay)) = host.filter(|h| h.0 != self.me) {
            members.insert(h, Member { name: String::new(), hue: 0, relay, left: false });
        }
        let log = Log::from_disk(self.store.load_log(&id));
        self.rooms.push(Room {
            id,
            secret,
            name: if name.is_empty() { "Oda".into() } else { name },
            members,
            log,
            read_ts: now_ms(),
        });
        self.save_rooms();
        self.sync_me();
        // Zaten bağlı olduğumuz arkadaşlar da bu odadaysa haberleri olsun.
        let me = self.me;
        self.broadcast(|l| Some(Ctrl::Proofs(vec![l.proof(&me, id, &secret)])));
        self.greet_room(id, None);
        self.publish(true);
        self.dial_missing();
    }

    fn leave_room(&mut self, id: RoomId) {
        if self.my.room == Some(id) {
            self.on_cmd(Cmd::LeaveVoice);
        }
        self.to_room(id, Ctrl::Leave { room: id });
        self.rooms.retain(|r| r.id != id);
        self.store.drop_log(&id);
        self.save_rooms();
        self.sync_me();
        self.prune_peers();
        self.publish(true);
    }

    /// Artık hiçbir ortak odamız kalmayanlarla bağı kes.
    fn prune_peers(&mut self) {
        let known: HashSet<PeerId> = self
            .rooms
            .iter()
            .flat_map(|r| r.members.iter().filter(|(_, m)| !m.left).map(|(k, _)| *k))
            .collect();
        let gone: Vec<PeerId> = self.peers.keys().filter(|p| !known.contains(*p)).copied().collect();
        for p in gone {
            self.drop_media(&p);
            if let Some(l) = self.peers.remove(&p).and_then(|p| p.link) {
                tokio::spawn(async move {
                    // Son "ayrıldım" mesajı yola çıksın.
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    l.conn.close(0u32.into(), b"");
                });
            }
        }
        self.refresh_media();
    }

    // ---------- mesajlar ----------

    fn post(&mut self, room: RoomId, body: Body) {
        let Some(r) = self.rooms.iter_mut().find(|r| r.id == room) else { return };
        let seq = r.log.heads.get(&self.me).copied().unwrap_or(0) + 1;
        // Saati geri kalmış bilgisayarda bile cevap, cevapladığının altında dursun.
        let ts = now_ms().max(r.log.msgs.last().map_or(0, |m| m.ts.min(now_ms() + 60_000)) + 1);
        let m = ChatMsg::new(&room, &self.key, seq, ts, body);
        if let Err(e) = self.store.append_log(&room, std::slice::from_ref(&m)) {
            self.toast(format!("Mesaj kaydedilemedi: {e}"), true);
            return;
        }
        r.log.insert(m.clone());
        r.read_ts = ts;
        self.to_room(room, Ctrl::Msgs { room, msgs: vec![m] });
        self.publish(true);
    }

    fn on_msgs(&mut self, from: PeerId, room: RoomId, msgs: Vec<ChatMsg>) {
        let Some(r) = self.rooms.iter_mut().find(|r| r.id == room) else { return };
        let mut fresh = vec![];
        let mut gap = false;
        for m in msgs {
            let head = r.log.heads.get(&m.author).copied().unwrap_or(0);
            if m.seq <= head {
                continue;
            }
            if m.seq > head + 1 {
                gap = true;
                continue;
            }
            if !m.verify(&room) {
                log::warn!("imzası tutmayan mesaj atıldı");
                continue;
            }
            if r.log.insert(m.clone()) {
                fresh.push(m);
            }
        }
        if gap {
            let have = Ctrl::Have { room, heads: r.log.heads_vec() };
            if let Some(l) = self.peers.get(&from).and_then(|p| p.link.as_ref()) {
                l.send(have);
            }
        }
        if fresh.is_empty() {
            return;
        }
        let read = r.read_ts;
        if let Err(e) = self.store.append_log(&room, &fresh) {
            log::error!("mesaj yazılamadı: {e}");
        }
        for m in &fresh {
            if let Some(r) = self.state.lock().rooms.iter_mut().find(|r| r.id == room) {
                r.typing.remove(&m.author);
            }
        }
        let ding = fresh
            .iter()
            .any(|m| m.author != self.me && m.ts > read && now_ms() - m.ts < 60_000 && !matches!(m.body, Body::Delete(_)));
        if ding {
            self.audio.play(Sound::Message);
            self.state.lock().attention = true;
        }
        // Aramızda doğrudan hat kuramamış iki arkadaş varsa mesaj bizden geçsin.
        for (p, x) in &self.peers {
            if *p == from {
                continue;
            }
            let Some(l) = &x.link else { continue };
            let msgs: Vec<ChatMsg> = fresh.iter().filter(|m| m.author != *p).cloned().collect();
            if !msgs.is_empty() && self.rooms.iter().any(|r| r.id == room && l.in_room(&r.id, &r.secret)) {
                l.send(Ctrl::Msgs { room, msgs });
            }
        }
        self.auto_fetch(room);
        self.publish(true);
    }

    // ---------- dosyalar ----------

    fn prepare_file(&mut self, room: RoomId, path: PathBuf, ours: bool) {
        let bg = self.bg.clone();
        let dir = self.store.dir.clone();
        tokio::task::spawn_blocking(move || {
            let r = (|| -> Result<(FileMeta, PathBuf)> {
                let md = std::fs::metadata(&path).context("dosya açılamadı")?;
                anyhow::ensure!(md.is_file(), "klasör gönderilemiyor, önce zip yap");
                let mut name = net::safe_name(&path.file_name().unwrap_or_default().to_string_lossy());
                if ours {
                    name = "görsel.png".into();
                }
                let hash = net::hash_file(&path)?;
                let image = image::ImageReader::open(&path)
                    .ok()
                    .and_then(|r| r.with_guessed_format().ok())
                    .and_then(|r| r.into_dimensions().ok());
                let meta = FileMeta { name, size: md.len(), hash, image };
                // Küçük görsellerin kopyasını tut: asıl dosya silinse de oda görsün.
                let mut at = path.clone();
                if ours || (image.is_some() && md.len() < 25 << 20) {
                    at = Store { dir }.file_path(&hash, &meta.name);
                    if ours {
                        std::fs::rename(&path, &at)?;
                    } else {
                        std::fs::copy(&path, &at)?;
                    }
                }
                Ok((meta, at))
            })();
            let _ = bg.send(Bg::FileReady(room, r));
        });
    }

    fn auto_fetch(&mut self, room: RoomId) {
        let Some(r) = self.rooms.iter().find(|r| r.id == room) else { return };
        let want: Vec<FileMeta> = r
            .log
            .msgs
            .iter()
            .rev()
            .take(60)
            .filter_map(|m| match &m.body {
                Body::File(f) if f.image.is_some() && f.size < 25 << 20 && !self.files.contains_key(&f.hash) => Some(f.clone()),
                _ => None,
            })
            .collect();
        for f in want {
            self.fetch(room, &f, false);
        }
    }

    fn fetch(&mut self, room: RoomId, m: &FileMeta, loud: bool) {
        if self.files.get(&m.hash).is_some_and(|p| p.exists()) {
            return;
        }
        if self.net.transfers.lock().get(&m.hash).is_some_and(|t| t.active.load(Ordering::SeqCst)) {
            return;
        }
        let Some(r) = self.rooms.iter().find(|r| r.id == room) else { return };
        let author = r.log.msgs.iter().find(|x| matches!(&x.body, Body::File(f) if f.hash == m.hash)).map(|x| x.author);
        let (at, asked) = self.asked.entry(m.hash).or_insert_with(|| (Instant::now(), HashSet::new()));
        let mut cand: Vec<&Link> = self
            .peers
            .values()
            .filter_map(|p| p.link.as_ref())
            .filter(|l| l.in_room(&r.id, &r.secret) && !asked.contains(&l.peer))
            .collect();
        cand.sort_by_key(|l| Some(l.peer) != author);
        let Some(l) = cand.first() else {
            if loud {
                self.state.lock().fetch_failed.insert(m.hash);
                self.toast("Dosya şu an kimsede açık değil. Gönderen çevrimiçi olunca tekrar dene.", true);
            }
            return;
        };
        asked.insert(l.peer);
        *at = Instant::now();
        let part = self.store.dir.join("files").join(format!("{}.part", data_encoding::HEXLOWER.encode(&m.hash[..16])));
        let dest = if m.image.is_some() && m.size < 25 << 20 {
            self.store.file_path(&m.hash, &m.name)
        } else {
            self.downloads.join(net::safe_name(&m.name))
        };
        let offset = std::fs::metadata(&part).map(|x| x.len()).unwrap_or(0).min(m.size);
        self.net.transfers.lock().insert(
            m.hash,
            Arc::new(Transfer { size: m.size, done: AtomicU64::new(offset), part, dest, active: false.into() }),
        );
        l.send(Ctrl::FileReq { hash: m.hash, offset });
        (self.repaint)();
    }

    fn room_of_file(&self, hash: &[u8; 32]) -> Option<(RoomId, FileMeta)> {
        self.rooms.iter().find_map(|r| {
            r.log.msgs.iter().rev().find_map(|m| match &m.body {
                Body::File(f) if f.hash == *hash => Some((r.id, f.clone())),
                _ => None,
            })
        })
    }

    fn retry_file(&mut self, hash: [u8; 32], why: &str) {
        self.net.transfers.lock().remove(&hash);
        let Some((room, meta)) = self.room_of_file(&hash) else { return };
        log::info!("{} inmedi: {why}", meta.name);
        self.fetch(room, &meta, false);
        if !self.net.transfers.lock().contains_key(&hash) {
            self.state.lock().fetch_failed.insert(hash);
        }
        (self.repaint)();
    }

    // ---------- yayın ----------

    fn start_share(&mut self, k: Kind, t: Target) {
        if self.my.room.is_none() {
            return;
        }
        self.stop_share(k);
        self.epoch += 1;
        let epoch = self.epoch;
        let preview = (k == Kind::Camera).then(|| Arc::new(FrameSlot::default()));
        if k == Kind::Camera {
            self.my_cam = preview.clone();
        }
        let audio: Option<Box<dyn Fn(&[f32]) + Send + Sync>> = (k == Kind::Screen && self.cfg.share_audio).then(|| {
            let a = self.audio.clone();
            Box::new(move |b: &[f32]| a.screen_pcm(b)) as Box<dyn Fn(&[f32]) + Send + Sync>
        });
        let (bg, bg2, q) = (self.bg.clone(), self.bg.clone(), self.cfg.quality);
        let rt = tokio::runtime::Handle::current();
        self.opening.insert(k, epoch);
        // İzin penceresi açılabilir; arayüzü bekletme.
        std::thread::spawn(move || {
            let end = Box::new(move |why: String| {
                let _ = bg2.send(Bg::ShareEnded(k, epoch, why));
            });
            let s = Share::start(&rt, k, epoch, &t, q, preview, audio, end);
            let _ = bg.send(Bg::ShareReady(k, epoch, s));
        });
        self.publish(false);
    }

    fn stop_share(&mut self, k: Kind) {
        self.epoch += 1;
        self.shares.remove(&k);
        self.opening.remove(&k);
        self.watchers.retain(|w| w.1 != k);
        match k {
            Kind::Screen => {
                self.my.screen = None;
                self.audio.set_screen(vec![]);
            }
            Kind::Camera => {
                self.my.camera = None;
                self.my_cam = None;
            }
        }
    }

    fn stop_all_shares(&mut self) {
        for k in Kind::ALL {
            self.stop_share(k);
        }
    }

    fn voice_changed(&mut self) {
        let v = self.my;
        // Hangi odada konuştuğumu yalnız o odayı bilenler görür.
        let room = v.room.and_then(|id| self.rooms.iter().find(|r| r.id == id)).map(|r| (r.id, r.secret));
        self.broadcast(|l| {
            let sees = room.is_none_or(|(id, s)| l.in_room(&id, &s));
            Some(Ctrl::Voice(if sees { v } else { VoiceState::default() }))
        });
        self.refresh_media();
        self.publish(false);
    }

    fn drop_media(&mut self, p: &PeerId) {
        self.net.receivers.lock().retain(|k, _| k.0 != *p);
        for k in Kind::ALL {
            if self.watchers.remove(&(*p, k))
                && let Some((_, s)) = self.shares.get(&k)
            {
                s.remove(*p);
            }
        }
    }

    /// Kim kiminle konuşuyor, kim neyi izliyor: her değişiklikte baştan kur.
    fn refresh_media(&mut self) {
        let mine = self.my.room;
        let near: Vec<PeerId> = self
            .peers
            .iter()
            .filter(|(_, p)| p.link.is_some() && mine.is_some() && p.voice.room == mine)
            .map(|(k, _)| *k)
            .collect();
        let conn = |p: &PeerId| self.peers.get(p).and_then(|x| x.link.as_ref()).map(|l| (*p, l.conn.clone()));
        self.audio.set_voice(near.iter().filter_map(conn).collect());

        // Artık yanımda olmayanlar yayınımı izleyemez.
        let gone: Vec<(PeerId, Kind)> = self.watchers.iter().filter(|w| !near.contains(&w.0)).copied().collect();
        for (p, k) in gone {
            self.watchers.remove(&(p, k));
            if let Some((_, s)) = self.shares.get(&k) {
                s.remove(p);
            }
        }
        let list = if self.shares.get(&Kind::Screen).is_some_and(|(_, s)| s.has_audio) {
            self.watchers.iter().filter(|w| w.1 == Kind::Screen).filter_map(|w| conn(&w.0)).collect()
        } else {
            vec![]
        };
        self.audio.set_screen(list);

        // Hangi yayınları açmalıyım?
        let screens = near.iter().filter(|p| self.peers[*p].voice.screen.is_some()).count();
        let mut open: Vec<(PeerId, Kind, StreamInfo)> = vec![];
        for p in &near {
            for k in Kind::ALL {
                let Some(info) = self.peers[p].voice.stream(k) else {
                    self.want.remove(&(*p, k));
                    continue;
                };
                // Kameralar kendiliğinden açılır; ekran, tek yayın varsa.
                let auto = k == Kind::Camera || screens == 1;
                if self.want.get(&(*p, k)).copied().unwrap_or(auto) {
                    open.push((*p, k, info));
                }
            }
        }
        let mut rx = self.net.receivers.lock();
        let stale: Vec<(PeerId, Kind)> = rx
            .iter()
            .filter(|((p, k), r)| !open.iter().any(|(a, b, i)| a == p && b == k && i.epoch == r.epoch))
            .map(|(k, _)| *k)
            .collect();
        for (p, k) in stale {
            rx.remove(&(p, k));
            if let Some(l) = self.peers.get(&p).and_then(|x| x.link.as_ref()) {
                l.send(Ctrl::Watch { kind: k, on: false });
            }
        }
        for (p, k, info) in open {
            if rx.contains_key(&(p, k)) {
                continue;
            }
            let Some(l) = self.peers.get(&p).and_then(|x| x.link.as_ref()) else { continue };
            let (tx, tx2, rp) = (l.tx.clone(), l.tx.clone(), self.repaint.clone());
            let r = Receiver::start(
                info.epoch,
                move || {
                    let _ = tx.send(Ctrl::NeedKey { kind: k });
                },
                move || {
                    let _ = tx2.send(Ctrl::Slow { kind: k });
                },
                move || rp(),
            );
            rx.insert((p, k), Arc::new(r));
            l.send(Ctrl::Watch { kind: k, on: true });
        }
    }

    // ---------- olaylar ----------

    fn on_bg(&mut self, b: Bg) {
        match b {
            Bg::ShareReady(k, epoch, r) => {
                // Beklerken vazgeçildiyse ya da yenisi başlatıldıysa bunu bırak.
                if self.opening.get(&k) != Some(&epoch) {
                    return;
                }
                self.opening.remove(&k);
                match r {
                    Ok(s) => {
                        let info = StreamInfo { epoch, audio: s.has_audio };
                        self.shares.insert(k, (epoch, s));
                        match k {
                            Kind::Screen => {
                                self.my.screen = Some(info);
                                self.audio.play(Sound::ShareOn);
                            }
                            Kind::Camera => self.my.camera = Some(info),
                        }
                    }
                    Err(e) => {
                        self.stop_share(k);
                        self.toast(format!("{e:#}"), true);
                    }
                }
                self.voice_changed();
            }
            Bg::ShareEnded(k, epoch, why) => {
                if self.shares.get(&k).is_some_and(|s| s.0 == epoch) {
                    self.stop_share(k);
                    if !why.is_empty() {
                        self.toast(why, true);
                    }
                    self.voice_changed();
                }
            }
            Bg::FileReady(room, r) => match r {
                Ok((meta, path)) => {
                    self.files.insert(meta.hash, path);
                    self.save_files();
                    self.post(room, Body::File(meta));
                }
                Err(e) => self.toast(format!("Gönderilemedi: {e:#}"), true),
            },
        }
    }

    fn on_ev(&mut self, e: Ev) {
        match e {
            Ev::Linked(l) => self.on_linked(l),
            Ev::Ctrl(p, id, c) => {
                if self.peers.get(&p).and_then(|x| x.link.as_ref()).is_some_and(|l| l.id == id) {
                    self.on_ctrl(p, c);
                }
            }
            Ev::Closed(p, id) => {
                let Some(x) = self.peers.get_mut(&p) else { return };
                if x.link.as_ref().is_some_and(|l| l.id == id) {
                    x.link = None;
                    x.lost_at = Some(Instant::now());
                    x.next_dial = Instant::now() + Duration::from_millis(300);
                    x.backoff = Duration::from_secs(1);
                    self.drop_media(&p);
                    self.refresh_media();
                    self.publish(false);
                }
            }
            Ev::DialFailed(p, why) => {
                log::debug!("{} aranamadı: {why}", p.fmt_short());
                if let Some(x) = self.peers.get_mut(&p) {
                    x.dialing = false;
                    x.next_dial = Instant::now() + x.backoff;
                    x.backoff = (x.backoff * 2).min(Duration::from_secs(if x.lost_at.is_some() { 3 } else { 30 }));
                }
            }
            Ev::FileDone(hash, r) => match r {
                Ok(path) => {
                    self.net.transfers.lock().remove(&hash);
                    self.asked.remove(&hash);
                    if path.starts_with(&self.downloads) {
                        let n = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                        self.toast(format!("{n} indirildi"), false);
                    }
                    self.files.insert(hash, path);
                    self.save_files();
                    self.publish(false);
                }
                Err(e) => self.retry_file(hash, &e),
            },
        }
    }

    fn on_linked(&mut self, l: Link) {
        let p = l.peer;
        if p == self.me {
            l.conn.close(0u32.into(), b"");
            return;
        }
        let me = self.me;
        let x = self.peers.entry(p).or_insert_with(Peer::new);
        x.dialing = false;
        x.backoff = Duration::from_secs(1);
        if let Some(old) = &x.link {
            // İki taraf aynı anda aradı: ikisi de kimliği küçük olanın aramasını tutar.
            let lower = |l: &Link| (l.dialed_by_me) == (me < p);
            if old.session == l.session && old.dialed_by_me != l.dialed_by_me && lower(old) {
                l.conn.close(3u32.into(), b"cift");
                return;
            }
            old.conn.close(3u32.into(), b"cift");
        }
        let back = x.lost_at.take().is_some();
        x.voice = if back { x.voice } else { VoiceState::default() };
        log::info!("{} ({}) bağlandı", l.name, p.fmt_short());
        let (name, hue) = (l.name.clone(), l.hue);
        x.link = Some(l);
        x.rate = (0, 0, 0.0);
        self.drop_media(&p);
        self.learn(p, name, hue);
        for id in self.common(&p) {
            self.greet_room(id, Some(p));
        }
        self.save_rooms();
        self.send_voice_to(&p);
        self.refresh_media();
        self.publish(false);
    }

    fn common(&self, p: &PeerId) -> Vec<RoomId> {
        let Some(l) = self.peers.get(p).and_then(|x| x.link.as_ref()) else { return vec![] };
        self.rooms.iter().filter(|r| l.in_room(&r.id, &r.secret)).map(|r| r.id).collect()
    }

    /// Bağlanan kişiyi ortak odalarda üye say.
    fn learn(&mut self, p: PeerId, name: String, hue: u8) {
        let rooms = self.common(&p);
        for r in self.rooms.iter_mut().filter(|r| rooms.contains(&r.id)) {
            let m = r.members.entry(p).or_insert_with(|| Member { name: String::new(), hue, relay: None, left: false });
            m.name = name.clone();
            m.hue = hue;
            m.left = false;
        }
    }

    fn send_voice_to(&self, p: &PeerId) {
        let Some(l) = self.peers.get(p).and_then(|x| x.link.as_ref()) else { return };
        let sees = self.my.room.is_none_or(|id| self.common(p).contains(&id));
        l.send(Ctrl::Voice(if sees { self.my } else { VoiceState::default() }));
    }

    /// Üye listemi ve elimdeki mesajların özetini söyle.
    fn greet_room(&self, id: RoomId, only: Option<PeerId>) {
        let Some(r) = self.rooms.iter().find(|r| r.id == id) else { return };
        let relay = self.my_relay();
        let members = r
            .members
            .iter()
            .filter(|(_, m)| !m.left)
            .map(|(k, m)| MemberInfo {
                id: *k,
                name: m.name.clone(),
                hue: m.hue,
                relay: if *k == self.me { relay.clone() } else { m.relay.clone() },
            })
            .collect::<Vec<_>>();
        for l in self.peers.iter().filter(|(k, _)| only.is_none_or(|o| o == **k)).filter_map(|(_, x)| x.link.as_ref()) {
            if l.in_room(&r.id, &r.secret) {
                l.send(Ctrl::RoomInfo { room: id, name: r.name.clone(), members: members.clone() });
                l.send(Ctrl::Have { room: id, heads: r.log.heads_vec() });
            }
        }
    }

    fn on_ctrl(&mut self, p: PeerId, c: Ctrl) {
        // Odayla ilgili her şey için oda anahtarını bildiği kanıtlanmış olmalı.
        let room_ok = |s: &Self, r: &RoomId| s.common(&p).contains(r);
        match c {
            Ctrl::Hello { .. } => {}
            Ctrl::Proofs(v) => {
                let before = self.common(&p);
                if let Some(l) = self.peers.get_mut(&p).and_then(|x| x.link.as_mut()) {
                    l.learn_proofs(v);
                }
                let (name, hue) = match self.peers.get(&p).and_then(|x| x.link.as_ref()) {
                    Some(l) => (l.name.clone(), l.hue),
                    None => return,
                };
                self.learn(p, name, hue);
                for id in self.common(&p).into_iter().filter(|r| !before.contains(r)) {
                    let secret = self.rooms.iter().find(|r| r.id == id).map(|r| r.secret);
                    if let (Some(s), Some(l)) = (secret, self.peers.get(&p).and_then(|x| x.link.as_ref())) {
                        l.send(Ctrl::Proofs(vec![l.proof(&self.me, id, &s)]));
                    }
                    self.greet_room(id, Some(p));
                }
                self.send_voice_to(&p);
                self.save_rooms();
                self.publish(false);
            }
            Ctrl::RoomInfo { room, name: _, members } => {
                if !room_ok(self, &room) {
                    return;
                }
                let me = self.me;
                let Some(r) = self.rooms.iter_mut().find(|r| r.id == room) else { return };
                let mut changed = false;
                for m in members.into_iter().take(64) {
                    if m.id == me {
                        continue;
                    }
                    let direct = m.id == p;
                    let room_left = r.members.len() < 64;
                    match r.members.get_mut(&m.id) {
                        Some(x) => {
                            // Kişinin kendi söylediği, başkasının söylediğinden önce gelir.
                            if (direct || x.name.is_empty()) && !m.name.is_empty() {
                                x.name = m.name.chars().take(40).collect();
                                x.hue = m.hue;
                            }
                            if m.relay.is_some() && (direct || x.relay.is_none()) {
                                x.relay = m.relay;
                            }
                            changed = true;
                        }
                        None if room_left => {
                            r.members.insert(
                                m.id,
                                Member { name: m.name.chars().take(40).collect(), hue: m.hue, relay: m.relay, left: false },
                            );
                            changed = true;
                        }
                        None => {}
                    }
                }
                if changed {
                    self.save_rooms();
                    self.publish(false);
                    self.dial_missing();
                }
            }
            Ctrl::Profile { name, hue } => {
                let name: String = name.chars().filter(|c| !c.is_control()).take(40).collect();
                if let Some(l) = self.peers.get_mut(&p).and_then(|x| x.link.as_mut()) {
                    l.name = name.clone();
                    l.hue = hue;
                }
                self.learn(p, name, hue);
                self.save_rooms();
                self.publish(false);
            }
            Ctrl::Voice(mut v) => {
                if v.room.is_some_and(|r| !room_ok(self, &r)) {
                    v = VoiceState::default();
                }
                let Some(x) = self.peers.get_mut(&p) else { return };
                let old = std::mem::replace(&mut x.voice, v);
                if self.my.room.is_some() && old.room != v.room {
                    if v.room == self.my.room {
                        self.audio.play(Sound::Join);
                    } else if old.room == self.my.room {
                        self.audio.play(Sound::Leave);
                    }
                } else if v.room.is_some() && old.room.is_none() && self.my.room.is_none() {
                    // Biri odaya girdi, ben dışarıdayım: haber ver.
                    self.audio.play(Sound::Join);
                    self.state.lock().attention = true;
                    self.toast(format!("{} odada", self.name_of(&p)), false);
                }
                if self.my.room.is_some() && v.room == self.my.room && old.screen.is_none() && v.screen.is_some() {
                    self.audio.play(Sound::ShareOn);
                }
                self.refresh_media();
                self.publish(false);
            }
            Ctrl::Have { room, heads } => {
                if !room_ok(self, &room) {
                    return;
                }
                let Some(r) = self.rooms.iter().find(|r| r.id == room) else { return };
                let miss = r.log.missing_for(&heads);
                let Some(l) = self.peers.get(&p).and_then(|x| x.link.as_ref()) else { return };
                for c in miss.chunks(100) {
                    l.send(Ctrl::Msgs { room, msgs: c.to_vec() });
                }
                self.auto_fetch(room);
            }
            Ctrl::Msgs { room, msgs } => {
                if room_ok(self, &room) {
                    self.on_msgs(p, room, msgs);
                }
            }
            Ctrl::Typing { room } => {
                if room_ok(self, &room)
                    && let Some(r) = self.state.lock().rooms.iter_mut().find(|r| r.id == room)
                {
                    r.typing.insert(p, Instant::now());
                }
                (self.repaint)();
            }
            Ctrl::Watch { kind, on } => {
                let near = self.my.room.is_some() && self.peers.get(&p).is_some_and(|x| x.voice.room == self.my.room);
                let Some(l) = self.peers.get(&p).and_then(|x| x.link.as_ref()) else { return };
                if let Some((_, s)) = self.shares.get(&kind) {
                    if on && near {
                        self.watchers.insert((p, kind));
                        s.add(p, l.conn.clone(), l.hevc, l.floor.clone());
                    } else {
                        self.watchers.remove(&(p, kind));
                        s.remove(p);
                    }
                    self.refresh_media();
                }
            }
            Ctrl::NeedKey { kind } => {
                if let Some((_, s)) = self.shares.get(&kind) {
                    s.need_key(p);
                }
            }
            Ctrl::Slow { kind } => {
                if let Some((_, s)) = self.shares.get(&kind) {
                    s.slow(p);
                }
            }
            Ctrl::FileReq { hash, offset } => {
                let ours = self.common(&p);
                let known = self.rooms.iter().filter(|r| ours.contains(&r.id)).any(|r| {
                    r.log.msgs.iter().any(|m| matches!(&m.body, Body::File(f) if f.hash == hash))
                });
                let path = self.files.get(&hash).filter(|x| known && x.exists()).cloned();
                let Some(l) = self.peers.get(&p).and_then(|x| x.link.as_ref()) else { return };
                match path {
                    Some(path) => {
                        let conn = l.conn.clone();
                        tokio::spawn(async move {
                            if let Err(e) = net::send_file(conn, hash, path, offset).await {
                                log::info!("dosya gönderimi yarıda kaldı: {e:#}");
                            }
                        });
                    }
                    None => l.send(Ctrl::FileNone { hash }),
                }
            }
            Ctrl::FileNone { hash } => self.retry_file(hash, "karşı tarafta yok"),
            Ctrl::Leave { room } => {
                if !room_ok(self, &room) {
                    return;
                }
                if let Some(m) = self.rooms.iter_mut().find(|r| r.id == room).and_then(|r| r.members.get_mut(&p)) {
                    m.left = true;
                }
                if let Some(x) = self.peers.get_mut(&p) {
                    x.voice = VoiceState::default();
                }
                self.save_rooms();
                self.prune_peers();
                self.publish(false);
            }
        }
    }

    // ---------- zaman ----------

    fn dial_missing(&mut self) {
        let now = Instant::now();
        let mut todo: BTreeMap<PeerId, Option<String>> = BTreeMap::new();
        for r in &self.rooms {
            for (k, m) in r.members.iter().filter(|(k, m)| **k != self.me && !m.left) {
                let e = todo.entry(*k).or_default();
                if e.is_none() {
                    *e = m.relay.clone();
                }
            }
        }
        for (p, relay) in todo {
            let first = !self.peers.contains_key(&p);
            let x = self.peers.entry(p).or_insert_with(Peer::new);
            if first && self.me > p {
                // İkimiz aynı anda aramayalım: kimliği küçük olan önce arar.
                x.next_dial = now + Duration::from_millis(1500);
            }
            if x.link.is_some() || x.dialing || now < x.next_dial {
                continue;
            }
            x.dialing = true;
            self.net.dial(self.net.addr_of(p, relay.as_deref()));
        }
    }

    fn on_tick(&mut self) {
        let relay = self.my_relay();
        let online = relay.is_some() || self.net.local_only || self.peers.values().any(|p| p.link.is_some());
        if online && self.online_since.is_none() {
            self.online_since = Some(Instant::now());
            // İnternet geri geldi: herkesi hemen dene.
            for p in self.peers.values_mut() {
                p.next_dial = Instant::now();
                p.backoff = Duration::from_secs(2);
            }
            for r in 0..self.rooms.len() {
                self.greet_room(self.rooms[r].id, None);
            }
        } else if !online {
            self.online_since = None;
        }
        self.dial_missing();
        let mut left = vec![];
        for (k, p) in &mut self.peers {
            if p.lost_at.is_some_and(|t| t.elapsed() > Duration::from_secs(10)) {
                p.lost_at = None;
                if p.voice.room.is_some() {
                    left.push((*k, p.voice.room));
                }
                p.voice = VoiceState::default();
            }
            if let Some(l) = &p.link {
                let paths = l.conn.paths();
                if let Some(x) = paths.iter().find(|x| x.is_selected()) {
                    let s = x.stats();
                    let (dl, ds) = (s.lost_packets.saturating_sub(p.rate.0), s.sent_packets.saturating_sub(p.rate.1));
                    if ds > 100 || s.sent_packets < p.rate.1 {
                        let now = if ds > 0 { dl as f32 / ds as f32 } else { 0.0 };
                        p.rate = (s.lost_packets, s.sent_packets, p.rate.2 * 0.6 + now * 0.4);
                    }
                }
            }
        }
        for (_, r) in left {
            if r == self.my.room {
                self.audio.play(Sound::Leave);
            }
        }
        // Cevapsız kalan dosya istekleri
        let dead: Vec<[u8; 32]> = self
            .net
            .transfers
            .lock()
            .iter()
            .filter(|(h, t)| {
                !t.active.load(Ordering::SeqCst)
                    && self.asked.get(*h).is_none_or(|a| a.0.elapsed() > Duration::from_secs(10))
            })
            .map(|(h, _)| *h)
            .collect();
        for h in dead {
            self.retry_file(h, "cevap yok");
        }
        if self.cfg_dirty.is_some_and(|t| t.elapsed() > Duration::from_millis(700)) {
            self.cfg_dirty = None;
            if let Err(e) = self.store.save_config(&self.cfg) {
                self.toast(format!("Ayarlar kaydedilemedi: {e}"), true);
            }
        }
        {
            let mut s = self.state.lock();
            s.net = match (online, self.online_since) {
                (true, _) => NetStatus::Online,
                _ if s.net == NetStatus::Starting => NetStatus::Starting,
                _ => NetStatus::Offline,
            };
            s.toasts.retain(|t| t.at.elapsed() < Duration::from_secs(5));
            // Yalnız bağlantı göstergeleri değişti; tüm odaları yeniden kurmaya gerek yok.
            for r in &mut s.rooms {
                for m in &mut r.members {
                    let p = self.peers.get(&m.id);
                    m.link = p.and_then(|p| p.link.as_ref().map(|l| view(l, p.rate.2)));
                    m.flaky = p.is_some_and(|p| p.link.is_none() && p.lost_at.is_some());
                    m.voice = p.map(|p| p.voice).unwrap_or_default();
                }
                r.typing.retain(|_, t| t.elapsed() < Duration::from_secs(4));
            }
            // Boşta pencereyi boşuna çizdirme: pil ve işlemci.
            let mut h = std::hash::DefaultHasher::new();
            (s.net as u8, s.toasts.len()).hash(&mut h);
            for r in &s.rooms {
                r.typing.len().hash(&mut h);
                for m in &r.members {
                    let l = m.link.map(|l| (l.direct, l.rtt_ms / 5, l.loss_permille / 10));
                    (l, m.flaky, m.voice.room.is_some()).hash(&mut h);
                }
            }
            let h = h.finish();
            if h == self.seen && self.my.room.is_none() {
                return;
            }
            self.seen = h;
        }
        (self.repaint)();
    }
}

fn view(l: &Link, loss: f32) -> LinkView {
    let paths = l.conn.paths();
    let p = paths.iter().find(|p| p.is_selected()).or_else(|| paths.iter().next());
    LinkView {
        direct: p.as_ref().is_some_and(|p| !p.is_relay()),
        rtt_ms: p.as_ref().map_or(0, |p| p.rtt().as_millis() as u32),
        loss_permille: (loss * 1000.0) as u32,
    }
}

pub fn downloads_dir() -> PathBuf {
    dirs::download_dir().unwrap_or_else(|| Path::new(".").into())
}
