//! Mikrofon ve hoparlör.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use cpal::{
    BufferSize, Device, ErrorKind, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig, SupportedBufferSize,
    SupportedStreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use rtrb::{Consumer, Producer, RingBuffer};

use super::{RATE, STEP, Settings, resample::Resampler};

fn name(d: &Device) -> String {
    d.description().map(|x| x.name().to_string()).unwrap_or_default()
}

pub fn list_inputs() -> Vec<String> {
    let mut v: Vec<String> =
        cpal::default_host().input_devices().map(|d| d.map(|d| name(&d)).collect()).unwrap_or_default();
    v.retain(|n| !n.is_empty());
    v.dedup();
    v
}

pub fn list_outputs() -> Vec<String> {
    let mut v: Vec<String> =
        cpal::default_host().output_devices().map(|d| d.map(|d| name(&d)).collect()).unwrap_or_default();
    v.retain(|n| !n.is_empty());
    v.dedup();
    v
}

/// Otomatik modda hangi mikrofon?
///
/// AirPods gibi Bluetooth kulaklığın mikrofonu açılınca kulaklık telefon
/// kalitesine düşer: hem sen boğuk çıkarsın hem karşıyı boğuk duyarsın.
/// O yüzden Bluetooth varsayılansa bilgisayarın kendi mikrofonunu kullanırız.
fn auto_input() -> Option<Device> {
    let host = cpal::default_host();
    #[cfg(target_os = "macos")]
    if let Some(n) = mac::builtin_mic_if_bluetooth_default()
        && let Some(d) = host.input_devices().ok()?.find(|d| name(d) == n)
    {
        log::info!("Bluetooth mikrofon yerine '{n}' kullanılıyor");
        return Some(d);
    }
    host.default_input_device()
}

fn pick_input(want: &Option<String>) -> Option<Device> {
    if let Some(n) = want
        && let Some(d) = cpal::default_host().input_devices().ok()?.find(|d| name(d) == *n)
    {
        return Some(d);
    }
    auto_input()
}

fn pick_output(want: &Option<String>) -> Option<Device> {
    let host = cpal::default_host();
    if let Some(n) = want
        && let Some(d) = host.output_devices().ok()?.find(|d| name(d) == *n)
    {
        return Some(d);
    }
    host.default_output_device()
}

#[derive(Clone, Copy, PartialEq)]
enum Perm {
    Ok,
    #[allow(dead_code)]
    Asking,
    #[allow(dead_code)]
    Denied,
}

const DENIED: &str = "Mikrofon izni kapalı. Sistem Ayarları > Gizlilik ve Güvenlik > Mikrofon'dan Telsiz'i aç.";

fn mic_permission() -> Perm {
    #[cfg(target_os = "macos")]
    return mac::mic_permission();
    #[cfg(not(target_os = "macos"))]
    Perm::Ok
}

struct Input {
    _stream: Stream,
    rx: Consumer<f32>,
    rs: Resampler,
    acc: Vec<f32>,
    name: String,
}

struct Output {
    _stream: Stream,
    tx: Producer<f32>,
    rs: Resampler,
    tmp: Vec<f32>,
    /// Aygıtın bir seferde istediği örnek (kanal başına)
    period: Arc<AtomicUsize>,
    starved: Arc<AtomicUsize>,
    seen_starved: usize,
    margin: usize,
    rate: usize,
    cap: usize,
    name: String,
}

pub struct Io {
    input: Option<Input>,
    output: Option<Output>,
    dead: Arc<AtomicBool>,
    mic_tried: bool,
    /// İzin penceresi ekranda, cevap bekleniyor
    waiting: bool,
    err: Option<String>,
}

fn small_buffer(c: &SupportedStreamConfig) -> BufferSize {
    if !cfg!(target_os = "macos") {
        return BufferSize::Default;
    }
    // ~10 ms
    let want = if c.sample_rate() > 50_000 { 1024 } else { 512 };
    match c.buffer_size() {
        SupportedBufferSize::Range { min, max } if (*min..=*max).contains(&want) => BufferSize::Fixed(want),
        _ => BufferSize::Default,
    }
}

