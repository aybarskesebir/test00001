//! Yayını izleyenlere dağıtır ve kaliteyi bağlantıya göre ayarlar.
//!
//! Kural basit: gönderdiğimiz karelerin karşıya ulaşma süresi uzamaya
//! başladıysa hat dolmuştur, hemen kıs. Rahatsa yavaş yavaş aç. Böylece
//! ses hiçbir zaman görüntünün arkasında kuyruğa girmez.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use bytes::Bytes;
use iroh::endpoint::Connection;
use parking_lot::Mutex;
use tokio::sync::mpsc;

use super::{EncCfg, Encoded, Sinks, Source, Target, fit};
use crate::{
    cc::Floor,
    proto::{Codec, Kind, PeerId, UNI_VIDEO, VideoHead},
    store::Quality,
};

/// (en çok piksel, fps, HEVC için gereken en az bit hızı)
// 4K 30 bilerek yok: aynı hızda 1440p 60 göze daha iyi geliyor.
const RUNGS: [(u64, u32, u32); 7] = [
    (3840 * 2160, 60, 14_000_000),
    (2560 * 1440, 60, 7_000_000),
    (1920 * 1080, 60, 4_000_000),
    (1920 * 1080, 30, 2_200_000),
    (1280 * 720, 30, 1_000_000),
    (960 * 540, 30, 500_000),
    (640 * 360, 15, 0),
];

fn codec_mul(c: Codec) -> f64 {
    match c {
        Codec::Hevc => 1.0,
        Codec::H264 => 1.5,
    }
}

pub fn max_bps(w: u32, h: u32, fps: u32, c: Codec) -> u32 {
    let v = (w as f64 * h as f64) * fps as f64 * 0.09 * codec_mul(c);
    v.clamp(400_000.0, 60_000_000.0) as u32
}

/// Eldeki bit hızına göre basamak seç. `cur` verilirse ileri geri zıplamamak
/// için yukarı çıkarken pay bırakır.
pub fn pick_rung(bps: u32, cap: (u32, u32), native: (u32, u32, u32), c: Codec, cur: Option<usize>) -> usize {
    let cap_px = (cap.0 as u64 * cap.0 as u64 * 16 / 9).min(native.0 as u64 * native.1 as u64);
    let cap_fps = cap.1.min(native.2);
    let ok = |i: usize| {
        let (px, fps, _) = RUNGS[i];
        // Kaynağın zaten sığdığı en küçük basamağın üstüne çıkmanın anlamı yok.
        let useless_px = i + 1 < RUNGS.len() && RUNGS[i + 1].0 >= cap_px && px > cap_px && RUNGS[i + 1].1 >= fps.min(cap_fps);
        let useless_fps = i + 1 < RUNGS.len() && fps > cap_fps && RUNGS[i + 1].0 == px;
        !useless_px && !useless_fps
    };
    let need = |i: usize| {
        let (px, fps, min) = RUNGS[i];
        let real = (px.min(cap_px) as f64 / px as f64) * (fps.min(cap_fps) as f64 / fps as f64);
        min as f64 * codec_mul(c) * real
    };
    for i in 0..RUNGS.len() {
        if !ok(i) {
            continue;
        }
        let pay = match cur {
            Some(k) if i < k => 1.25,
            Some(k) if i == k => 0.85,
            _ => 1.0,
        };
        if bps as f64 >= need(i) * pay {
            return i;
        }
    }
    RUNGS.len() - 1
}

pub fn rung_cfg(i: usize, bps: u32, cap: (u32, u32), native: (u32, u32, u32), c: Codec) -> EncCfg {
    let cap_px = cap.0 as u64 * cap.0 as u64 * 16 / 9;
    let (w, h) = fit(native.0, native.1, RUNGS[i].0.min(cap_px));
    let fps = RUNGS[i].1.min(cap.1).min(native.2).max(5);
    EncCfg { codec: c, w, h, fps, bps: bps.min(max_bps(w, h, fps, c)) }
}

/// Bir izleyicinin hattını dinleyip ne kadar basabileceğimizi tahmin eder.
pub struct Rate {
    pub bps: f64,
    ceiling: Option<(f64, Instant)>,
    calm_since: Instant,
    last_cut: Instant,
    last_up: Instant,
    min_delay: Duration,
}

