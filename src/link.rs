//! Moving packets between the audio thread and the network.
//!
//! The audio thread must never wait, so it hands packets to a lock-free
//! queue and pokes the sender thread through a pipe. The sender and receiver
//! threads are ordinary blocking code. The only `unsafe` is the pipe.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::io;
use std::os::fd::{OwnedFd, FromRawFd, AsRawFd};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossbeam_queue::ArrayQueue;

use crate::jitter::Writer;
use crate::rtp::{self, MAX_PACKET_LEN};

/// UDP port a receiver listens on, unless the user picks another.
pub const DEFAULT_PORT: u16 = 5004;
/// How long the receiver waits for a datagram before checking for shutdown.
const READ_TIMEOUT: Duration = Duration::from_millis(100);
/// Datagrams larger than this are not ours and are cut off.
const RECEIVE_BUFFER: usize = 4 * MAX_PACKET_LEN;

/// A packet waiting to go out, in a fixed-size slot so the audio thread
/// never allocates.
#[derive(Clone)]
pub struct Packet {
    pub bytes: [u8; MAX_PACKET_LEN],
    pub len: u16,
}

/// Hand-off from the audio thread to the sender thread. Lock-free and
/// bounded: when full, the producer drops the packet instead of waiting.
pub type PacketQueue = ArrayQueue<Packet>;

/// Creates the queue. 64 packets is well over a hundred milliseconds of
/// headroom for the sender thread.
pub fn packet_queue() -> Arc<PacketQueue> {
    Arc::new(ArrayQueue::new(64))
}

/// A pipe the audio thread writes a byte to when it has queued a packet.
///
/// This is the old self-pipe trick: one non-blocking `write` on the audio
/// thread, one blocking `read` on the sender thread, no locks anywhere.
pub struct Wakeup {
    reader: OwnedFd,
    writer: OwnedFd,
}

const WAKE: [u8; 1] = [1];

impl Wakeup {
    pub fn new() -> io::Result<Self> {
        // SAFETY: `pipes` is a valid two-element array for `pipe` to fill.
        let mut pipes = [0; 2];
        if unsafe { libc::pipe(pipes.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `pipe` just created both descriptors.
        let (reader, writer) = unsafe { (OwnedFd::from_raw_fd(pipes[0]), OwnedFd::from_raw_fd(pipes[1])) };
        // The reader blocks, which is the point. The writer must not.
        // SAFETY: `fcntl` on a descriptor we own.
        let flags = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { reader, writer })
    }

    pub fn wake(&self) {
        // SAFETY: one byte from static storage into our own non-blocking pipe.
        let _ = unsafe { libc::write(self.writer.as_raw_fd(), WAKE.as_ptr().cast::<c_void>(), WAKE.len()) };
    }

    /// Blocks until woken, then drains the pipe so stale bytes don't cause
    /// spurious wake-ups later.
    pub fn wait(&self) {
        let mut drain = [0u8; 256];
        // SAFETY: reading into our own buffer from our own pipe.
        let _ = unsafe { libc::read(self.reader.as_raw_fd(), drain.as_mut_ptr().cast(), drain.len()) };
    }
}

/// Counters the sender thread and the audio thread report to the UI.
#[derive(Default)]
pub struct SendStats {
    pub packets_sent: AtomicU64,
    /// Send calls that failed, usually a network that went away.
    pub send_errors: AtomicU64,
    /// Packets dropped because the queue was full.
    pub queue_drops: AtomicU64,
    /// Frames per packet the capture device is producing.
    pub packet_frames: AtomicU32,
    /// Frames the capture device handed over at its last callback.
    pub block_frames: AtomicU32,
    pub peak: AtomicU32,
    /// When the last packet was sent, as milliseconds since the epoch.
    pub last_sent_ms: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SendStatus {
    pub packets_sent: u64,
    pub send_errors: u64,
    pub queue_drops: u64,
    pub packet_frames: u32,
    /// Frames the capture device handed over at its last callback.
    pub block_frames: u32,
    /// Loudest sample recently seen, as a fraction of full scale.
    pub peak: f32,
    /// Milliseconds since the last packet went out, or `None` if none has.
    pub idle_ms: Option<u64>,
}

pub fn send_status(stats: &SendStats) -> SendStatus {
    let sent = stats.packets_sent.load(Ordering::Relaxed);
    let last = stats.last_sent_ms.load(Ordering::Relaxed);
    let peak = f32::from_bits(stats.peak.load(Ordering::Relaxed));
    SendStatus {
        packets_sent: sent,
        send_errors: stats.send_errors.load(Ordering::Relaxed),
        queue_drops: stats.queue_drops.load(Ordering::Relaxed),
        packet_frames: stats.packet_frames.load(Ordering::Relaxed),
        block_frames: stats.block_frames.load(Ordering::Relaxed),
        // The peak decays so a meter shows when sound stops.
        peak: if peak.is_finite() { peak } else { 0.0 },
        idle_ms: if sent == 0 {
            None
        } else {
            Some(now_ms().saturating_sub(last))
        },
    }
}

/// Tracks the loudest sample seen, in a way the UI can reset by storing 0.
pub fn note_peak(stats: &SendStats, frames: &[f32]) {
    let peak = frames.iter().fold(0.0f32, |p, s| p.max(s.abs()));
    if !peak.is_finite() || peak == 0.0 {
        return;
    }
    stats.peak.fetch_max(peak.to_bits(), Ordering::Relaxed);
}

/// Fades the peak so the meter falls after sound stops.
pub fn decay_peak(stats: &SendStats) {
    let faded = f32::from_bits(stats.peak.load(Ordering::Relaxed)) * 0.85;
    stats.peak.store(faded.to_bits(), Ordering::Relaxed);
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Where the receiver thread says the stream is coming from.
#[derive(Default)]
pub struct ReceiveStats {
    /// The sender's address, packed as IP in the high 32 bits and port in
    /// the low 16. Unsigned on purpose: the common first octets (172, 192)
    /// set the sign bit, and a signed read of that fails.
    pub from: AtomicU64,
    pub errors: AtomicU64,
}

impl ReceiveStats {
    fn set_from(&self, addr: SocketAddr) {
        let [a, b, c, d] = match addr.ip() {
            IpAddr::V4(v4) => v4.octets(),
            IpAddr::V6(_) => [0; 4],
        };
        let packed = (u64::from(a) << 56) | (u64::from(b) << 48) | (u64::from(c) << 40) | (u64::from(d) << 32) | u64::from(addr.port());
        self.from.store(packed, Ordering::Relaxed);
    }

    pub fn source(&self) -> Option<SocketAddr> {
        let packed = self.from.load(Ordering::Relaxed);
        (packed != 0).then(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::new((packed >> 56) as u8, (packed >> 48) as u8, (packed >> 40) as u8, (packed >> 32) as u8)), (packed & 0xffff) as u16))
    }
}

/// Binds the socket a receiver listens on.
pub fn listen(port: u16) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))?;
    socket.set_read_timeout(Some(READ_TIMEOUT))?;
    Ok(socket)
}

