//! Tıkanıklık denetimi: BBR'nin üstüne ince bir katman.
//!
//! Görüntünün hızını zaten karelerin varış gecikmesine bakarak biz ayarlıyoruz
//! (`video::sender`). BBR ise "az gönderiyor, demek hat dar" sanıp penceresini
//! küçültüyor, bu da kareleri geciktirip bizi daha da kıstırıyordu. Burada
//! BBR'ye bir taban veriyoruz: yayının o anki hedef hızından aza inemez.
//! Yayın yokken (dosya, yazışma) taban sıfır, karar tamamen BBR'nin.

use std::{
    any::Any,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use noq_proto::{
    RttEstimator,
    congestion::{Bbr3Config, Controller, ControllerFactory, ControllerMetrics},
};

/// Bir bağlantıdaki yayınların toplam hedefi, bit/sn. [ekran, kamera]
#[derive(Default, Debug)]
pub struct Floor([AtomicU64; 2]);

impl Floor {
    pub fn set(&self, i: usize, bps: u64) {
        self.0[i].store(bps, Ordering::Relaxed);
    }
    fn bytes_per_sec(&self) -> u64 {
        self.0.iter().map(|x| x.load(Ordering::Relaxed)).sum::<u64>() / 8
    }
}

pub struct Factory(pub Arc<Floor>);

impl ControllerFactory for Factory {
    fn build(self: Arc<Self>, now: Instant, mtu: u16) -> Box<dyn Controller> {
        Box::new(Media {
            inner: Arc::new(Bbr3Config::default()).build(now, mtu),
            floor: self.0.clone(),
            rtt: Duration::from_millis(100),
        })
    }
}

#[derive(Debug)]
struct Media {
    inner: Box<dyn Controller>,
    floor: Arc<Floor>,
    rtt: Duration,
}

impl Controller for Media {
    fn on_sent(&mut self, now: Instant, bytes: u64, pn: u64) {
        self.inner.on_sent(now, bytes, pn)
    }
    fn on_packet_sent(&mut self, now: Instant, bytes: u16, pn: u64) {
        self.inner.on_packet_sent(now, bytes, pn)
    }
    fn on_cwnd_limited(&mut self) {
        self.inner.on_cwnd_limited()
    }
    fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, pn: u64, app: bool, rtt: &RttEstimator) {
        self.rtt = rtt.min().max(Duration::from_millis(5));
        self.inner.on_ack(now, sent, bytes, pn, app, rtt)
    }
    fn on_end_acks(&mut self, now: Instant, fl: u64, app: bool, pn: Option<u64>) {
        self.inner.on_end_acks(now, fl, app, pn)
    }
    fn on_congestion_event(&mut self, now: Instant, sent: Instant, p: bool, ecn: bool, lost: u64, pn: u64) {
        self.inner.on_congestion_event(now, sent, p, ecn, lost, pn)
    }
    fn on_packet_lost(&mut self, lost: u16, pn: u64, now: Instant) {
        self.inner.on_packet_lost(lost, pn, now)
    }
    fn on_spurious_congestion_event(&mut self) {
        self.inner.on_spurious_congestion_event()
    }
    fn on_mtu_update(&mut self, m: u16) {
        self.inner.on_mtu_update(m)
    }
    fn on_ack_frequency_update(&mut self, t: u64, d: Duration) {
        self.inner.on_ack_frequency_update(t, d)
    }
    fn window(&self) -> u64 {
        let f = self.floor.bytes_per_sec();
        if f == 0 {
            return self.inner.window();
        }
        // Bir buçuk gidiş dönüşlük veri + bir iki kare payı
        let w = f as f64 * (self.rtt.as_secs_f64() * 1.5 + 0.05);
        self.inner.window().max(w as u64 + 32 * 1024)
    }
    fn metrics(&self) -> ControllerMetrics {
        let mut m = self.inner.metrics();
        m.congestion_window = self.window();
        let f = self.floor.bytes_per_sec();
        if f > 0 {
            // Kare tek seferde değil ama kare süresinin yarısında çıksın.
            m.pacing_rate = m.pacing_rate.map(|p| p.max(f * 7 / 4));
        }
        m
    }
    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Media { inner: self.inner.clone_box(), floor: self.floor.clone(), rtt: self.rtt })
    }
    fn initial_window(&self) -> u64 {
        self.inner.initial_window()
    }
    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}
