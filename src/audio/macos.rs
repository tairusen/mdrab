//! macOS audio: devices and streams through Core Audio's HAL output unit.
//!
//! The HAL output unit is the system's standard way to talk to an audio
//! device. It converts sample rates for us, so every stream is 48 kHz float
//! whatever the device runs at. It leaves the device's own buffer size and
//! format alone: mdrab never changes another program's audio settings.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::io;
use std::mem::MaybeUninit;
use std::ptr::{self, NonNull};

use objc2_audio_toolbox::{
    AudioComponentDescription, AudioComponentFindNext, AudioComponentInstanceDispose,
    AudioComponentInstanceNew, AudioOutputUnitStart, AudioOutputUnitStop, AudioUnit, AudioUnitElement,
    AudioUnitInitialize, AudioUnitPropertyID, AudioUnitRender, AudioUnitRenderActionFlags, AudioUnitScope,
    AudioUnitSetProperty, AudioUnitUninitialize, AURenderCallbackStruct, kAudioOutputUnitProperty_CurrentDevice,
    kAudioOutputUnitProperty_EnableIO, kAudioOutputUnitProperty_SetInputCallback, kAudioUnitErr_TooManyFramesToProcess,
    kAudioUnitManufacturer_Apple,
    kAudioUnitProperty_MaximumFramesPerSlice, kAudioUnitProperty_SetRenderCallback, kAudioUnitProperty_StreamFormat,
    kAudioUnitScope_Global, kAudioUnitScope_Input, kAudioUnitScope_Output, kAudioUnitSubType_HALOutput,
    kAudioUnitType_Output,
};
use objc2_core_audio::{
    AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectID, AudioObjectPropertyAddress,
    AudioObjectPropertyScope, AudioObjectPropertySelector, kAudioDevicePropertyBufferFrameSize,
    kAudioDevicePropertyDeviceUID, kAudioDevicePropertyNominalSampleRate, kAudioDevicePropertyStreamConfiguration,
    kAudioHardwarePropertyDevices, kAudioObjectPropertyElementMain, kAudioObjectPropertyName,
    kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeInput, kAudioObjectPropertyScopeOutput,
    kAudioObjectSystemObject,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp, kAudioFormatFlagIsFloat,
    kAudioFormatFlagIsNonInterleaved, kAudioFormatFlagIsPacked, kAudioFormatLinearPCM,
};
use objc2_core_foundation::CFString;
use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};

use super::{CaptureCallback, Device, PlaybackCallback, Stream};

/// The most frames a stream asks to be handed at once. Callbacks are
/// normally the device's buffer size, a few hundred frames.
const MAX_FRAMES: usize = 4096;
const RATE: f64 = 48_000.0;

type OsResult<T> = Result<T, String>;

/// Turns a Core Audio status code into something a person can read.
fn explain(status: i32, what: &str) -> String {
    if status >= 0 {
        let code = status as u32;
        let tag: String = (0..4).map(|i| char::from_u32((code >> (24 - 8 * i)) & 0xff).unwrap_or('?')).collect();
        format!("{what} failed ({tag})")
    } else {
        format!("{what} failed (error {status})")
    }
}

fn check(status: i32, what: &str) -> OsResult<()> {
    if status == 0 { Ok(()) } else { Err(explain(status, what)) }
}

fn address(selector: AudioObjectPropertySelector, scope: AudioObjectPropertyScope) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress { mSelector: selector, mScope: scope, mElement: kAudioObjectPropertyElementMain }
}

/// Reads a property whose value is a fixed-size `T`.
fn property<T>(object: AudioObjectID, selector: AudioObjectPropertySelector, scope: AudioObjectPropertyScope) -> Option<T> {
    let address = address(selector, scope);
    let mut size = size_of::<T>() as u32;
    let mut value = MaybeUninit::<T>::uninit();
    let out = NonNull::new(value.as_mut_ptr().cast::<c_void>())?;
    // SAFETY: the address, size and output pointer all point to live,
    // correctly sized storage for the duration of the call.
    let status = unsafe { AudioObjectGetPropertyData(object, NonNull::from(&address), 0, ptr::null(), NonNull::from(&mut size), out) };
    if status != 0 {
        return None;
    }
    // SAFETY: the call succeeded and wrote `size_of::<T>()` bytes.
    Some(unsafe { value.assume_init() })
}

