//! Ties the pieces together: this machine's audio devices, a sender and a
//! receiver. The window only talks to this module.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, UNIX_EPOCH};

use crate::audio::{self, Stream, MAX_BLOCK};
use crate::jitter::{JitterBuffer, Stats};
use crate::link::{Packet, PacketQueue, ReceiveStats, SendStatus, SendStats, Wakeup};
use crate::rtp::{self, Header, MAX_FRAMES_PER_PACKET, MAX_PACKET_LEN, RATE};

/// Audio from one of this machine's devices, sent to another computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendConfig {
    /// Capture device, by platform identifier.
    pub device: String,
    /// The other computer, as a host name or IP address.
    pub host: String,
    pub port: u16,
}

/// Audio from another computer, played into this machine as a microphone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceiveConfig {
    /// Playback device. Empty means the platform's own virtual microphone.
    pub device: String,
    pub port: u16,
    /// Buffer depth to aim for, in milliseconds.
    pub buffer_ms: u32,
}

/// What the window shows.
#[derive(Clone, Copy, Debug, Default)]
pub struct View {
    /// Sender counters, when sending.
    pub send: Option<SendStatus>,
    /// Receiver counters, where packets come from and socket errors, when receiving.
    pub receive: Option<(Stats, Option<SocketAddr>, u64)>,
}

