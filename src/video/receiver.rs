//! Karşıdan gelen yayın: kareleri sıraya sok, ayrı iş parçacığında çöz.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use crossbeam_channel::{RecvTimeoutError, Sender, unbounded};

use super::FrameSlot;
use crate::proto::VideoHead;

pub struct Receiver {
    tx: Sender<(VideoHead, Bytes)>,
    pub slot: Arc<FrameSlot>,
    pub epoch: u32,
    bytes: Arc<AtomicU64>,
    pub kbps: Arc<AtomicU32>,
    /// Çözücü açılamadıysa arayüz bunu söyler.
    pub failed: Arc<AtomicBool>,
}

impl Receiver {
    pub fn start(
        epoch: u32,
        need_key: impl Fn() + Send + 'static,
        slow: impl Fn() + Send + 'static,
        repaint: impl Fn() + Send + 'static,
    ) -> Self {
        let (tx, rx) = unbounded::<(VideoHead, Bytes)>();
        let slot = Arc::new(FrameSlot::default());
        let bytes = Arc::new(AtomicU64::new(0));
        let kbps = Arc::new(AtomicU32::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let (s, b, k, fl) = (slot.clone(), bytes.clone(), kbps.clone(), failed.clone());
        let _ = std::thread::Builder::new().name("telsiz-cozucu".into()).spawn(move || {
            let mut dec = match super::new_decoder() {
                Ok(d) => d,
                Err(e) => {
                    log::error!("çözücü açılamadı: {e:#}");
                    fl.store(true, Ordering::Relaxed);
                    return;
                }
            };
            let mut order = Order::default();
            let mut asked = Instant::now() - Duration::from_secs(5);
            let mut meter = Instant::now();
            let mut errors = 0;
            loop {
                match rx.recv_timeout(Duration::from_millis(250)) {
                    Ok((h, d)) => order.push(h, d),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                while let Ok((h, d)) = rx.try_recv() {
                    order.push(h, d);
                }
                // Çözmeye yetişemiyorsak birikeni oynatmak yerine şimdiye atla.
                if order.ready() > 40 {
                    log::warn!("çözücü geride kaldı, daha küçük görüntü isteniyor");
                    order.reset();
                    slow();
                }
                while let Some((h, d)) = order.pop() {
                    let r = dec.decode(h.codec, &d, h.key, h.ts_us, &mut |f, ts| {
                        s.push(f, ts);
                        repaint();
                    });
                    // Uzun bir kuyruğu eritirken yeni gelenleri de sayabilelim.
                    while let Ok((h, d)) = rx.try_recv() {
                        order.push(h, d);
                    }
                    if order.ready() > 40 {
                        break;
                    }
                    if let Err(e) = r {
                        errors += 1;
                        log::warn!("kare çözülemedi ({errors}): {e:#}");
                        order.reset();
                        if errors % 5 == 0
                            && let Ok(d) = super::new_decoder()
                        {
                            dec = d;
                        }
                    }
                }
                if order.stuck() && asked.elapsed() > Duration::from_millis(700) {
                    asked = Instant::now();
                    need_key();
                }
                let el = meter.elapsed();
                if el > Duration::from_secs(1) {
                    let n = b.swap(0, Ordering::Relaxed);
                    k.store((n as f64 * 8.0 / 1000.0 / el.as_secs_f64()) as u32, Ordering::Relaxed);
                    meter = Instant::now();
                }
            }
        });
        Self { tx, slot, epoch, bytes, kbps, failed }
    }

    pub fn push(&self, h: VideoHead, d: Bytes) {
        self.bytes.fetch_add(d.len() as u64, Ordering::Relaxed);
        let _ = self.tx.send((h, d));
    }
}

/// Kareler ayrı akışlardan sırasız gelebilir. Beklenen sıradaki kare ya da bir
/// anahtar kare gelince ilerler; arada kaybolanı beklemek yerine atlar.
#[derive(Default)]
struct Order {
    wait: BTreeMap<u32, (VideoHead, Bytes)>,
    next: Option<u32>,
    since: Option<Instant>,
}

impl Order {
    fn push(&mut self, h: VideoHead, d: Bytes) {
        if self.next.is_some_and(|n| h.seq < n) {
            return;
        }
        if self.wait.is_empty() {
            self.since = Some(Instant::now());
        }
        self.wait.insert(h.seq, (h, d));
    }

    fn pop(&mut self) -> Option<(VideoHead, Bytes)> {
        let key = self.wait.iter().rev().find(|x| x.1.0.key).map(|x| *x.0);
        if let Some(k) = key
            && self.next.is_none_or(|n| k > n && !self.wait.contains_key(&n))
        {
            self.wait = self.wait.split_off(&k);
            self.next = Some(k);
        }
        let n = self.next?;
        let r = self.wait.remove(&n)?;
        self.next = Some(n + 1);
        self.since = (!self.wait.is_empty()).then(Instant::now);
        Some(r)
    }

    /// Sırası gelmiş, çözülmeyi bekleyen kare sayısı
    fn ready(&self) -> usize {
        let Some(mut n) = self.next else { return 0 };
        self.wait
            .keys()
            .take_while(|k| {
                let ok = **k == n;
                n += 1;
                ok
            })
            .count()
    }

    fn stuck(&self) -> bool {
        self.since.is_some_and(|t| t.elapsed() > Duration::from_millis(600))
    }

    fn reset(&mut self) {
        self.wait.clear();
        self.next = None;
        // Hemen anahtar kare istensin.
        self.since = Some(Instant::now() - Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Codec, Kind};

    fn h(seq: u32, key: bool) -> VideoHead {
        VideoHead { kind: Kind::Screen, epoch: 1, seq, key, codec: Codec::H264, w: 2, h: 2, ts_us: 0 }
    }
    fn drain(o: &mut Order) -> Vec<u32> {
        std::iter::from_fn(|| o.pop()).map(|x| x.0.seq).collect()
    }

    #[test]
    fn reorders_and_jumps_to_key() {
        let mut o = Order::default();
        let p = |o: &mut Order, s, k| o.push(h(s, k), Bytes::new());
        p(&mut o, 4, false);
        assert!(drain(&mut o).is_empty(), "anahtar kare olmadan başlamamalı");
        p(&mut o, 3, true);
        assert_eq!(drain(&mut o), [3, 4]);
        p(&mut o, 6, false);
        assert!(drain(&mut o).is_empty());
        p(&mut o, 5, false);
        assert_eq!(drain(&mut o), [5, 6]);
        // 7 ve 8 hiç gelmedi, 9 anahtar
        p(&mut o, 10, false);
        p(&mut o, 9, true);
        assert_eq!(drain(&mut o), [9, 10]);
        p(&mut o, 2, true);
        assert!(drain(&mut o).is_empty(), "geçmiş kare geri sarmamalı");
    }
}