/// Number of channels a device has in one direction. A device can carry
/// several channels on one stream, so streams are not counted, channels are.
fn channel_count(object: AudioObjectID, scope: AudioObjectPropertyScope) -> u32 {
    let address = address(kAudioDevicePropertyStreamConfiguration, scope);
    let mut size = 0u32;
    // SAFETY: as in `property`.
    let status = unsafe { AudioObjectGetPropertyDataSize(object, NonNull::from(&address), 0, ptr::null(), NonNull::from(&mut size)) };
    if status != 0 || size < size_of::<AudioBufferList>() as u32 {
        return 0;
    }
    // u64 storage so the list it becomes is properly aligned.
    let mut storage = vec![0u64; (size as usize).div_ceil(size_of::<u64>())];
    let Some(out) = NonNull::new(storage.as_mut_ptr().cast::<c_void>()) else {
        return 0;
    };
    // SAFETY: `storage` is `size` bytes, which the call fills with a buffer list.
    let status = unsafe { AudioObjectGetPropertyData(object, NonNull::from(&address), 0, ptr::null(), NonNull::from(&mut size), out) };
    if status != 0 {
        return 0;
    }
    // SAFETY: the call succeeded, so `storage` now holds a complete list.
    let list = unsafe { &*storage.as_ptr().cast::<AudioBufferList>() };
    (0..list.mNumberBuffers as usize)
        // SAFETY: the list declares this many buffers and `size` covered them all.
        .map(|i| unsafe { *list.mBuffers.as_ptr().add(i) }.mNumberChannels)
        .sum()
}

fn text(value: *const CFString) -> String {
    if value.is_null() {
        String::new()
    } else {
        // SAFETY: Core Audio handed us a live string object.
        unsafe { &*value }.to_string()
    }
}

fn system_object_ids() -> Vec<AudioObjectID> {
    let address = address(kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal);
    let mut size = 0u32;
    // SAFETY: as in `property`.
    let status = unsafe { AudioObjectGetPropertyDataSize(kAudioObjectSystemObject as AudioObjectID, NonNull::from(&address), 0, ptr::null(), NonNull::from(&mut size)) };
    if status != 0 {
        return Vec::new();
    }
    let mut ids = vec![0 as AudioObjectID; size as usize / size_of::<AudioObjectID>()];
    let Some(out) = NonNull::new(ids.as_mut_ptr().cast::<c_void>()) else {
        return Vec::new();
    };
    // SAFETY: `ids` holds `size` bytes of `AudioObjectID`s, as asked for.
    let status = unsafe { AudioObjectGetPropertyData(kAudioObjectSystemObject as AudioObjectID, NonNull::from(&address), 0, ptr::null(), NonNull::from(&mut size), out) };
    if status != 0 { Vec::new() } else { ids }
}

fn describe(id: AudioObjectID) -> Option<Device> {
    let global = kAudioObjectPropertyScopeGlobal;
    let name = text(property::<*const CFString>(id, kAudioObjectPropertyName, global)?);
    let uid = text(property::<*const CFString>(id, kAudioDevicePropertyDeviceUID, global)?);
    let inputs = channel_count(id, kAudioObjectPropertyScopeInput);
    let outputs = channel_count(id, kAudioObjectPropertyScopeOutput);
    let sample_rate = property::<f64>(id, kAudioDevicePropertyNominalSampleRate, global).unwrap_or(RATE);
    let buffer_frames = property::<u32>(id, kAudioDevicePropertyBufferFrameSize, global).unwrap_or(0);
    (inputs + outputs > 0).then_some(Device {
        id: uid,
        name,
        inputs,
        outputs,
        sample_rate: sample_rate as u32,
        buffer_frames,
    })
}

/// Every platform's `list_devices` can fail, even if this one doesn't.
#[allow(clippy::unnecessary_wraps)]
pub fn capture_permission() -> super::CapturePermission {
    use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};

    // SAFETY: reading a constant string object the framework owns.
    let Some(audio) = (unsafe { AVMediaTypeAudio }) else {
        return super::CapturePermission::Blocked;
    };
    // SAFETY: class methods on a valid media type.
    match unsafe { AVCaptureDevice::authorizationStatusForMediaType(audio) } {
        AVAuthorizationStatus::Authorized => super::CapturePermission::Granted,
        AVAuthorizationStatus::NotDetermined => super::CapturePermission::Undetermined,
        _ => super::CapturePermission::Blocked,
    }
}