fn on_error(dead: Arc<AtomicBool>, what: &'static str) -> impl FnMut(cpal::Error) + Send + 'static {
    move |e| match e.kind() {
        // Zararsız: tek seferlik takılma ya da gerçek zamanlı öncelik verilmemesi
        ErrorKind::Xrun | ErrorKind::RealtimeDenied => log::debug!("{what}: {e}"),
        _ => {
            log::warn!("{what}: {e}");
            dead.store(true, Ordering::Relaxed);
        }
    }
}

macro_rules! by_format {
    ($fmt:expr, $f:ident, $($a:expr),*) => {
        match $fmt {
            SampleFormat::F32 => $f::<f32>($($a),*),
            SampleFormat::I16 => $f::<i16>($($a),*),
            SampleFormat::I32 => $f::<i32>($($a),*),
            SampleFormat::U16 => $f::<u16>($($a),*),
            SampleFormat::I8 => $f::<i8>($($a),*),
            SampleFormat::U8 => $f::<u8>($($a),*),
            SampleFormat::F64 => $f::<f64>($($a),*),
            f => Err(anyhow!("desteklenmeyen örnek biçimi {f}")),
        }
    };
}

fn build_in<T>(d: &Device, c: StreamConfig, mut tx: Producer<f32>, dead: Arc<AtomicBool>) -> Result<Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let ch = c.channels as usize;
    let s = d.build_input_stream(
        c,
        move |b: &[T], _: &_| {
            for f in b.chunks_exact(ch) {
                let f: [f32; 2] = [f32::from_sample(f[0]), f32::from_sample(f[ch.min(2) - 1])];
                // İki kanallı mikrofonda ortalama; tek tarafı boş ses kartlarında
                // ses yarıya düşmesin diye en fazla ilk iki kanal ve dolu olanlar.
                let v = match f {
                    [a, b] if ch == 2 && a != 0.0 && b != 0.0 => (a + b) * 0.5,
                    [a, b] if ch == 2 && a == 0.0 => b,
                    [a, _] => a,
                };
                let _ = tx.push(v);
            }
        },
        on_error(dead, "mikrofon"),
        Some(Duration::from_secs(3)),
    )?;
    s.play()?;
    Ok(s)
}

fn build_out<T>(
    d: &Device,
    c: StreamConfig,
    mut rx: Consumer<f32>,
    dead: Arc<AtomicBool>,
    period: Arc<AtomicUsize>,
    starved: Arc<AtomicUsize>,
) -> Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let ch = c.channels as usize;
    let mut started = false;
    let s = d.build_output_stream(
        c,
        move |b: &mut [T], _: &_| {
            period.store(b.len() / ch, Ordering::Relaxed);
            for f in b.chunks_exact_mut(ch) {
                let (l, r) = if rx.slots() >= 2 {
                    started = true;
                    (rx.pop().unwrap_or(0.0), rx.pop().unwrap_or(0.0))
                } else {
                    if started {
                        started = false;
                        starved.fetch_add(1, Ordering::Relaxed);
                    }
                    (0.0, 0.0)
                };
                match f {
                    [m] => *m = T::from_sample((l + r) * 0.5),
                    [a, b, rest @ ..] => {
                        *a = T::from_sample(l);
                        *b = T::from_sample(r);
                        rest.fill(T::from_sample(0.0f32));
                    }
                    [] => {}
                }
            }
        },
        on_error(dead, "hoparlör"),
        Some(Duration::from_secs(3)),
    )?;
    s.play()?;
    Ok(s)
}

impl Io {
    pub fn open(s: &Settings, need_mic: bool) -> Self {
        let dead = Arc::new(AtomicBool::new(false));
        let mut err = None;
        let output = Self::open_out(s, dead.clone())
            .map_err(|e| {
                log::error!("hoparlör açılamadı: {e:#}");
                err = Some("Hoparlör açılamadı. Ayarlar > Ses'ten başka bir aygıt seç.".to_string());
            })
            .ok();
        let perm = if need_mic { mic_permission() } else { Perm::Ok };
        let input = if perm == Perm::Denied {
            err = Some(DENIED.into());
            None
        } else if need_mic && perm == Perm::Ok {
            Self::open_in(s, dead.clone())
                .map_err(|e| {
                    log::error!("mikrofon açılamadı: {e:#}");
                    let denied = e.downcast_ref::<cpal::Error>().is_some_and(|e| e.kind() == ErrorKind::PermissionDenied);
                    err = Some(if denied {
                        DENIED.to_string()
                    } else {
                        "Mikrofon açılamadı. Ayarlar > Ses'ten başka bir aygıt seç.".to_string()
                    });
                })
                .ok()
        } else {
            None
        };
        Self { input, output, dead, mic_tried: need_mic, waiting: perm == Perm::Asking, err }
    }

