//! Ses motoru.
//!
//! Tek bir iş parçacığı her şeyi 10 ms'lik adımlarla yürütür:
//! mikrofon → yankı/gürültü/seviye → Opus → arkadaşlar,
//! arkadaşlar → gecikme tamponu → karıştır → hoparlör.
//! Aygıt geri çağrıları yalnız kilitsiz halkalara yazar/okur, asla beklemez.

mod awake;
mod device;
mod jitter;
mod process;
mod resample;
mod sounds;

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use arc_swap::ArcSwap;
use bytes::{Bytes, BytesMut};
use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use iroh::endpoint::Connection;
use parking_lot::Mutex;

pub use device::{list_inputs, list_outputs};
pub use sounds::Sound;

use crate::{
    proto::{DG_SCREEN_AUDIO, DG_VOICE, PeerId},
    store::Noise,
};
use jitter::Jitter;
use process::Processor;

pub const RATE: usize = 48_000;
/// 10 ms
pub const STEP: usize = 480;
/// Opus çerçevesi: 20 ms
pub const FRAME: usize = 960;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub input: Option<String>,
    pub output: Option<String>,
    pub noise: Noise,
    pub echo: bool,
    pub agc: bool,
    pub in_gain: f32,
    pub out_gain: f32,
    pub sounds: bool,
}

/// Kayan nokta seviye, atomik.
#[derive(Default)]
pub struct Level(AtomicU32);
impl Level {
    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
    fn set(&self, v: f32) {
        self.0.store(v.to_bits(), Ordering::Relaxed)
    }
    /// Hızlı yüksel, yavaş in: konuşma halkası titremesin.
    fn follow(&self, v: f32) {
        let c = self.get();
        self.set(if v > c { v } else { c * 0.86 + v * 0.14 });
    }
}

pub struct Shared {
    pub muted: AtomicBool,
    pub deaf: AtomicBool,
    pub mic_level: Level,
    /// Ayarlarda mikrofonunu duyma testi
    pub loopback: AtomicBool,
    pub mic_ok: AtomicBool,
    pub out_ok: AtomicBool,
    pub error: Mutex<Option<String>>,
    settings: ArcSwap<Settings>,
    /// Aynı odadaki arkadaşların bağlantıları
    voice: ArcSwap<Vec<(PeerId, Connection)>>,
    /// Ekran sesimi dinleyenler
    screen: ArcSwap<Vec<(PeerId, Connection)>>,
    gains: ArcSwap<HashMap<PeerId, f32>>,
    levels: ArcSwap<HashMap<PeerId, Arc<PeerAudio>>>,
    pub sent: AtomicU64,
}

#[derive(Default)]
pub struct PeerAudio {
    pub level: Level,
    /// binde kayıp
    pub loss: AtomicU32,
    /// tampon gecikmesi ms
    pub delay: AtomicU32,
}

enum In {
    Packet(PeerId, Bytes),
    Screen(Vec<f32>),
    Sound(Sound),
    Active(bool),
    Reopen,
    Stop,
}

/// Gerçek ses kartı yerine testte verilen uçlar.
pub struct Fake {
    pub mic: Box<dyn FnMut(&mut [f32]) + Send>,
    pub speaker: Box<dyn FnMut(&[f32]) + Send>,
}

#[derive(Clone)]
pub struct Audio {
    pub shared: Arc<Shared>,
    tx: Sender<In>,
}

impl Audio {
    pub fn start(settings: Settings, fake: Option<Fake>) -> Self {
        let shared = Arc::new(Shared {
            muted: false.into(),
            deaf: false.into(),
            mic_level: Level::default(),
            loopback: false.into(),
            mic_ok: true.into(),
            out_ok: true.into(),
            error: Mutex::new(None),
            settings: ArcSwap::from_pointee(settings),
            voice: ArcSwap::from_pointee(vec![]),
            screen: ArcSwap::from_pointee(vec![]),
            gains: ArcSwap::from_pointee(HashMap::new()),
            levels: ArcSwap::from_pointee(HashMap::new()),
            sent: AtomicU64::new(0),
        });
        let (tx, rx) = unbounded();
        let s = shared.clone();
        let _ = std::thread::Builder::new().name("telsiz-ses".into()).spawn(move || Engine::new(s, rx, fake).run());
        Self { shared, tx }
    }