pub fn request_capture_permission() {
    use objc2_av_foundation::{AVCaptureDevice, AVMediaTypeAudio};

    // SAFETY: reading a constant string object the framework owns.
    let Some(audio) = (unsafe { AVMediaTypeAudio }) else {
        return;
    };
    // The answer comes back later on this handler; the window just asks the
    // system again the next time Start is pressed.
    let handler = block2::RcBlock::new(|_granted: objc2::runtime::Bool| {});
    // SAFETY: class method on a valid media type with a matching block.
    unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(audio, &handler) };
}

/// Every platform's `list_devices` can fail, even if this one doesn't.
#[allow(clippy::unnecessary_wraps)]
pub fn list_devices() -> io::Result<Vec<Device>> {
    Ok(system_object_ids().into_iter().filter_map(describe).collect())
}

/// Finds a device by the identifier it was listed with.
fn lookup(device_id: &str) -> Option<(AudioObjectID, Device)> {
    system_object_ids()
        .into_iter()
        .filter_map(|id| describe(id).map(|device| (id, device)))
        .find(|(_, device)| device.id == device_id)
}

fn new_unit() -> OsResult<AudioUnit> {
    let description = AudioComponentDescription {
        componentType: kAudioUnitType_Output,
        componentSubType: kAudioUnitSubType_HALOutput,
        componentManufacturer: kAudioUnitManufacturer_Apple,
        componentFlags: 0,
        componentFlagsMask: 0,
    };
    // SAFETY: plain calls with valid pointers to our own storage.
    let component = unsafe { AudioComponentFindNext(ptr::null_mut(), NonNull::from(&description)) };
    if component.is_null() {
        return Err("the system audio unit was not found".into());
    }
    let mut unit: AudioUnit = ptr::null_mut();
    // SAFETY: `component` is the unit we just found.
    check(unsafe { AudioComponentInstanceNew(component, NonNull::from(&mut unit)) }, "opening the system audio unit")?;
    Ok(unit)
}

fn set<T>(unit: AudioUnit, id: AudioUnitPropertyID, scope: AudioUnitScope, element: AudioUnitElement, value: &T, what: &str) -> OsResult<()> {
    // SAFETY: `value` points to a `T` and the size says so.
    let status = unsafe { AudioUnitSetProperty(unit, id, scope, element, ptr::from_ref(value).cast::<c_void>(), size_of::<T>() as u32) };
    check(status, what)
}

/// 48 kHz float, one buffer per channel.
fn format(channels: u32) -> AudioStreamBasicDescription {
    AudioStreamBasicDescription {
        mSampleRate: RATE,
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked | kAudioFormatFlagIsNonInterleaved,
        mBytesPerPacket: 4,
        mFramesPerPacket: 1,
        mBytesPerFrame: 4,
        mChannelsPerFrame: channels,
        mBitsPerChannel: 32,
        mReserved: 0,
    }
}

/// A buffer list with room for two buffers. `AudioBufferList` declares one
/// and expects more to follow in memory.
#[repr(C)]
struct BufferList {
    list: AudioBufferList,
    spare: AudioBuffer,
}

impl BufferList {
    fn new() -> Self {
        let buffer = AudioBuffer { mNumberChannels: 1, mDataByteSize: 0, mData: ptr::null_mut() };
        Self { list: AudioBufferList { mNumberBuffers: 2, mBuffers: [buffer] }, spare: buffer }
    }

    fn buffers(&mut self) -> &mut [AudioBuffer] {
        // SAFETY: `list` and `spare` are adjacent in a #[repr(C)] struct,
        // which is the layout the system API documents.
        unsafe { std::slice::from_raw_parts_mut(self.list.mBuffers.as_mut_ptr(), 2) }
    }
}

/// Everything the capture callback needs, on the audio thread only.
struct Capture {
    unit: AudioUnit,
    channels: usize,
    /// One plane of `MAX_FRAMES` per channel, as the unit delivers it.
    planar: Vec<f32>,
    interleaved: Vec<f32>,
    on_frames: CaptureCallback,
}