    fn open_in(s: &Settings, dead: Arc<AtomicBool>) -> Result<Input> {
        let d = pick_input(&s.input).context("mikrofon yok")?;
        let sc = d.default_input_config()?;
        let rate = sc.sample_rate() as usize;
        let (tx, rx) = RingBuffer::new(rate);
        let mut c = sc.config();
        c.buffer_size = small_buffer(&sc);
        let st = by_format!(sc.sample_format(), build_in, &d, c, tx, dead)?;
        log::info!("mikrofon: {} {} Hz {} kanal", name(&d), rate, sc.channels());
        Ok(Input { _stream: st, rx, rs: Resampler::new(rate, RATE, 1), acc: vec![], name: name(&d) })
    }

    fn open_out(s: &Settings, dead: Arc<AtomicBool>) -> Result<Output> {
        let d = pick_output(&s.output).context("hoparlör yok")?;
        let sc = d.default_output_config()?;
        let rate = sc.sample_rate() as usize;
        let cap = rate;
        let (tx, rx) = RingBuffer::new(cap * 2);
        let period = Arc::new(AtomicUsize::new(rate / 100));
        let starved = Arc::new(AtomicUsize::new(0));
        let mut c = sc.config();
        c.buffer_size = small_buffer(&sc);
        let st = by_format!(sc.sample_format(), build_out, &d, c, rx, dead, period.clone(), starved.clone())?;
        log::info!("hoparlör: {} {} Hz {} kanal", name(&d), rate, sc.channels());
        Ok(Output {
            _stream: st,
            tx,
            rs: Resampler::new(RATE, rate, 2),
            tmp: vec![],
            period,
            starved,
            seen_starved: 0,
            margin: rate / 100,
            rate,
            cap,
            name: name(&d),
        })
    }

    pub fn mic_ok(&self) -> bool {
        self.input.is_some()
    }
    pub fn out_ok(&self) -> bool {
        self.output.is_some()
    }
    pub fn has_mic_tried(&self) -> bool {
        self.mic_tried
    }
    pub fn waiting(&self) -> bool {
        self.waiting
    }
    pub fn error(&self) -> Option<String> {
        self.err.clone()
    }
    pub fn broken(&self) -> bool {
        self.dead.load(Ordering::Relaxed)
    }

    pub fn default_changed(&self, s: &Settings) -> bool {
        let out = self.output.as_ref().is_some_and(|o| pick_output(&s.output).is_some_and(|d| name(&d) != o.name));
        let inp = self.input.as_ref().is_some_and(|i| pick_input(&s.input).is_some_and(|d| name(&d) != i.name));
        out || inp
    }

    pub fn needs_output(&mut self) -> bool {
        let Some(o) = &mut self.output else { return false };
        // Hoparlör aç kaldıysa payı biraz büyüt; bir daha çıtlamasın.
        let st = o.starved.load(Ordering::Relaxed);
        if st != o.seen_starved {
            o.seen_starved = st;
            o.margin = (o.margin + o.rate / 200).min(o.rate / 20);
        }
        let queued = (o.cap * 2 - o.tx.slots()) / 2;
        queued < o.period.load(Ordering::Relaxed) + o.margin
    }

    pub fn push_output(&mut self, pcm: &[f32; STEP * 2]) {
        let Some(o) = &mut self.output else { return };
        o.tmp.clear();
        o.rs.process(pcm, &mut o.tmp);
        for v in &o.tmp {
            let _ = o.tx.push(*v);
        }
    }

    pub fn pop_mic(&mut self, out: &mut [f32; STEP]) -> bool {
        let Some(i) = &mut self.input else { return false };
        let n = i.rx.slots();
        if n > 0
            && let Ok(c) = i.rx.read_chunk(n)
        {
            let (a, b) = c.as_slices();
            i.rs.process(a, &mut i.acc);
            i.rs.process(b, &mut i.acc);
            c.commit_all();
        }
        // Motor bir an donduysa biriken eski sesi at, gecikme kalıcı olmasın.
        if i.acc.len() > STEP * 15 {
            let cut = i.acc.len() - STEP * 3;
            i.acc.drain(..cut);
        }
        if i.acc.len() < STEP {
            return false;
        }
        out.copy_from_slice(&i.acc[..STEP]);
        i.acc.drain(..STEP);
        true
    }
}