pub struct Obs {
    /// Son karelerin karşıya varma süresi (en kötüsü)
    pub delay: Duration,
    pub rtt: Duration,
    /// Son bir saniyede gerçekten ulaşan
    pub delivered_bps: f64,
    pub loss: f64,
}

impl Rate {
    pub fn new(bps: f64, now: Instant) -> Self {
        Self {
            bps,
            ceiling: None,
            calm_since: now,
            last_cut: now - Duration::from_secs(10),
            last_up: now,
            min_delay: Duration::from_millis(300),
        }
    }

    pub fn update(&mut self, now: Instant, o: &Obs, max: f64) -> f64 {
        self.min_delay = self.min_delay.min(o.rtt.max(Duration::from_millis(2)));
        // Bir paket kaybolup yeniden istenince kare ~1 gidiş dönüş gecikir; bu
        // tıkanıklık değil. Ancak ondan fazlası kuyruk demek.
        let slack = Duration::from_millis(70) + self.min_delay * 5 / 4;
        let over = o.delay > self.min_delay + slack || o.loss > 0.12;
        if over {
            self.calm_since = now;
            let since = now - self.last_cut;
            if since > Duration::from_millis(400) + self.min_delay {
                // Ulaşan miktar hattın gerçek kapasitesi; biraz altına in ki kuyruk boşalsın.
                let cap = if o.delivered_bps > self.bps * 0.3 { o.delivered_bps } else { self.bps };
                // Çok birikmişse (hat bir anda daraldı) daha derine in, yoksa kuyruk erimez.
                let k = if o.delay > self.min_delay + Duration::from_millis(400) { 0.5 } else { 0.85 };
                self.bps = (cap * k).min(self.bps * 0.85).max(self.bps * 0.2);
                self.ceiling = Some((cap, now));
                self.last_cut = now;
            }
        } else if now - self.calm_since > Duration::from_millis(1200) && now - self.last_up > Duration::from_millis(400) {
            self.last_up = now;
            // Hat boşken (duran ekran) hızı artırmak bir şey kanıtlamaz.
            let busy = o.delivered_bps > self.bps * 0.45;
            // Tavana yaklaşınca yavaşla, bir süre sonra yeniden yokla.
            let k = match self.ceiling {
                Some((c, t)) if self.bps > c * 0.82 => {
                    // Son %8'i boş bırak: o pay sesin gecikmesiz geçmesi için.
                    match now - t < Duration::from_secs(25) {
                        true if self.bps > c * 0.92 => 1.0,
                        true => 1.01,
                        false => 1.04,
                    }
                }
                _ => 1.10,
            };
            if busy {
                self.bps *= k;
            }
        }
        self.bps = self.bps.clamp(250_000.0, max.max(250_000.0));
        self.bps
    }
}

#[derive(Default)]
struct Flight {
    out: VecDeque<(u32, Instant, usize)>,
    acked: VecDeque<(Instant, usize)>,
    delays: VecDeque<(Instant, Duration)>,
}

struct Watcher {
    conn: Connection,
    hevc: bool,
    tx: mpsc::UnboundedSender<(u32, Bytes, Bytes)>,
    flight: Arc<Mutex<Flight>>,
    rate: Rate,
    skipping: bool,
    lost: u64,
    sent: u64,
    loss: f64,
    floor: Arc<Floor>,
    slot: usize,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.floor.set(self.slot, 0);
        self.task.abort();
    }
}

fn path_stats(c: &Connection) -> (Duration, u64, u64, bool) {
    let p = c.paths();
    let v = p.iter().find(|p| p.is_selected()).or_else(|| p.iter().next());
    match v {
        Some(p) => {
            let s = p.stats();
            (p.rtt(), s.lost_packets, s.sent_packets, p.is_relay())
        }
        None => (Duration::from_millis(200), 0, 0, false),
    }
}