/// Everything the playback callback needs, on the audio thread only.
struct Playback {
    interleaved: Vec<f32>,
    on_frames: PlaybackCallback,
}

/// The HAL output unit's input callback: called once per device input cycle.
/// The data isn't handed to us; we pull it with `AudioUnitRender` on the
/// input bus.
unsafe extern "C-unwind" fn capture_callback(
    ref_con: NonNull<c_void>,
    flags: NonNull<AudioUnitRenderActionFlags>,
    time: NonNull<AudioTimeStamp>,
    bus: u32,
    frames: u32,
    _io_data: *mut AudioBufferList,
) -> i32 {
    // SAFETY: `ref_con` is the `Box<Capture>` the stream still owns. The
    // unit calls this on one thread, and only until the stream stops it.
    let ctx = unsafe { &mut *ref_con.cast::<Capture>().as_ptr() };
    let frames = frames as usize;
    if frames > MAX_FRAMES {
        return kAudioUnitErr_TooManyFramesToProcess;
    }

    let base = ctx.planar.as_mut_ptr();
    let mut buffers = BufferList::new();
    for (channel, buffer) in buffers.buffers().iter_mut().enumerate() {
        buffer.mDataByteSize = (frames * size_of::<f32>()) as u32;
        buffer.mData = unsafe { base.add(channel * MAX_FRAMES) }.cast();
    }
    // Pull the device's input into our planes.
    // SAFETY: the buffer list describes `frames` floats per channel of our
    // own storage, and the unit is running on this very thread.
    let status = unsafe { AudioUnitRender(ctx.unit, flags.as_ptr(), time, bus, frames as u32, NonNull::from(&mut buffers.list)) };
    if status != 0 {
        return status;
    }
    if status != 0 {
        return status;
    }

    let mono = ctx.channels == 1;
    for i in 0..frames {
        let left = ctx.planar[i];
        let right = if mono { left } else { ctx.planar[MAX_FRAMES + i] };
        ctx.interleaved[2 * i] = left;
        ctx.interleaved[2 * i + 1] = right;
    }
    (ctx.on_frames)(&ctx.interleaved[..2 * frames]);
    0
}

unsafe extern "C-unwind" fn playback_callback(
    ref_con: NonNull<c_void>,
    _flags: NonNull<AudioUnitRenderActionFlags>,
    _time: NonNull<AudioTimeStamp>,
    _bus: u32,
    frames: u32,
    io_data: *mut AudioBufferList,
) -> i32 {
    // SAFETY: as in `capture_callback`; `io_data` is a list with as many
    // buffers as the format we set up, at most two.
    let ctx = unsafe { &mut *ref_con.cast::<Playback>().as_ptr() };
    let list = unsafe { &mut *io_data.cast::<BufferList>() };
    let frames = frames as usize;
    if frames > MAX_FRAMES {
        return kAudioUnitErr_TooManyFramesToProcess;
    }
    (ctx.on_frames)(&mut ctx.interleaved[..2 * frames]);
    let count = list.list.mNumberBuffers as usize;
    for (channel, buffer) in list.buffers().iter_mut().enumerate().take(count) {
        let out = buffer.mData.cast::<f32>();
        for i in 0..frames {
            unsafe { *out.add(i) = ctx.interleaved[2 * i + channel.min(1)] };
        }
    }
    0
}

/// What the unit's callback points at. It is only held, never read: the
/// unit's callback reaches it through a raw pointer, and it has to outlive
/// the unit.
#[allow(dead_code)]
enum Context {
    Capture(Box<Capture>),
    Playback(Box<Playback>),
}

struct HalStream {
    unit: AudioUnit,
    _context: Context,
    /// Keeps macOS from suspending the process while the stream runs.
    _nap: NapGuard,
}

/// Tells macOS, for as long as the stream runs, that this process is doing
/// user-initiated work. Without this, App Nap throttles and suspends the
/// process when the window is in the background — which stalls the audio
/// threads and the sender with them, until the next mouse movement makes
/// the system look again.
struct NapGuard {
    activity: objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2::runtime::NSObjectProtocol>>,
}

