//! Linux audio through PipeWire.
//!
//! Each stream gets a thread of its own, which serves PipeWire's loop in
//! short steps so the owner's stop request is seen between them. The audio
//! callback itself runs on PipeWire's real-time data thread.
//!
//! Every stream asks PipeWire for 48 kHz stereo float and lets it convert
//! from whatever the hardware is doing. Streams also ask for a small
//! quantum (the block size the whole audio graph runs at) while they run,
//! which is what keeps the delay down.

// "PipeWire" is the name of the thing this module talks to, not an
// identifier, and it runs through all the comments.
#![allow(clippy::doc_markdown)]

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use pipewire as pw;
use pipewire::loop_::Timeout;
use pipewire::properties::properties;
use pipewire::spa;
use pipewire::spa::param::audio::AudioFormat;
use pipewire::spa::pod::Pod;
use pipewire::stream::{StreamFlags, StreamState};

use super::{CaptureCallback, CapturePermission, Device, PlaybackCallback, Stream, MAX_BLOCK};

const RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
/// Bytes per frame on the stream: two float samples.
const STRIDE: usize = (CHANNELS as usize) * size_of::<f32>();
/// Block size asked of the audio graph, as "frames/rate". 128 frames is
/// 2.7 ms; PipeWire clamps it to its configured minimum.
const LATENCY: &str = "128/48000";
/// PipeWire's core object always has this id.
const CORE_ID: u32 = 0;
/// How long a stream thread serves its loop before looking for a stop
/// request. Also the most a stop can take to be noticed.
const STEP: Duration = Duration::from_millis(100);
/// How long PipeWire gets to confirm a stream before the caller gives up.
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);

// PipeWire never gates audio input behind a user prompt, so there is
// nothing to ask for.
pub fn capture_permission() -> CapturePermission {
    CapturePermission::Granted
}

pub fn request_capture_permission() {}

pub fn list_devices() -> io::Result<Vec<Device>> {
    // The registry reports devices from a callback the compiler takes to be
    // long-lived, so each one comes back through a channel instead of being
    // pushed into a borrowed list.
    let (found, found_rx) = mpsc::channel::<Device>();
    let failed = |what: &str, e: pw::Error| io::Error::other(format!("can't list audio devices: {what}: {e}"));

    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None).map_err(|e| failed("starting a PipeWire loop", e))?;
    let context = pw::context::ContextRc::new(&main_loop, None).map_err(|e| failed("opening PipeWire", e))?;
    let core = context.connect_rc(None).map_err(|e| failed("reaching PipeWire (is the pipewire service running?)", e))?;
    let registry = core.get_registry_rc().map_err(|e| failed("reading the device list", e))?;

    // Collect every audio node the registry shows...
    let _registry_listener = registry
        .add_listener_local()
        .global(move |global| {
            // Sending fails only once the receiving end is gone, which is after the loop has stopped.
            if let Some(device) = device_from(global) {
                let _ = found.send(device);
            }
        })
        .register();

    // ...until PipeWire has told us everything it has right now.
    let weak = main_loop.downgrade();
    let _core_listener = core
        .add_listener_local()
        .done(move |id, _seq| {
            if id == CORE_ID && let Some(main_loop) = weak.upgrade() {
                main_loop.quit();
            }
        })
        .register();
    core.sync(0).map_err(|e| failed("reading the device list", e))?;
    main_loop.run();

    let mut devices: Vec<Device> = found_rx.try_iter().collect();
    devices.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(devices)
}

/// Describes a registry entry as a device to pick, if it is one.
fn device_from(global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>) -> Option<Device> {
    if global.type_ != pw::types::ObjectType::Node {
        return None;
    }
    let props = global.props.as_ref()?;
    // Streams are aimed at a node by name, so it needs one.
    let id = props.get("node.name")?;
    let class = props.get("media.class").unwrap_or_default();
    // A sink is listed with inputs too: its monitor carries whatever is
    // playing through it.
    let (inputs, outputs) = match class {
        c if c.starts_with("Audio/Source") => (2, 0),
        "Audio/Sink" | "Audio/Sink/Virtual" | "Audio/Duplex" => (2, 2),
        _ => return None,
    };
    let name = props.get("node.description").unwrap_or(id);
    Some(Device {
        id: id.to_string(),
        name: name.to_string(),
        inputs,
        outputs,
        sample_rate: 0,
        buffer_frames: 0,
    })
}

pub fn open_capture(device_id: &str, callback: CaptureCallback) -> io::Result<Box<dyn Stream>> {
    start(
        Flow::In,
        Some(device_id),
        UserData { callback: Callback::Capture(callback), scratch: vec![0.0; MAX_BLOCK as usize * 2] },
    )
}