impl Watcher {
    fn new(conn: Connection, hevc: bool, kind: Kind, floor: Arc<Floor>) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<(u32, Bytes, Bytes)>();
        let flight = Arc::new(Mutex::new(Flight::default()));
        let (c, fl) = (conn.clone(), flight.clone());
        let task = tokio::spawn(async move {
            while let Some((seq, head, data)) = rx.recv().await {
                let Ok(mut s) = c.open_uni().await else { break };
                // Eski kare hep önce biter; kamera, ekranın önünde.
                let base = if kind == Kind::Camera { 2_000_000 } else { 1_000_000 };
                let _ = s.set_priority(base - (seq % 1_000_000) as i32);
                let len = data.len();
                if s.write_all_chunks(&mut [head, data]).await.is_err() || s.finish().is_err() {
                    fl.lock().out.retain(|x| x.0 != seq);
                    continue;
                }
                let fl = fl.clone();
                tokio::spawn(async move {
                    let _ = s.stopped().await;
                    let now = Instant::now();
                    let mut f = fl.lock();
                    if let Some(i) = f.out.iter().position(|x| x.0 == seq) {
                        let (_, t, _) = f.out.remove(i).unwrap_or((seq, now, 0));
                        f.delays.push_back((now, now - t));
                        f.acked.push_back((now, len));
                    }
                });
            }
        });
        let (_, lost, sent, relay) = path_stats(&conn);
        let start = if relay { 1_500_000.0 } else { 8_000_000.0 };
        Self {
            conn,
            hevc,
            tx,
            flight,
            rate: Rate::new(start, Instant::now()),
            skipping: true,
            lost,
            sent,
            loss: 0.0,
            floor,
            slot: kind.idx(),
            task,
        }
    }

    fn observe(&mut self, now: Instant) -> Obs {
        let (rtt, lost, sent, _) = path_stats(&self.conn);
        let (dl, ds) = (lost.saturating_sub(self.lost), sent.saturating_sub(self.sent));
        if ds > 200 {
            self.loss = dl as f64 / ds as f64;
            self.lost = lost;
            self.sent = sent;
        }
        let mut f = self.flight.lock();
        while f.acked.front().is_some_and(|x| now - x.0 > Duration::from_secs(1)) {
            f.acked.pop_front();
        }
        while f.delays.front().is_some_and(|x| now - x.0 > Duration::from_millis(300)) {
            f.delays.pop_front();
        }
        // Hız kısıldıktan sonra kuyruktaki eski kareler hâlâ geç gelir; onlara
        // bakıp bir daha kısmak hızı gereksiz yere dibe indirir.
        let cut = self.rate.last_cut;
        let waiting = f.out.iter().find(|x| x.1 > cut || now - cut > Duration::from_secs(1)).map(|x| now - x.1).unwrap_or_default();
        // Tek bir büyük anahtar kare yüzünden panik olmasın diye en kötüyü değil ortancayı al.
        let mut d: Vec<_> = f.delays.iter().filter(|x| x.0 - x.1 > cut).map(|x| x.1).collect();
        let mid = if d.is_empty() {
            Duration::ZERO
        } else {
            let k = d.len() / 2;
            *d.select_nth_unstable(k).1
        };
        let hopeless = if waiting > Duration::from_millis(350) + rtt { waiting } else { Duration::ZERO };
        Obs {
            delay: mid.max(hopeless),
            rtt,
            delivered_bps: f.acked.iter().map(|x| x.1 as f64 * 8.0).sum(),
            loss: self.loss,
        }
    }
}

enum Msg {
    Frame(Encoded),
    Add(PeerId, Connection, bool, Arc<Floor>),
    Remove(PeerId),
    NeedKey(PeerId),
    Slow(PeerId),
    Quality(Quality),
}

/// Arayüzde "4K 60 · 28 Mbps" diye gösterilen canlı bilgi.
#[derive(Default)]
pub struct Live {
    pub w: AtomicU32,
    pub h: AtomicU32,
    pub fps: AtomicU32,
    pub kbps: AtomicU32,
    pub watchers: AtomicU32,
    pub hevc: AtomicBool,
}

pub struct Share {
    tx: mpsc::UnboundedSender<Msg>,
    pub live: Arc<Live>,
    pub has_audio: bool,
}

