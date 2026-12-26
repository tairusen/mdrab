//! Placeholder for platforms without an audio layer yet.

use std::io;

use super::{CaptureCallback, CapturePermission, Device, PlaybackCallback, Stream};

fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "this platform has no audio support yet")
}

pub fn capture_permission() -> CapturePermission {
    CapturePermission::Granted
}

pub fn request_capture_permission() {}

pub fn list_devices() -> io::Result<Vec<Device>> {
    Err(unsupported())
}

pub fn open_capture(_device_id: &str, _callback: CaptureCallback) -> io::Result<Box<dyn Stream>> {
    Err(unsupported())
}

pub fn open_playback(_device_id: &str, _callback: PlaybackCallback) -> io::Result<Box<dyn Stream>> {
    Err(unsupported())
}