/// Looks up where to send to. Prefers an IPv4 address.
pub fn resolve(host: &str, port: u16) -> io::Result<SocketAddr> {
    let mut first = None;
    for addr in (host, port).to_socket_addrs()? {
        if addr.is_ipv4() {
            return Ok(addr);
        }
        first = first.or(Some(addr));
    }
    first.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no address found for {host}")))
}

/// Sends queued packets until told to stop. The thread owns what it's given.
#[allow(clippy::needless_pass_by_value)]
pub fn sender_loop(
    socket: UdpSocket,
    target: SocketAddr,
    queue: Arc<PacketQueue>,
    wake: Arc<Wakeup>,
    stop: Arc<AtomicBool>,
    stats: Arc<SendStats>,
) {
    while !stop.load(Ordering::Acquire) {
        while let Some(packet) = queue.pop() {
            let bytes = &packet.bytes[..usize::from(packet.len)];
            match socket.send_to(bytes, target) {
                Ok(_) => {
                    stats.packets_sent.fetch_add(1, Ordering::Relaxed);
                    stats.last_sent_ms.store(now_ms(), Ordering::Relaxed);
                }
                Err(_) => {
                    stats.send_errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        wake.wait();
    }
}

/// Receives packets into the jitter buffer until told to stop.
#[allow(clippy::needless_pass_by_value)]
pub fn receiver_loop(socket: UdpSocket, mut writer: Writer, stop: Arc<AtomicBool>, stats: Arc<ReceiveStats>) {
    let mut buffer = [0u8; RECEIVE_BUFFER];
    while !stop.load(Ordering::Acquire) {
        match socket.recv_from(&mut buffer) {
            Ok((len, from)) => {
                if len == RECEIVE_BUFFER {
                    continue; // oversized: not one of ours
                }
                if let Some((header, payload)) = rtp::decode(&buffer[..len]) {
                    stats.set_from(from);
                    writer.push(header, payload);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {}
            Err(_) => {
                stats.errors.fetch_add(1, Ordering::Relaxed);
                // Don't spin on a persistent error.
                std::thread::sleep(READ_TIMEOUT);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn a_source_on_a_home_lan_reads_back() {
        // The first octet 172 sets the packed value's sign bit; the read
        // used to treat that as a failure and the window said "nothing yet"
        // for most real addresses.
        let stats = ReceiveStats::default();
        let addr: SocketAddr = "172.24.99.103:57578".parse().unwrap();
        stats.set_from(addr);
        assert_eq!(stats.source(), Some(addr));
    }

    #[test]
    fn no_source_yet_reads_back_as_none() {
        let stats = ReceiveStats::default();
        assert_eq!(stats.source(), None);
    }
}