impl Share {
    /// Kaynağı açar. Kaynak `ended` derse `on_end` çağrılır.
    pub fn start(
        rt: &tokio::runtime::Handle,
        kind: Kind,
        epoch: u32,
        target: &Target,
        quality: Quality,
        preview: Option<Arc<super::FrameSlot>>,
        audio: Option<Box<dyn Fn(&[f32]) + Send + Sync>>,
        on_end: Box<dyn Fn(String) + Send + Sync>,
    ) -> Result<Share> {
        let (tx, rx) = mpsc::unbounded_channel();
        let ftx = tx.clone();
        let has_audio = audio.is_some();
        let sinks = Arc::new(Sinks {
            frame: Box::new(move |e| {
                let _ = ftx.send(Msg::Frame(e));
            }),
            preview,
            audio,
            ended: on_end,
        });
        let src = super::open(target, sinks)?;
        let live = Arc::new(Live::default());
        rt.spawn(run(rx, src, kind, epoch, quality, live.clone()));
        Ok(Share { tx, live, has_audio })
    }
    pub fn add(&self, p: PeerId, c: Connection, hevc: bool, floor: Arc<Floor>) {
        let _ = self.tx.send(Msg::Add(p, c, hevc, floor));
    }
    pub fn remove(&self, p: PeerId) {
        let _ = self.tx.send(Msg::Remove(p));
    }
    pub fn need_key(&self, p: PeerId) {
        let _ = self.tx.send(Msg::NeedKey(p));
    }
    pub fn slow(&self, p: PeerId) {
        let _ = self.tx.send(Msg::Slow(p));
    }
    pub fn quality(&self, q: Quality) {
        let _ = self.tx.send(Msg::Quality(q));
    }
}