pub struct Engine {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    /// Stopping the streams is the first thing shutdown does.
    streams: Vec<Box<dyn Stream>>,
    wake: Option<Arc<Wakeup>>,
    send: Option<Arc<SendStats>>,
    receive: Option<(Arc<JitterBuffer>, Arc<ReceiveStats>)>,
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Audio first: once the streams are gone no callback runs and no
        // more packets are queued.
        self.streams.clear();
        self.stop.store(true, Ordering::Release);
        if let Some(wake) = &self.wake {
            wake.wake();
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

impl Engine {
    /// Starts whichever parts are enabled. On failure nothing is left
    /// running and the message says what went wrong.
    pub fn start(send: Option<&SendConfig>, receive: Option<&ReceiveConfig>) -> Result<Self, String> {
        let mut engine = Self {
            stop: Arc::new(AtomicBool::new(false)),
            threads: Vec::new(),
            streams: Vec::new(),
            wake: None,
            send: None,
            receive: None,
        };
        if let Some(config) = send {
            engine.start_send(config)?;
        }
        if let Some(config) = receive {
            engine.start_receive(config)?;
        }
        Ok(engine)
    }

    pub fn view(&self) -> View {
        View {
            send: self.send.as_ref().map(|stats| crate::link::send_status(stats)),
            receive: self.receive.as_ref().map(|(jitter, net)| {
                (jitter.stats(), net.source(), net.errors.load(Ordering::Relaxed))
            }),
        }
    }

    /// Lets the window fade the level meter after sound stops.
    pub fn decay_peak(&self) {
        if let Some(stats) = &self.send {
            crate::link::decay_peak(stats);
        }
    }

    /// Changes the receiver's buffer depth while running.
    pub fn set_buffer_ms(&self, ms: u32) {
        if let Some((jitter, _)) = &self.receive {
            jitter.set_target(frames_in(ms));
        }
    }

    fn start_send(&mut self, config: &SendConfig) -> Result<(), String> {
        let target = crate::link::resolve(&config.host, config.port)
            .map_err(|e| format!("can't find {}:{}: {e}", config.host, config.port))?;
        let socket = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("can't open a UDP socket: {e}"))?;
        // If the network stalls, give up on a packet rather than queue forever.
        socket
            .set_write_timeout(Some(Duration::from_millis(250)))
            .map_err(|e| format!("can't set the socket timeout: {e}"))?;

        let queue = crate::link::packet_queue();
        let wake = Arc::new(Wakeup::new().map_err(|e| format!("can't create the wake-up pipe: {e}"))?);
        let stats = Arc::new(SendStats::default());
        self.wake = Some(Arc::clone(&wake));

        let thread = std::thread::Builder::new()
            .name("mdrab-send".into())
            .spawn({
                let (queue, wake, stop, stats) =
                    (Arc::clone(&queue), Arc::clone(&wake), Arc::clone(&self.stop), Arc::clone(&stats));
                move || crate::link::sender_loop(socket, target, queue, wake, stop, stats)
            })
            .map_err(|e| format!("can't start the sender thread: {e}"))?;
        self.threads.push(thread);

        let mut packetizer = Packetizer {
            queue,
            wake,
            stats: Arc::clone(&stats),
            seq: random_u32() as u16,
            timestamp: random_u32(),
            ssrc: random_u32(),
            packet: Packet { bytes: [0; MAX_PACKET_LEN], len: 0 },
        };
        let stream = audio::open_capture(&config.device, Box::new(move |frames| packetizer.capture(frames)))
        .map_err(|e| format!("can't open the capture device: {e}"))?;
        self.streams.push(stream);
        self.send = Some(stats);
        Ok(())
    }

    fn start_receive(&mut self, config: &ReceiveConfig) -> Result<(), String> {
        let socket = crate::link::listen(config.port).map_err(|e| {
            let hint = if e.kind() == io::ErrorKind::AddrInUse {
                " (is another program already receiving on that port?)"
            } else {
                ""
            };
            format!("can't listen on UDP port {}: {e}{hint}", config.port)
        })?;

        let jitter = Arc::new(JitterBuffer::new(frames_in(config.buffer_ms)));
        let net = Arc::new(ReceiveStats::default());
        // The reader goes into the audio callback before the stream exists.
        let mut reader = jitter.reader(MAX_BLOCK as usize);

        let thread = std::thread::Builder::new()
            .name("mdrab-receive".into())
            .spawn({
                let (writer, stop, net) = (jitter.writer(), Arc::clone(&self.stop), Arc::clone(&net));
                move || crate::link::receiver_loop(socket, writer, stop, net)
            })
            .map_err(|e| format!("can't start the receiver thread: {e}"))?;
        self.threads.push(thread);

        let stream = audio::open_playback(&config.device, Box::new(move |out| reader.read(out)))
            .map_err(|e| format!("can't open the playback device: {e}"))?;
        self.streams.push(stream);
        self.receive = Some((jitter, net));
        Ok(())
    }
}

/// Milliseconds of audio to frames.
pub fn frames_in(ms: u32) -> u32 {
    ms.saturating_mul(RATE) / 1000
}

/// Frames to milliseconds, rounded.
pub fn ms_of(frames: u32) -> u32 {
    ((u64::from(frames) * 1000 + u64::from(RATE) / 2) / u64::from(RATE)) as u32
}

/// Turns captured frames into packets on the audio thread. Never waits and
/// never allocates.
struct Packetizer {
    queue: Arc<PacketQueue>,
    wake: Arc<Wakeup>,
    stats: Arc<SendStats>,
    seq: u16,
    timestamp: u32,
    ssrc: u32,
    packet: Packet,
}

impl Packetizer {
    fn capture(&mut self, frames: &[f32]) {
        crate::link::note_peak(&self.stats, frames);
        self.stats.block_frames.store((frames.len() / rtp::CHANNELS) as u32, Ordering::Relaxed);
        let per_packet = MAX_FRAMES_PER_PACKET * rtp::CHANNELS;
        for chunk in frames.chunks(per_packet) {
            let header = Header { seq: self.seq, timestamp: self.timestamp, ssrc: self.ssrc };
            // `None` means the chunk isn't whole frames, which can't happen.
            let Some(len) = rtp::encode(&mut self.packet.bytes, header, chunk) else {
                continue;
            };
            self.packet.len = len as u16;
            self.seq = self.seq.wrapping_add(1);
            self.timestamp = self.timestamp.wrapping_add((chunk.len() / rtp::CHANNELS) as u32);
            self.stats.packet_frames.store((chunk.len() / rtp::CHANNELS) as u32, Ordering::Relaxed);
            if self.queue.push(self.packet.clone()).is_err() {
                self.stats.queue_drops.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.wake.wake();
    }
}

/// Stream identifiers only need to be hard to confuse, so a seeded scramble
/// of the clock is plenty.
pub(crate) fn random_u32() -> u32 {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let now = UNIX_EPOCH.elapsed().unwrap_or_default().as_nanos() as u64;
    let mut z = now.wrapping_add(CALLS.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed));
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    (z ^ (z >> 31)) as u32
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::thread;
    use std::time::Duration;

    use super::*;

    /// The whole pipeline on one machine: capture, packets, UDP, jitter
    /// buffer, playback, all on real audio threads. It sends silence round
    /// a loopback driver, so it makes no sound and cannot feed back.
    #[test]
    #[ignore = "needs BlackHole and microphone permission"]
    fn pipeline_runs_on_real_devices() {
        let _turn = audio::TEST_DEVICE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let device = audio::list_devices()
            .unwrap()
            .into_iter()
            .find(|d| d.name.contains("BlackHole"))
            .expect("BlackHole 2ch is not installed (or coreaudiod needs a restart)");
        let port = 50_040;
        let send = SendConfig { device: device.id.clone(), host: "127.0.0.1".into(), port };
        let receive = ReceiveConfig { device: device.id.clone(), port, buffer_ms: 10 };
        let engine = Engine::start(Some(&send), Some(&receive)).unwrap();
        thread::sleep(Duration::from_millis(3000));

        let view = engine.view();
        let sent_status = view.send.unwrap();
        let (received, source, _) = view.receive.unwrap();
        eprintln!(
            "sent {} packets of {} frames, block {}; received {} from {source:?}, level {} frames, drift {} ppm, lost {}, underruns {}, block {}",
            sent_status.packets_sent, sent_status.packet_frames, sent_status.block_frames,
            received.packets_rx, received.level, received.rate_error_ppm,
            received.lost, received.underruns, received.block_frames
        );
        assert!(sent_status.packets_sent > 200);
        assert_eq!(sent_status.queue_drops, 0);
        assert_eq!(sent_status.send_errors, 0);
        assert!(received.packets_rx > 200);
        assert_eq!(received.lost, 0, "nothing should be lost on loopback");
        assert_eq!(received.underruns, 0);
        assert_eq!(received.resyncs, 1, "should have started exactly once");
        assert!(received.level > 0);
        assert!(sent_status.block_frames > 0 && received.block_frames > 0, "block sizes should be reported");
        drop(engine);
    }
}
