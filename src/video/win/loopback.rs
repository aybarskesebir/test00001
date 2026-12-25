//! Bilgisayarın sesi, Telsiz'in kendi çaldığı hariç (yoksa karşı kendini duyar).

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Result, anyhow};
use wasapi::{AudioClient, Direction, SampleType, StreamMode, WaveFormat};

use crate::video::Sinks;

pub struct Loopback(Arc<AtomicBool>);

impl Drop for Loopback {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Loopback {
    /// `only`: yalnız bu uygulamanın sesi (pencere paylaşımında)
    pub fn start(sinks: Arc<Sinks>, only: Option<u32>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        std::thread::spawn(move || {
            let r = match only {
                Some(p) => run(&s, &sinks, p, true),
                None => run(&s, &sinks, std::process::id(), false),
            };
            if let Err(e) = r {
                log::warn!("bilgisayar sesi alınamıyor (Windows 10 2004 ve üstü gerekir): {e:#}");
            }
        });
        Self(stop)
    }
}

fn run(stop: &AtomicBool, sinks: &Sinks, pid: u32, include: bool) -> Result<()> {
    let Some(f) = &sinks.audio else { return Ok(()) };
    let e = |x: wasapi::WasapiError| anyhow!("{x}");
    let _ = wasapi::initialize_mta();
    let fmt = WaveFormat::new(32, 32, &SampleType::Float, 48_000, 2, None);
    let mut c = AudioClient::new_application_loopback_client(pid, include).map_err(e)?;
    c.initialize_client(&fmt, Direction::Capture, StreamMode::PollingShared { autoconvert: true, buffer_duration_hns: 200_000 }, None)
        .map_err(e)?;
    let cap = c.get_audiocaptureclient().map_err(e)?;
    c.start_stream().map_err(e)?;
    let mut q: VecDeque<u8> = VecDeque::new();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(5));
        while cap.get_next_packet_size().map_err(e)?.unwrap_or(0) > 0 {
            cap.read_from_device_to_deque(&mut q).map_err(e)?;
        }
        let n = q.len() / 8 * 8;
        if n > 0 {
            let b: Vec<u8> = q.drain(..n).collect();
            let v: Vec<f32> = b.chunks_exact(4).map(|x| f32::from_le_bytes([x[0], x[1], x[2], x[3]])).collect();
            f(&v);
        }
    }
    let _ = c.stop_stream();
    Ok(())
}
