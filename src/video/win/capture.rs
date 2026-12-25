//! Windows Graphics Capture.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use windows_capture::{
    capture::{CaptureControl, Context as Cx, GraphicsCaptureApiHandler},
    frame::Frame,
    graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl},
    monitor::Monitor,
    settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, MinimumUpdateIntervalSettings,
        SecondaryWindowSettings, Settings,
    },
    window::Window,
};

use super::{
    convert::{self, GpuScaler},
    loopback::Loopback,
    mf::Encoder,
};
use crate::video::{EncCfg, Sinks, Source, Target, TargetInfo, now_us};

pub fn list_screens() -> Result<Vec<TargetInfo>> {
    let mut out = vec![];
    let ms = Monitor::enumerate().map_err(|e| anyhow!("ekran listesi alınamadı: {e}"))?;
    let many = ms.len() > 1;
    for (i, m) in ms.iter().enumerate() {
        out.push(TargetInfo {
            target: Target::Display(i as u32 + 1),
            title: if many { format!("Ekran {}", i + 1) } else { "Tüm ekran".into() },
            detail: format!("{} × {}", m.width().unwrap_or(0), m.height().unwrap_or(0)),
        });
    }
    let me = std::process::id();
    for w in Window::enumerate().unwrap_or_default() {
        let title = w.title().unwrap_or_default();
        let (ww, wh) = (w.width().unwrap_or(0), w.height().unwrap_or(0));
        if title.is_empty() || ww < 120 || wh < 90 || w.process_id().is_ok_and(|p| p == me) {
            continue;
        }
        let app = w.process_name().unwrap_or_default();
        out.push(TargetInfo {
            target: Target::Window(w.as_raw_hwnd() as usize as u32),
            title,
            detail: app.trim_end_matches(".exe").into(),
        });
    }
    Ok(out)
}

struct Flags {
    enc: Arc<Encoder>,
    sinks: Arc<Sinks>,
    stop: Arc<AtomicBool>,
}

struct Grab {
    f: Flags,
    gpu: Option<GpuScaler>,
    no_gpu: bool,
    last: u64,
}

impl GraphicsCaptureApiHandler for Grab {
    type Flags = Flags;
    type Error = anyhow::Error;

    fn new(cx: Cx<Flags>) -> Result<Self> {
        Ok(Self { f: cx.flags, gpu: None, no_gpu: false, last: 0 })
    }

    fn on_frame_arrived(&mut self, fr: &mut Frame, ctl: InternalCaptureControl) -> Result<()> {
        if self.f.stop.load(Ordering::Relaxed) {
            ctl.stop();
            return Ok(());
        }
        let Some(cfg) = self.f.enc.wanted() else { return Ok(()) };
        let now = now_us();
        if (now - self.last) * (cfg.fps as u64) < 700_000 {
            return Ok(());
        }
        self.last = now;
        let src = (fr.width(), fr.height());
        let dst = (cfg.w, cfg.h);
        if !self.no_gpu {
            if self.gpu.as_ref().is_none_or(|g| g.src != src || g.dst != dst) {
                self.gpu = GpuScaler::new(fr.device(), fr.device_context(), src, dst)
                    .map_err(|e| {
                        log::warn!("ekran kartında dönüştürme yok, işlemci kullanılacak: {e:#}");
                        self.no_gpu = true;
                    })
                    .ok();
            }
            if let Some(g) = &self.gpu {
                match g.run(fr.as_raw_texture()) {
                    Ok(b) => {
                        self.f.enc.push(b);
                        return Ok(());
                    }
                    Err(e) => {
                        log::warn!("dönüştürme: {e:#}");
                        self.no_gpu = true;
                        self.gpu = None;
                    }
                }
            }
        }
        let mut b = fr.buffer().map_err(|e| anyhow!("{e}"))?;
        let st = b.row_pitch() as usize;
        self.f.enc.push(convert::cpu(b.as_raw_buffer(), st, src, dst));
        Ok(())
    }

    fn on_closed(&mut self) -> Result<()> {
        if !self.f.stop.load(Ordering::Relaxed) {
            (self.f.sinks.ended)("Paylaştığın pencere kapandı".into());
        }
        Ok(())
    }
}