impl NapGuard {
    fn start() -> Self {
        let info = NSProcessInfo::processInfo();
        let activity = info.beginActivityWithOptions_reason(
            NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
            &NSString::from_str("mdrab is streaming audio"),
        );
        Self { activity }
    }
}

impl Drop for NapGuard {
    fn drop(&mut self) {
        // SAFETY: this is the exact token beginActivity returned, and it
        // hasn't ended yet.
        unsafe { NSProcessInfo::processInfo().endActivity(&self.activity) };
    }
}

// SAFETY: the unit handle is only touched by whichever thread owns the
// stream (to stop and dispose it), and Core Audio's own threads.
unsafe impl Send for HalStream {}

impl Stream for HalStream {}

impl Drop for HalStream {
    fn drop(&mut self) {
        // SAFETY: `unit` is a live instance that only this thread touches.
        // Stop first: once it returns, no callback is running, so the
        // context can go away safely.
        unsafe {
            AudioOutputUnitStop(self.unit);
            AudioUnitUninitialize(self.unit);
            AudioComponentInstanceDispose(self.unit);
        }
    }
}

/// Runs `setup`; if it fails, throws the unit away and reports why.
fn with_unit<T>(setup: impl FnOnce(AudioUnit) -> OsResult<T>) -> io::Result<T> {
    let unit = new_unit().map_err(io::Error::other)?;
    match setup(unit) {
        Ok(value) => Ok(value),
        Err(message) => {
            // SAFETY: `unit` was just created and nothing else references it.
            unsafe { AudioComponentInstanceDispose(unit) };
            Err(io::Error::other(message))
        }
    }
}

pub fn open_capture(device_id: &str, callback: CaptureCallback) -> io::Result<Box<dyn Stream>> {
    let (object, device) = lookup(device_id).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "device not found (unplugged or removed?)"))?;
    if device.inputs == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "that device has no inputs"));
    }
    let stream = with_unit(|unit| {
        set(unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, 0, &object, "selecting the device")?;
        set(unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Input, 1, &1u32, "enabling input")?;
        set(unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Output, 0, &0u32, "disabling output")?;
        let channels = device.inputs.min(2);
        set(unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, 1, &format(channels), "setting the input format")?;
        set(unit, kAudioUnitProperty_MaximumFramesPerSlice, kAudioUnitScope_Global, 0, &(MAX_FRAMES as u32), "setting the buffer limit")?;

        let mut context = Box::new(Capture {
            unit,
            channels: channels as usize,
            planar: vec![0.0; 2 * MAX_FRAMES],
            interleaved: vec![0.0; 2 * MAX_FRAMES],
            on_frames: callback,
        });
        let callback = AURenderCallbackStruct {
            inputProc: Some(capture_callback),
            inputProcRefCon: (&raw mut *context).cast(),
        };
        // The unit's dedicated input callback. Unlike the ordinary render
        // callback it runs even though the output side is switched off.
        set(unit, kAudioOutputUnitProperty_SetInputCallback, kAudioUnitScope_Global, 0, &callback, "installing the callback")?;
        // SAFETY: the unit is fully configured and not yet running.
        check(unsafe { AudioUnitInitialize(unit) }, "starting the stream")?;
        check(unsafe { AudioOutputUnitStart(unit) }, "starting the stream")?;
        Ok(HalStream { unit, _context: Context::Capture(context), _nap: NapGuard::start() })
    })?;
    Ok(Box::new(stream))
}