/// With no device, plays into a virtual microphone named "mdrab" that other
/// programs can pick as their input.
pub fn open_playback(device_id: &str, callback: PlaybackCallback) -> io::Result<Box<dyn Stream>> {
    start(
        Flow::Out,
        (!device_id.is_empty()).then_some(device_id),
        UserData { callback: Callback::Playback(callback), scratch: vec![0.0; MAX_BLOCK as usize * 2] },
    )
}

/// Which way audio crosses the stream, named as the program sees it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    /// From a device into the program.
    In,
    /// From the program into a device, or into a microphone others record from.
    Out,
}

enum Callback {
    Capture(CaptureCallback),
    Playback(PlaybackCallback),
}

/// Handed to PipeWire, which lends it back to every callback.
struct UserData {
    callback: Callback,
    /// Staging area so neither callback path allocates.
    scratch: Vec<f32>,
}

pub struct PipeWireStream {
    /// Set by the owner; the stream thread sees it between loop steps.
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Stream for PipeWireStream {}

impl Drop for PipeWireStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The one format every stream uses, as the bytes PipeWire wants it
/// described in. The caller keeps the bytes and borrows the pod from them.
fn format_bytes() -> Result<Vec<u8>, String> {
    use spa::pod::{Object, Value};
    use spa::sys::{SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR, SPA_PARAM_EnumFormat, SPA_TYPE_OBJECT_Format};

    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(CHANNELS);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[0] = SPA_AUDIO_CHANNEL_FL;
    position[1] = SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);

    let bytes = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(Object { type_: SPA_TYPE_OBJECT_Format, id: SPA_PARAM_EnumFormat, properties: info.into() }),
    )
    .map_err(|e| format!("can't describe the audio format: {e}"))?
    .0
    .into_inner();
    Ok(bytes)
}

fn properties_for(flow: Flow, target: Option<&str>) -> pw::properties::PropertiesBox {
    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::NODE_LATENCY => LATENCY,
    };
    match (flow, target) {
        // Capture whatever comes out of the chosen node, be it a microphone
        // or the monitor of a sink.
        (Flow::In, target) => {
            props.insert(*pw::keys::MEDIA_CATEGORY, "Capture".to_string());
            props.insert(*pw::keys::MEDIA_ROLE, "Production".to_string());
            if let Some(target) = target {
                props.insert(*pw::keys::TARGET_OBJECT, target.to_string());
            }
        }
        // Play into the chosen device.
        (Flow::Out, Some(target)) => {
            props.insert(*pw::keys::MEDIA_CATEGORY, "Playback".to_string());
            props.insert(*pw::keys::MEDIA_ROLE, "Production".to_string());
            props.insert(*pw::keys::TARGET_OBJECT, target.to_string());
        }
        // No target: be a microphone other programs can record from. A
        // stream that outputs sound is a source in PipeWire's terms. The
        // name is what other programs show as the microphone's.
        (Flow::Out, None) => {
            props.insert(*pw::keys::MEDIA_CLASS, "Audio/Source/Virtual".to_string());
            props.insert(*pw::keys::NODE_NAME, "mdrab".to_string());
            props.insert(*pw::keys::NODE_DESCRIPTION, "mdrab".to_string());
        }
    }
    props
}

/// Called on PipeWire's real-time thread once per cycle.
fn process(stream: &pw::stream::Stream, user: &mut UserData, flow: Flow) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    // Read before the data reference below, which borrows the buffer for good.
    let requested = buffer.requested();
    let Some(data) = buffer.datas_mut().first_mut() else {
        return;
    };
    match (&mut user.callback, flow) {
        (Callback::Capture(deliver), Flow::In) => {
            // Where this cycle's samples sit, noted before the buffer itself
            // is borrowed.
            let chunk = data.chunk();
            let start = chunk.offset() as usize;
            let end = start + chunk.size() as usize;
            let Some(bytes) = data.data() else {
                return;
            };
            let Some(frames) = bytes.get(start..end) else {
                return;
            };
            let count = (frames.len() / STRIDE).min(user.scratch.len() / 2);
            for (out, frame) in user.scratch.as_chunks_mut::<2>().0.iter_mut().zip(frames.as_chunks::<STRIDE>().0).take(count) {
                out[0] = f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
                out[1] = f32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
            }
            deliver(&user.scratch[..count * 2]);
        }
        (Callback::Playback(fill), Flow::Out) => {
            let Some(bytes) = data.data() else {
                return;
            };
            // As much as the graph asked for this cycle (it counts bytes),
            // or the whole buffer if it didn't say.
            let asked = if requested > 0 { (requested as usize) / STRIDE } else { bytes.len() / STRIDE };
            let count = asked.min(bytes.len() / STRIDE).min(user.scratch.len() / 2);
            fill(&mut user.scratch[..count * 2]);
            for (frame, pair) in bytes.as_chunks_mut::<STRIDE>().0.iter_mut().zip(user.scratch.as_chunks::<2>().0).take(count) {
                frame[..4].copy_from_slice(&pair[0].to_le_bytes());
                frame[4..8].copy_from_slice(&pair[1].to_le_bytes());
            }
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = STRIDE as i32;
            *chunk.size_mut() = (count * STRIDE) as u32;
        }
        _ => {}
    }
}

