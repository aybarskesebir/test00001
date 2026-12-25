//! Windows arka ucu: Windows Graphics Capture + Media Foundation.

mod camera;
mod capture;
mod convert;
mod loopback;
mod mf;

use std::sync::Arc;

use anyhow::{Result, bail};

use super::*;

pub use camera::list_cameras;
pub use capture::list_screens;
pub use mf::{can_decode_hevc, can_encode_hevc};

pub fn open(target: &Target, sinks: Arc<Sinks>) -> Result<Box<dyn Source>> {
    match target {
        Target::Display(_) | Target::Window(_) => Ok(Box::new(capture::ScreenSource::open(target, sinks)?)),
        Target::Camera(id) => Ok(Box::new(camera::CameraSource::open(id.clone(), sinks)?)),
        Target::Test { .. } => bail!("yalnız testlerde"),
    }
}

pub fn new_decoder() -> Result<Box<dyn Decoder>> {
    Ok(Box::new(mf::MfDecoder::new()?))
}
