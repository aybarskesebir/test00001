//! Odadayken bilgisayar uyumasın, sistem uygulamayı "arka planda" diye
//! yavaşlatmasın (macOS App Nap sesi kesik kesik yapar).

#[cfg(target_os = "macos")]
pub struct Awake(
    objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_foundation::NSObjectProtocol>>,
    objc2::rc::Retained<objc2_foundation::NSProcessInfo>,
);

#[cfg(target_os = "macos")]
impl Awake {
    pub fn new() -> Self {
        use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};
        let p = NSProcessInfo::processInfo();
        let o = NSActivityOptions::UserInitiated
            | NSActivityOptions::LatencyCritical
            | NSActivityOptions::IdleDisplaySleepDisabled;
        let t = p.beginActivityWithOptions_reason(o, &NSString::from_str("Sesli görüşme"));
        Self(t, p)
    }
}

#[cfg(target_os = "macos")]
impl Drop for Awake {
    fn drop(&mut self) {
        // SAFETY: jeton bu süreçte alındı, bir kez kapanıyor.
        unsafe { self.1.endActivity(&self.0) };
    }
}

#[cfg(windows)]
pub struct Awake;

#[cfg(windows)]
impl Awake {
    pub fn new() -> Self {
        use windows::Win32::System::Power::*;
        // Çağıran iş parçacığı (ses motoru) yaşadıkça geçerli.
        unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED) };
        Self
    }
}

#[cfg(windows)]
impl Drop for Awake {
    fn drop(&mut self) {
        use windows::Win32::System::Power::*;
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
    }
}

#[cfg(target_os = "linux")]
pub struct Awake;

#[cfg(target_os = "linux")]
impl Awake {
    pub fn new() -> Self {
        Self
    }
}