    pub fn packet(&self, p: PeerId, b: Bytes) {
        let _ = self.tx.send(In::Packet(p, b));
    }
    pub fn screen_pcm(&self, b: &[f32]) {
        // Motor kapalıysa birikmesin.
        if self.tx.len() < 400 {
            let _ = self.tx.send(In::Screen(b.to_vec()));
        }
    }
    pub fn play(&self, s: Sound) {
        let _ = self.tx.send(In::Sound(s));
    }
    pub fn set_active(&self, on: bool) {
        let _ = self.tx.send(In::Active(on));
    }
    pub fn set_settings(&self, s: Settings) {
        let old = self.shared.settings.load_full();
        let reopen = old.input != s.input || old.output != s.output;
        self.shared.settings.store(Arc::new(s));
        if reopen {
            let _ = self.tx.send(In::Reopen);
        }
    }
    pub fn set_voice(&self, v: Vec<(PeerId, Connection)>) {
        self.shared.voice.store(Arc::new(v));
    }
    pub fn set_screen(&self, v: Vec<(PeerId, Connection)>) {
        self.shared.screen.store(Arc::new(v));
    }
    pub fn set_gains(&self, g: HashMap<PeerId, f32>) {
        self.shared.gains.store(Arc::new(g));
    }
    pub fn peer(&self, p: &PeerId) -> Option<Arc<PeerAudio>> {
        self.shared.levels.load().get(p).cloned()
    }
    pub fn stop(&self) {
        let _ = self.tx.send(In::Stop);
    }
}

/// Ses paketi: tür, sıra, önceki çerçevenin boyu, önceki çerçeve, bu çerçeve.
/// Her çerçeve iki kez gider; tek tük kayıplar hiç duyulmaz.
fn pack(kind: u8, seq: u32, prev: &[u8], cur: &[u8]) -> Bytes {
    let mut b = BytesMut::with_capacity(7 + prev.len() + cur.len());
    b.extend_from_slice(&[kind]);
    b.extend_from_slice(&seq.to_le_bytes());
    b.extend_from_slice(&(prev.len() as u16).to_le_bytes());
    b.extend_from_slice(prev);
    b.extend_from_slice(cur);
    b.freeze()
}

fn unpack(b: &Bytes) -> Option<(u8, u32, Bytes, Bytes)> {
    if b.len() < 8 {
        return None;
    }
    let seq = u32::from_le_bytes([b[1], b[2], b[3], b[4]]);
    let n = u16::from_le_bytes([b[5], b[6]]) as usize;
    if 7 + n > b.len() {
        return None;
    }
    Some((b[0], seq, b.slice(7..7 + n), b.slice(7 + n..)))
}

struct Tx {
    enc: opus::Encoder,
    ch: usize,
    kind: u8,
    seq: u32,
    prev: Vec<u8>,
    acc: Vec<f32>,
}

impl Tx {
    fn new(kind: u8, ch: usize, bps: i32) -> anyhow::Result<Self> {
        let (c, app) = if ch == 2 {
            (opus::Channels::Stereo, opus::Application::Audio)
        } else {
            (opus::Channels::Mono, opus::Application::Voip)
        };
        let mut enc = opus::Encoder::new(RATE as u32, c, app)?;
        enc.set_bitrate(opus::Bitrate::Bits(bps))?;
        enc.set_complexity(9)?;
        enc.set_max_bandwidth(opus::Bandwidth::Fullband)?;
        enc.set_dtx(ch == 1)?;
        Ok(Self { enc, ch, kind, seq: 0, prev: vec![], acc: vec![] })
    }

    fn push(&mut self, pcm: &[f32], mut send: impl FnMut(Bytes)) {
        self.acc.extend_from_slice(pcm);
        let n = FRAME * self.ch;
        while self.acc.len() >= n {
            let mut out = [0u8; 1400];
            // Datagram tek pakete sığmalı: iki çerçeve + başlık < 1150 bayt.
            match self.enc.encode_float(&self.acc[..n], &mut out[..560]) {
                Ok(k) => {
                    send(pack(self.kind, self.seq, &self.prev, &out[..k]));
                    self.prev = out[..k].to_vec();
                    self.seq = self.seq.wrapping_add(1);
                }
                Err(e) => log::warn!("opus: {e}"),
            }
            self.acc.drain(..n);
        }
    }
}