pub fn raise_priority() {
    #[cfg(target_os = "macos")]
    mac::raise_priority();
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::*;
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::{ffi::c_void, ptr::NonNull};

    use objc2_core_audio::{
        AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectID, AudioObjectPropertyAddress,
        kAudioDevicePropertyStreams, kAudioDevicePropertyTransportType, kAudioDeviceTransportTypeBluetooth,
        kAudioDeviceTransportTypeBluetoothLE, kAudioDeviceTransportTypeBuiltIn, kAudioHardwarePropertyDefaultInputDevice,
        kAudioHardwarePropertyDevices, kAudioObjectPropertyElementMain, kAudioObjectPropertyName,
        kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeInput, kAudioObjectSystemObject,
    };
    use objc2_core_foundation::{CFRetained, CFString};

    /// İlk seferde sistemin izin penceresini açar, beklemez.
    pub fn mic_permission() -> super::Perm {
        use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};
        let Some(t) = (unsafe { AVMediaTypeAudio }) else { return super::Perm::Ok };
        match unsafe { AVCaptureDevice::authorizationStatusForMediaType(t) } {
            AVAuthorizationStatus::Authorized => super::Perm::Ok,
            AVAuthorizationStatus::NotDetermined => {
                static ASKED: std::sync::Once = std::sync::Once::new();
                ASKED.call_once(|| {
                    let b = block2::RcBlock::new(|_: objc2::runtime::Bool| {});
                    unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(t, &b) };
                });
                super::Perm::Asking
            }
            _ => super::Perm::Denied,
        }
    }

    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(class: u32, rel: i32) -> i32;
    }

    pub fn raise_priority() {
        // QOS_CLASS_USER_INTERACTIVE
        unsafe { pthread_set_qos_class_self_np(0x21, 0) };
    }

    fn addr(sel: u32, scope: u32) -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress { mSelector: sel, mScope: scope, mElement: kAudioObjectPropertyElementMain }
    }

    fn get<T: Copy + Default>(id: AudioObjectID, sel: u32) -> Option<T> {
        let a = addr(sel, kAudioObjectPropertyScopeGlobal);
        let mut v = T::default();
        let mut n = size_of::<T>() as u32;
        let r = unsafe {
            AudioObjectGetPropertyData(id, NonNull::from(&a), 0, std::ptr::null(), NonNull::from(&mut n), NonNull::from(&mut v).cast::<c_void>())
        };
        (r == 0).then_some(v)
    }

    fn size(id: AudioObjectID, sel: u32, scope: u32) -> u32 {
        let a = addr(sel, scope);
        let mut n = 0u32;
        let r = unsafe { AudioObjectGetPropertyDataSize(id, NonNull::from(&a), 0, std::ptr::null(), NonNull::from(&mut n)) };
        if r == 0 { n } else { 0 }
    }

    fn name(id: AudioObjectID) -> Option<String> {
        let a = addr(kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal);
        let mut p: *mut CFString = std::ptr::null_mut();
        let mut n = size_of::<*mut CFString>() as u32;
        let r = unsafe {
            AudioObjectGetPropertyData(id, NonNull::from(&a), 0, std::ptr::null(), NonNull::from(&mut n), NonNull::from(&mut p).cast::<c_void>())
        };
        if r != 0 {
            return None;
        }
        let s = unsafe { CFRetained::from_raw(NonNull::new(p)?) };
        Some(s.to_string())
    }

    pub fn builtin_mic_if_bluetooth_default() -> Option<String> {
        let sys = kAudioObjectSystemObject as AudioObjectID;
        let def: u32 = get(sys, kAudioHardwarePropertyDefaultInputDevice)?;
        let t: u32 = get(def, kAudioDevicePropertyTransportType)?;
        if t != kAudioDeviceTransportTypeBluetooth && t != kAudioDeviceTransportTypeBluetoothLE {
            return None;
        }
        let bytes = size(sys, kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal);
        let mut ids = vec![0u32; bytes as usize / 4];
        let a = addr(kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal);
        let mut n = bytes;
        let r = unsafe {
            AudioObjectGetPropertyData(
                sys,
                NonNull::from(&a),
                0,
                std::ptr::null(),
                NonNull::from(&mut n),
                NonNull::new(ids.as_mut_ptr())?.cast::<c_void>(),
            )
        };
        if r != 0 {
            return None;
        }
        ids.into_iter()
            .find(|id| {
                get::<u32>(*id, kAudioDevicePropertyTransportType) == Some(kAudioDeviceTransportTypeBuiltIn)
                    && size(*id, kAudioDevicePropertyStreams, kAudioObjectPropertyScopeInput) > 0
            })
            .and_then(name)
    }
}