async fn run(
    mut rx: mpsc::UnboundedReceiver<Msg>,
    mut src: Box<dyn Source>,
    kind: Kind,
    epoch: u32,
    mut quality: Quality,
    live: Arc<Live>,
) {
    let mut ws: HashMap<PeerId, Watcher> = HashMap::new();
    let mut seq = 0u32;
    let mut cur: Option<EncCfg> = None;
    let mut rung: Option<usize> = None;
    let mut last_key = Instant::now() - Duration::from_secs(9);
    let mut last_change = Instant::now() - Duration::from_secs(9);
    let mut key_wanted = false;
    let mut kbits = VecDeque::<(Instant, usize)>::new();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let can_hevc = super::can_encode_hevc();
    // Bilgisayar gücü yetmediği için çıkılamayan basamaklar
    let mut floor_rung = 0usize;
    let mut lag = 0f64;
    loop {
        let mut retune = false;
        tokio::select! {
            m = rx.recv() => match m {
                None => break,
                Some(Msg::Frame(e)) => {
                    let now = Instant::now();
                    lag += (super::now_us().saturating_sub(e.ts_us) as f64 / 1000.0 - lag) * 0.05;
                    // Ayar değişirken yolda kalan eski boyuttaki kareler de geçerli, gönder.
                    let head = VideoHead {
                        kind, epoch, seq, key: e.key, codec: e.codec,
                        w: e.w as u16, h: e.h as u16, ts_us: e.ts_us,
                    };
                    let hb = postcard::to_stdvec(&head).unwrap_or_default();
                    let mut hdr = vec![UNI_VIDEO, hb.len() as u8];
                    hdr.extend_from_slice(&hb);
                    let hdr = Bytes::from(hdr);
                    for w in ws.values_mut() {
                        let stuck = w.flight.lock().out.front()
                            .is_some_and(|x| now - x.1 > Duration::from_millis(900));
                        if stuck {
                            w.skipping = true;
                        }
                        if w.skipping && e.key && !stuck {
                            w.skipping = false;
                        }
                        if w.skipping {
                            key_wanted |= !stuck;
                            continue;
                        }
                        w.flight.lock().out.push_back((seq, now, e.data.len()));
                        let _ = w.tx.send((seq, hdr.clone(), e.data.clone()));
                    }
                    kbits.push_back((now, e.data.len()));
                    seq = seq.wrapping_add(1);
                }
                Some(Msg::Add(p, c, hevc, floor)) => {
                    ws.insert(p, Watcher::new(c, hevc, kind, floor));
                    key_wanted = true;
                    retune = true;
                }
                Some(Msg::Remove(p)) => {
                    ws.remove(&p);
                    retune = true;
                }
                Some(Msg::NeedKey(p)) => {
                    if let Some(w) = ws.get_mut(&p) {
                        w.skipping = true;
                        key_wanted = true;
                    }
                }
                Some(Msg::Slow(p)) => {
                    if ws.contains_key(&p) && last_change.elapsed() > Duration::from_secs(3) {
                        floor_rung = floor_rung.max(rung.unwrap_or(0) + 1).min(RUNGS.len() - 2);
                        retune = true;
                    }
                }
                Some(Msg::Quality(q)) => {
                    floor_rung = 0;
                    quality = q;
                    rung = None;
                    retune = true;
                }
            },
            _ = tick.tick() => {
                let now = Instant::now();
                while kbits.front().is_some_and(|x| now - x.0 > Duration::from_secs(1)) {
                    kbits.pop_front();
                }
                live.kbps.store((kbits.iter().map(|x| x.1).sum::<usize>() * 8 / 1000) as u32, Ordering::Relaxed);
                let max = cur.map_or(60e6, |c| max_bps(c.w, c.h, c.fps, c.codec) as f64 * 1.6);
                for w in ws.values_mut() {
                    let o = w.observe(now);
                    if log::log_enabled!(target: "abr", log::Level::Debug) {
                        let p = w.conn.paths();
                        if let Some(p) = p.iter().find(|p| p.is_selected()) {
                            let s = p.stats();
                            log::debug!(target: "abr", "hedef {:.1} ulaşan {:.1} gecikme {} rtt {} min {} kayıp {:.3} cwnd {}K tahmin {:.1} uçan {}",
                                w.rate.bps / 1e6, o.delivered_bps / 1e6, o.delay.as_millis(), o.rtt.as_millis(), w.rate.min_delay.as_millis(), o.loss,
                                s.cwnd / 1024, s.bandwidth_estimate.unwrap_or(0) as f64 / 1e6, w.flight.lock().out.len());
                        }
                    }
                    let bps = w.rate.update(now, &o, max.min(60e6));
                    w.floor.set(w.slot, bps as u64);
                }
                retune = !ws.is_empty();
                // Kodlayıcı kareyi 60 ms'den uzun tutuyorsa ekran kartı yetişemiyor demektir.
                if lag > 60.0 && last_change.elapsed() > Duration::from_secs(4) && let Some(r) = rung && r + 2 < RUNGS.len() {
                    log::warn!("kodlayıcı yetişemiyor ({lag:.0} ms), bir basamak aşağı");
                    floor_rung = r + 1;
                    lag = 0.0;
                }
            }
        }
        live.watchers.store(ws.len() as u32, Ordering::Relaxed);
        if retune {
            if ws.is_empty() {
                src.set_active(false);
                cur = None;
                continue;
            }
            let codec = if can_hevc && ws.values().all(|w| w.hevc) { Codec::Hevc } else { Codec::H264 };
            let bps = ws.values().map(|w| w.rate.bps).fold(f64::MAX, f64::min) as u32;
            let native = src.native();
            let cap = if kind == Kind::Camera { (quality.cap().0.min(1080), quality.cap().1) } else { quality.cap() };
            let now = Instant::now();
            let r = pick_rung(bps, cap, native, codec, rung).max(floor_rung);
            // Boyut değişimi göze batar; aşağı inmek için kısa, yukarı çıkmak için uzun bekle.
            let wait = match rung {
                Some(k) if r < k => Duration::from_secs(5),
                Some(k) if r > k => Duration::from_millis(1200),
                _ => Duration::ZERO,
            };
            let r = match rung {
                Some(k) if r != k && now - last_change < wait => k,
                _ => r,
            };
            let cfg = rung_cfg(r, bps, cap, native, codec);
            match cur {
                Some(c) if (c.w, c.h, c.fps, c.codec) == (cfg.w, cfg.h, cfg.fps, cfg.codec) => {
                    if (c.bps as f64 / cfg.bps as f64 - 1.0).abs() > 0.05 {
                        src.set_bitrate(cfg.bps);
                        cur = Some(cfg);
                    }
                }
                _ => {
                    log::info!("yayın {kind:?}: {}x{}@{} {:?} {} kbps", cfg.w, cfg.h, cfg.fps, cfg.codec, cfg.bps / 1000);
                    src.configure(&cfg);
                    if cur.is_none() {
                        src.set_active(true);
                    }
                    cur = Some(cfg);
                    rung = Some(r);
                    last_change = now;
                    live.w.store(cfg.w, Ordering::Relaxed);
                    live.h.store(cfg.h, Ordering::Relaxed);
                    live.fps.store(cfg.fps, Ordering::Relaxed);
                    live.hevc.store(codec == Codec::Hevc, Ordering::Relaxed);
                }
            }
        }
        if key_wanted && last_key.elapsed() > Duration::from_millis(400) {
            key_wanted = false;
            last_key = Instant::now();
            src.request_key();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const N4K: (u32, u32, u32) = (3840, 2160, 60);

    #[test]
    fn rungs_follow_bandwidth() {
        let cap = Quality::Auto.cap();
        let c = |bps, n| {
            let r = pick_rung(bps, cap, n, Codec::Hevc, None);
            let e = rung_cfg(r, bps, cap, n, Codec::Hevc);
            (e.w, e.h, e.fps)
        };
        assert_eq!(c(30_000_000, N4K), (3840, 2160, 60));
        assert_eq!(c(8_000_000, N4K), (2560, 1440, 60));
        assert_eq!(c(4_500_000, N4K), (1920, 1080, 60));
        assert_eq!(c(1_200_000, N4K), (1280, 720, 30));
        assert_eq!(c(300_000, N4K), (640, 360, 15));
        // 1440p ekran 4K'ya şişirilmez ama tam boyutunda gider.
        assert_eq!(c(30_000_000, (2560, 1440, 60)), (2560, 1440, 60));
        // MacBook ekranı
        assert_eq!(c(30_000_000, (3072, 1920, 60)), (3072, 1920, 60));
        // Kamera 30 fps
        assert_eq!(c(9_000_000, (1280, 720, 30)), (1280, 720, 30));
    }

    #[test]
    fn quality_cap_is_respected() {
        let r = pick_rung(50_000_000, Quality::Q1080.cap(), N4K, Codec::H264, None);
        let e = rung_cfg(r, 50_000_000, Quality::Q1080.cap(), N4K, Codec::H264);
        assert_eq!((e.w, e.h, e.fps), (1920, 1080, 60));
        assert!(e.bps <= max_bps(1920, 1080, 60, Codec::H264));
    }

    /// Kaba bir hat benzetimi: kapasiteyi aşan veri kuyrukta bekler.
    fn simulate(cap: impl Fn(f64) -> f64, secs: f64) -> Vec<(f64, f64, f64)> {
        let t0 = Instant::now();
        let mut r = Rate::new(8e6, t0);
        let rtt = 0.05;
        let mut q = 0.0f64;
        let mut out = vec![];
        let mut t = 0.0;
        while t < secs {
            let c = cap(t);
            q = (q + (r.bps - c) * 0.1).max(0.0);
            let delay = rtt + q / c;
            let o = Obs {
                delay: Duration::from_secs_f64(delay),
                rtt: Duration::from_secs_f64(rtt),
                delivered_bps: r.bps.min(c),
                loss: 0.0,
            };
            r.update(t0 + Duration::from_secs_f64(t), &o, 60e6);
            out.push((t, r.bps, delay));
            t += 0.1;
        }
        out
    }

    #[test]
    fn rate_climbs_and_backs_off() {
        let v = simulate(|_| 40e6, 40.0);
        let end = v.last().unwrap().1;
        assert!(end > 25e6, "40 Mbps hatta {:.1} Mbps'te kaldı", end / 1e6);
        // Hat 40'tan 6'ya düşüyor: birkaç saniyede inmeli, gecikme birikmemeli.
        let v = simulate(|t| if t < 30.0 { 40e6 } else { 6e6 }, 45.0);
        let late: Vec<_> = v.iter().filter(|x| x.0 > 36.0).collect();
        assert!(late.iter().all(|x| x.1 < 9e6), "geç indi");
        let bad = late.iter().filter(|x| x.2 > 0.5).count();
        assert!(bad < 5, "{bad} örnekte gecikme > 500 ms");
    }
}