pub fn open_playback(device_id: &str, callback: PlaybackCallback) -> io::Result<Box<dyn Stream>> {
    let (object, device) = lookup(device_id).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "device not found (unplugged or removed?)"))?;
    if device.outputs == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "that device has no outputs"));
    }
    let stream = with_unit(|unit| {
        set(unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, 0, &object, "selecting the device")?;
        set(unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Output, 0, &1u32, "enabling output")?;
        set(unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Input, 1, &0u32, "disabling input")?;
        let channels = device.outputs.min(2);
        // We feed the output element on its input side; it converts to the
        // device's own format from there.
        set(unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, 0, &format(channels), "setting the output format")?;
        set(unit, kAudioUnitProperty_MaximumFramesPerSlice, kAudioUnitScope_Global, 0, &(MAX_FRAMES as u32), "setting the buffer limit")?;

        let mut context = Box::new(Playback { interleaved: vec![0.0; 2 * MAX_FRAMES], on_frames: callback });
        let callback = AURenderCallbackStruct {
            inputProc: Some(playback_callback),
            inputProcRefCon: (&raw mut *context).cast(),
        };
        set(unit, kAudioUnitProperty_SetRenderCallback, kAudioUnitScope_Input, 0, &callback, "installing the callback")?;
        // SAFETY: the unit is fully configured and not yet running.
        check(unsafe { AudioUnitInitialize(unit) }, "starting the stream")?;
        check(unsafe { AudioOutputUnitStart(unit) }, "starting the stream")?;
        Ok(HalStream { unit, _context: Context::Playback(context), _nap: NapGuard::start() })
    })?;
    Ok(Box::new(stream))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::thread;
    use std::time::Duration;

    use super::*;

    fn first_device(name_contains: &str) -> Option<Device> {
        list_devices().unwrap().into_iter().find(|d| d.name.contains(name_contains))
    }

    fn sleep_a_moment() {
        thread::sleep(Duration::from_millis(600));
    }

    fn take_device() -> std::sync::MutexGuard<'static, () > {
        crate::audio::TEST_DEVICE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Opens a real output for half a second. It only ever plays silence,
    /// so it needs no permission and makes no sound.
    #[test]
    #[ignore = "needs a real audio device"]
    fn playback_stream_runs_and_stops_cleanly() {
        let _turn = take_device();
        let device = list_devices().unwrap().into_iter().find(|d| d.outputs > 0).expect("no output device");
        let callbacks = Arc::new(AtomicU32::new(0));
        let largest = Arc::new(AtomicU32::new(0));
        let stream = open_playback(
            &device.id,
            Box::new({
                let (callbacks, largest) = (Arc::clone(&callbacks), Arc::clone(&largest));
                move |out| {
                    out.fill(0.0);
                    callbacks.fetch_add(1, Ordering::Relaxed);
                    largest.fetch_max((out.len() / 2) as u32, Ordering::Relaxed);
                }
            }),
        )
        .unwrap();
        sleep_a_moment();
        drop(stream);
        let calls = callbacks.load(Ordering::Relaxed);
        let most = largest.load(Ordering::Relaxed);
        eprintln!("{}: {calls} callbacks in 0.6 s, up to {most} frames each", device.name);
        assert!(calls >= 10, "the device never asked for audio");
        assert!(most > 0 && most <= MAX_FRAMES as u32);
    }

    /// Plays a steady signal into a loopback driver and reads it back.
    /// Proves the channel order, sign and sample format come through intact.
    #[test]
    #[ignore = "needs BlackHole and microphone permission"]
    fn loopback_device_carries_audio() {
        let _turn = take_device();
        let device = first_device("BlackHole").expect("BlackHole 2ch is not installed (or coreaudiod needs a restart)");
        let tone = open_playback(
            &device.id,
            Box::new(move |out| {
                // Left high, right low and inverted: a wiring mistake would show.
                for pair in out.as_chunks_mut::<2>().0 {
                    pair[0] = 0.25;
                    pair[1] = -0.5;
                }
            }),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(300));

        let captured = Arc::new(std::sync::Mutex::new(Vec::<f32>::new()));
        let mic = open_capture(
            &device.id,
            Box::new({
                let captured = Arc::clone(&captured);
                move |frames| captured.lock().unwrap().extend_from_slice(frames)
            }),
        )
        .unwrap();
        sleep_a_moment();
        drop(mic);
        drop(tone);

        let captured = captured.lock().unwrap().clone();
        let frames = captured.as_chunks::<2>().0;
        let in_tune = |f: &[f32; 2]| (f[0] - 0.25).abs() < 1e-4 && (f[1] + 0.5).abs() < 1e-4;
        // Longest unbroken run of the test signal.
        let mut run = 0;
        let mut longest = 0;
        for f in frames {
            run = if in_tune(f) { run + 1 } else { 0 };
            longest = longest.max(run);
        }
        eprintln!("captured {} frames from {}, longest matching run {}", frames.len(), device.name, longest);
        assert!(longest >= 1000, "the signal did not come back through {} (microphone permission denied?)", device.name);
    }
}