/// Tüm ekran paylaşılırken kendi penceremiz yayında görünmesin (iç içe ayna).
fn hide_self(on: bool) {
    use windows::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE},
    };
    let me = std::process::id();
    for w in Window::enumerate().unwrap_or_default() {
        if w.process_id().is_ok_and(|p| p == me) {
            // Windows 10 2004'ten eskisinde desteklenmez; o zaman ayna kalır.
            let _ = unsafe { SetWindowDisplayAffinity(HWND(w.as_raw_hwnd()), if on { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE }) };
        }
    }
}

pub struct ScreenSource {
    enc: Arc<Encoder>,
    native: (u32, u32, u32),
    stop: Arc<AtomicBool>,
    ctl: Option<CaptureControl<Grab, anyhow::Error>>,
    _snd: Option<Loopback>,
    hidden: bool,
}

impl ScreenSource {
    pub fn open(t: &Target, sinks: Arc<Sinks>) -> Result<Self> {
        if !GraphicsCaptureApi::is_supported().unwrap_or(false) {
            bail!("Ekran paylaşımı için Windows 10 (1903) ya da üstü gerekiyor");
        }
        let enc = Arc::new(Encoder::new(sinks.clone()));
        let stop = Arc::new(AtomicBool::new(false));
        let fl = Flags { enc: enc.clone(), sinks: sinks.clone(), stop: stop.clone() };
        // Sarı çerçeveyi ancak destekleyen sürümlerde kapatabiliriz.
        let border = if GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false) {
            DrawBorderSettings::WithoutBorder
        } else {
            DrawBorderSettings::Default
        };
        let iv = if GraphicsCaptureApi::is_minimum_update_interval_supported().unwrap_or(false) {
            MinimumUpdateIntervalSettings::Custom(Duration::from_millis(8))
        } else {
            MinimumUpdateIntervalSettings::Default
        };
        macro_rules! go {
            ($item:expr) => {
                Grab::start_free_threaded(Settings::new(
                    $item,
                    CursorCaptureSettings::Default,
                    border,
                    SecondaryWindowSettings::Default,
                    iv,
                    DirtyRegionSettings::Default,
                    ColorFormat::Bgra8,
                    fl,
                ))
                .map_err(|e| anyhow!("Ekran paylaşılamadı: {e}"))?
            };
        }
        let mut pid = None;
        let (ctl, native) = match t {
            Target::Display(i) => {
                let m = Monitor::from_index(*i as usize).ok().context("O ekran artık bağlı değil")?;
                let n = (m.width().unwrap_or(1920), m.height().unwrap_or(1080), m.refresh_rate().unwrap_or(60));
                (go!(m), n)
            }
            Target::Window(h) => {
                let w = Window::from_raw_hwnd(*h as usize as *mut std::ffi::c_void);
                if !w.is_valid() {
                    bail!("O pencere kapanmış");
                }
                pid = w.process_id().ok();
                let n = (w.width().unwrap_or(1280).max(2) as u32, w.height().unwrap_or(720).max(2) as u32, 60);
                (go!(w), n)
            }
            _ => bail!("geçersiz kaynak"),
        };
        let snd = sinks.audio.is_some().then(|| Loopback::start(sinks, pid));
        let hidden = matches!(t, Target::Display(_));
        if hidden {
            hide_self(true);
        }
        Ok(Self { enc, native, stop, ctl: Some(ctl), _snd: snd, hidden })
    }
}

impl Source for ScreenSource {
    fn native(&self) -> (u32, u32, u32) {
        self.native
    }
    fn configure(&mut self, c: &EncCfg) {
        self.enc.configure(c);
    }
    fn set_bitrate(&mut self, bps: u32) {
        self.enc.set_bitrate(bps);
    }
    fn set_active(&mut self, on: bool) {
        self.enc.set_active(on);
    }
    fn request_key(&self) {
        self.enc.request_key();
    }
}

impl Drop for ScreenSource {
    fn drop(&mut self) {
        if self.hidden {
            hide_self(false);
        }
        self.stop.store(true, Ordering::Relaxed);
        if let Some(c) = self.ctl.take() {
            std::thread::spawn(move || {
                let _ = c.stop();
            });
        }
    }
}