struct PeerRx {
    voice: Jitter,
    screen: Option<Jitter>,
    info: Arc<PeerAudio>,
    last: Instant,
}

struct Engine {
    sh: Arc<Shared>,
    rx: Receiver<In>,
    fake: Option<Fake>,
    io: Option<device::Io>,
    active: bool,
    proc: Processor,
    mic_tx: Option<Tx>,
    scr_tx: Option<Tx>,
    peers: HashMap<PeerId, PeerRx>,
    voices: Vec<sounds::Voice>,
    /// Çalacak kısa ses kalmadıysa aygıtı kapatmak için
    linger: Instant,
    loop_ring: Vec<f32>,
    awake: Option<awake::Awake>,
}

impl Engine {
    fn new(sh: Arc<Shared>, rx: Receiver<In>, fake: Option<Fake>) -> Self {
        Self {
            sh,
            rx,
            fake,
            io: None,
            active: false,
            proc: Processor::new(),
            mic_tx: None,
            scr_tx: None,
            peers: HashMap::new(),
            voices: vec![],
            linger: Instant::now(),
            loop_ring: vec![],
            awake: None,
        }
    }

    fn run(mut self) {
        device::raise_priority();
        let mut retry = Instant::now();
        let mut check = Instant::now();
        let mut fake_next = Instant::now();
        loop {
            let want = self.active || self.sh.loopback.load(Ordering::Relaxed) || !self.voices.is_empty();
            let timeout = if want { Duration::from_millis(4) } else { Duration::from_millis(200) };
            match self.rx.recv_timeout(timeout) {
                Ok(m) => {
                    if !self.handle(m) {
                        return;
                    }
                    while let Ok(m) = self.rx.try_recv() {
                        if !self.handle(m) {
                            return;
                        }
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
                Err(_) => {}
            }
            if want {
                self.linger = Instant::now();
            }
            if self.fake.is_some() {
                if !want {
                    fake_next = Instant::now();
                    continue;
                }
                while Instant::now() >= fake_next {
                    fake_next += Duration::from_millis(10);
                    let mut mic = [0f32; STEP];
                    if let Some(f) = self.fake.as_mut() {
                        (f.mic)(&mut mic);
                    }
                    let out = self.mix();
                    if let Some(f) = self.fake.as_mut() {
                        (f.speaker)(&out);
                    }
                    self.capture(&mic);
                }
                continue;
            }
            // Aygıtlar yalnız gerekince açık: boşta mikrofon ışığı yanmasın, pil yemesin.
            if !want && self.linger.elapsed() > Duration::from_millis(600) {
                if self.io.take().is_some() {
                    self.sh.mic_level.set(0.0);
                }
                continue;
            }
            let need_mic = self.active || self.sh.loopback.load(Ordering::Relaxed);
            // Açılamayan aygıtı (izin yeni verilmiş, kulaklık yeni takılmış) arada bir yeniden dene.
            let again = Instant::now() >= retry;
            let broken = self.io.as_ref().is_some_and(|io| {
                io.broken()
                    || (need_mic && !io.has_mic_tried())
                    || (again && (!io.out_ok() || (need_mic && !io.mic_ok())))
            });
            if broken {
                self.io = None;
            }
            // Kulaklık takılınca sistem varsayılanı değişir; peşinden git.
            if check.elapsed() > Duration::from_secs(2) {
                check = Instant::now();
                let s = self.sh.settings.load();
                if self.io.as_ref().is_some_and(|io| io.default_changed(&s)) {
                    log::info!("varsayılan ses aygıtı değişti");
                    self.io = None;
                }
            }
            if self.io.is_none() && want && Instant::now() >= retry {
                let s = self.sh.settings.load_full();
                let io = device::Io::open(&s, need_mic);
                self.sh.mic_ok.store(!need_mic || io.mic_ok(), Ordering::Relaxed);
                self.sh.out_ok.store(io.out_ok(), Ordering::Relaxed);
                *self.sh.error.lock() = io.error();
                if !io.out_ok() || (need_mic && !io.mic_ok()) {
                    retry = Instant::now() + Duration::from_millis(if io.waiting() { 400 } else { 3000 });
                }
                self.io = Some(io);
                self.proc.reset();
            }
            self.pump();
        }
    }

    fn handle(&mut self, m: In) -> bool {
        match m {
            In::Packet(p, b) => self.on_packet(p, b),
            In::Screen(pcm) => {
                let list = self.sh.screen.load();
                if list.is_empty() {
                    self.scr_tx = None;
                    return true;
                }
                if self.scr_tx.is_none() {
                    self.scr_tx = Tx::new(DG_SCREEN_AUDIO, 2, 160_000).ok();
                }
                if let Some(t) = &mut self.scr_tx {
                    t.push(&pcm, |b| {
                        for (_, c) in list.iter() {
                            let _ = c.send_datagram(b.clone());
                        }
                    });
                }
            }
            In::Sound(s) => {
                if self.sh.settings.load().sounds {
                    self.voices.push(sounds::Voice::new(s));
                }
            }
            In::Active(on) => {
                self.active = on;
                self.awake = on.then(awake::Awake::new);
                if !on {
                    self.peers.clear();
                    self.mic_tx = None;
                    self.publish_levels();
                }
            }
            In::Reopen => self.io = None,
            In::Stop => return false,
        }
        true
    }

    fn publish_levels(&self) {
        self.sh.levels.store(Arc::new(self.peers.iter().map(|(k, v)| (*k, v.info.clone())).collect()));
    }

    fn on_packet(&mut self, p: PeerId, b: Bytes) {
        if !self.active {
            return;
        }
        let Some((kind, seq, prev, cur)) = unpack(&b) else { return };
        if !self.peers.contains_key(&p) {
            let Ok(voice) = Jitter::new(1) else { return };
            self.peers.insert(p, PeerRx { voice, screen: None, info: Arc::default(), last: Instant::now() });
            self.publish_levels();
        }
        let Some(pr) = self.peers.get_mut(&p) else { return };
        pr.last = Instant::now();
        let j = match kind {
            DG_VOICE => &mut pr.voice,
            DG_SCREEN_AUDIO => {
                if pr.screen.is_none() {
                    pr.screen = Jitter::new(2).ok();
                }
                let Some(j) = pr.screen.as_mut() else { return };
                j
            }
            _ => return,
        };
        if !prev.is_empty() && seq > 0 {
            j.push(seq - 1, prev, true);
        }
        j.push(seq, cur, false);
    }

    /// Aygıt halkalarını besle/boşalt.
    fn pump(&mut self) {
        let Some(mut io) = self.io.take() else { return };
        for _ in 0..12 {
            let mut busy = false;
            // Önce hoparlör: yankı engelleyici çalınanı mikrofondan önce görmeli.
            if io.needs_output() {
                let out = self.mix();
                io.push_output(&out);
                busy = true;
            }
            let mut mic = [0f32; STEP];
            if io.pop_mic(&mut mic) {
                self.capture(&mic);
                busy = true;
            }
            if !busy {
                break;
            }
        }
        self.io = Some(io);
    }

    fn mix(&mut self) -> [f32; STEP * 2] {
        let mut out = [0f32; STEP * 2];
        let gains = self.sh.gains.load();
        let now = Instant::now();
        let n0 = self.peers.len();
        self.peers.retain(|_, p| now - p.last < Duration::from_secs(5));
        if self.peers.len() != n0 {
            self.publish_levels();
        }
        let deaf = self.sh.deaf.load(Ordering::Relaxed);
        for (id, p) in &mut self.peers {
            let g = gains.get(id).copied().unwrap_or(1.0);
            let mut mono = [0f32; STEP];
            p.voice.pull(&mut mono);
            let peak = mono.iter().fold(0f32, |a, b| a.max(b.abs()));
            p.info.level.follow(peak);
            p.info.loss.store(p.voice.loss_permille(), Ordering::Relaxed);
            p.info.delay.store(p.voice.delay_ms(), Ordering::Relaxed);
            for (o, m) in out.chunks_exact_mut(2).zip(mono) {
                o[0] += m * g;
                o[1] += m * g;
            }
            if let Some(j) = &mut p.screen {
                let mut st = [0f32; STEP * 2];
                j.pull(&mut st);
                for (o, m) in out.iter_mut().zip(st) {
                    *o += m * g;
                }
            }
        }
        if deaf {
            out = [0.0; STEP * 2];
        }
        if self.sh.loopback.load(Ordering::Relaxed) {
            let n = STEP.min(self.loop_ring.len());
            for (o, m) in out.chunks_exact_mut(2).zip(self.loop_ring.drain(..n)) {
                o[0] += m;
                o[1] += m;
            }
        } else {
            self.loop_ring.clear();
        }
        for v in &mut self.voices {
            v.render(&mut out);
        }
        self.voices.retain(|v| !v.done());
        let g = self.sh.settings.load().out_gain;
        for o in &mut out {
            // Birkaç kişi aynı anda bağırınca cızırdamak yerine yumuşak tavan.
            let x = *o * g;
            *o = if x.abs() <= 0.8 { x } else { x.signum() * (0.8 + 0.2 * ((x.abs() - 0.8) / 0.2).tanh()) };
        }
        self.proc.render(&out);
        out
    }

    fn capture(&mut self, mic: &[f32; STEP]) {
        let s = self.sh.settings.load();
        let mut pcm = *mic;
        for x in &mut pcm {
            *x *= s.in_gain;
        }
        self.proc.capture(&mut pcm, &s);
        let muted = self.sh.muted.load(Ordering::Relaxed);
        let peak = pcm.iter().fold(0f32, |a, b| a.max(b.abs()));
        self.sh.mic_level.follow(peak);
        if self.sh.loopback.load(Ordering::Relaxed) && self.loop_ring.len() < RATE {
            self.loop_ring.extend_from_slice(&pcm);
        }
        if !self.active {
            return;
        }
        if muted {
            // Susturulunca kodlayıcıda yarım kalan ses, açınca çıkmasın.
            if let Some(t) = &mut self.mic_tx {
                t.acc.clear();
                t.prev.clear();
            }
            return;
        }
        let list = self.sh.voice.load();
        if self.mic_tx.is_none() {
            self.mic_tx = Tx::new(DG_VOICE, 1, 96_000).map_err(|e| log::error!("opus: {e}")).ok();
        }
        let sent = &self.sh.sent;
        if let Some(t) = &mut self.mic_tx {
            t.push(&pcm, |b| {
                sent.fetch_add(1, Ordering::Relaxed);
                for (_, c) in list.iter() {
                    let _ = c.send_datagram(b.clone());
                }
            });
        }
    }
}

/// Aygıt listesi yavaş olabildiği için arka planda.
pub fn list_devices() -> Receiver<(Vec<String>, Vec<String>)> {
    let (tx, rx) = bounded(1);
    std::thread::spawn(move || {
        let _ = tx.send((list_inputs(), list_outputs()));
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_roundtrip() {
        let b = pack(1, 77, &[1, 2, 3], &[9, 8]);
        let (k, s, p, c) = unpack(&b).unwrap();
        assert_eq!((k, s, &p[..], &c[..]), (1, 77, &[1u8, 2, 3][..], &[9u8, 8][..]));
        assert!(unpack(&Bytes::from_static(&[1, 0, 0, 0, 0, 255, 255, 0])).is_none());
        assert!(unpack(&Bytes::from_static(&[1])).is_none());
    }

    #[test]
    fn two_frames_fit_in_one_datagram() {
        let mut t = Tx::new(DG_SCREEN_AUDIO, 2, 160_000).unwrap();
        let mut max = 0;
        for i in 0..100 {
            let pcm: Vec<f32> = (0..FRAME * 2).map(|k| ((k * 7919 + i * 31) % 997) as f32 / 997.0 - 0.5).collect();
            t.push(&pcm, |b| max = max.max(b.len()));
        }
        assert!(max > 300 && max < 1150, "{max}");
    }
}