fn start(flow: Flow, target: Option<&str>, user: UserData) -> io::Result<Box<dyn Stream>> {
    let stop = Arc::new(AtomicBool::new(false));
    let (announced, opened) = mpsc::channel::<Result<(), String>>();
    let thread = thread::Builder::new()
        .name("mdrab-audio".into())
        .spawn({
            let stop = Arc::clone(&stop);
            let target = target.map(str::to_string);
            let direction = match flow {
                Flow::In => spa::utils::Direction::Input,
                Flow::Out => spa::utils::Direction::Output,
            };
            // Only a stream aimed at a device may be connected to one.
            let flags = StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS | if target.is_some() { StreamFlags::AUTOCONNECT } else { StreamFlags::empty() };
            move || {
                // PipeWire's objects are tied to the thread that makes them,
                // which is this one.
                pw::init();
                let props = properties_for(flow, target.as_deref());
                let run = || -> Result<(), String> {
                    let main_loop = pw::main_loop::MainLoopRc::new(None).map_err(|e| format!("can't start a PipeWire loop: {e}"))?;
                    let context = pw::context::ContextRc::new(&main_loop, None).map_err(|e| format!("can't open PipeWire: {e}"))?;
                    let core = context.connect_rc(None).map_err(|e| format!("can't reach PipeWire (is the pipewire service running?): {e}"))?;
                    let stream = pw::stream::StreamRc::new(core, "mdrab", props).map_err(|e| format!("can't open an audio stream: {e}"))?;
                    // The listener owns the user data for as long as it lives.
                    let report = announced.clone();
                    let listener = stream
                        .add_local_listener_with_user_data(user)
                        .state_changed(move |_stream, _user, _old, new| {
                            // Connecting is the in-between state; anything else settles the question.
                            let outcome = match new {
                                StreamState::Paused | StreamState::Streaming => Ok(()),
                                StreamState::Error(message) => Err(format!("can't open the audio stream: {message}")),
                                StreamState::Unconnected | StreamState::Connecting => return,
                            };
                            // A later change finds nobody listening, which is fine.
                            let _ = report.send(outcome);
                        })
                        .process(move |stream, user| process(stream, user, flow))
                        .register()
                        .map_err(|e| format!("can't attach the audio callback: {e}"))?;
                    let bytes = format_bytes()?;
                    let pod = Pod::from_bytes(&bytes).ok_or_else(|| "can't describe the audio format".to_string())?;
                    let mut params = [pod];
                    stream
                        .connect(direction, None, flags, &mut params)
                        .map_err(|e| format!("can't connect the audio stream: {e}"))?;
                    // Serve the loop a step at a time, so a stop request is
                    // noticed within one. What a step reports is of no use
                    // here: the stream's state comes through the listener.
                    while !stop.load(Ordering::Acquire) {
                        let _ = main_loop.loop_().iterate(Timeout::Finite(STEP));
                    }
                    drop(listener);
                    drop(stream);
                    Ok(())
                };
                if let Err(message) = run() {
                    let _ = announced.send(Err(message));
                }
            }
        })
        .map_err(|e| io::Error::other(format!("can't start the audio thread: {e}")))?;

    // Wait for PipeWire to confirm the stream, or to give up on it. Dropping
    // the half-open stream stops its thread.
    match opened.recv_timeout(OPEN_TIMEOUT) {
        Ok(Ok(())) => Ok(Box::new(PipeWireStream { stop, thread: Some(thread) })),
        outcome => {
            drop(PipeWireStream { stop, thread: Some(thread) });
            Err(io::Error::other(match outcome {
                Ok(Err(message)) => message,
                _ => "the audio device did not respond".to_string(),
            }))
        }
    }
}
