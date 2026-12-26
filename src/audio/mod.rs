//! Audio devices. Each platform supplies the same few things.
//!
//! Audio crosses the boundary as interleaved stereo `f32` frames at 48 kHz,
//! the same shape it has on the wire, whatever the device itself runs at.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::{capture_permission, list_devices, open_capture, open_playback, request_capture_permission};
#[cfg(target_os = "linux")]
mod pipewire;
#[cfg(target_os = "linux")]
pub use pipewire::{capture_permission, list_devices, open_capture, open_playback, request_capture_permission};
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod unsupported;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub use unsupported::{capture_permission, list_devices, open_capture, open_playback, request_capture_permission};

/// The most frames any platform will hand a callback at once.
pub const MAX_BLOCK: u32 = 16384;

/// An audio device the user can pick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// Stable platform identifier.
    pub id: String,
    pub name: String,
    pub inputs: u32,
    pub outputs: u32,
    pub sample_rate: u32,
    /// Frames the device delivers per callback, if it says.
    pub buffer_frames: u32,
}

/// An open stream. It stops when dropped.
pub trait Stream: Send {}

/// Whether this program may capture audio. Operating systems ask the user
/// before letting a program listen to anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapturePermission {
    Granted,
    /// The user has never been asked.
    Undetermined,
    /// The user said no, or a policy forbids it.
    Blocked,
}

/// Receives captured frames.
pub type CaptureCallback = Box<dyn FnMut(&[f32]) + Send>;
/// Fills the frames a playback device is about to play.
pub type PlaybackCallback = Box<dyn FnMut(&mut [f32]) + Send>;


/// The tests that use a real audio device all share it, so they take turns.
#[cfg(test)]
pub(crate) static TEST_DEVICE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
