//! Finding other copies of mdrab on the network.
//!
//! While the window is open, every copy answers scans on a small fixed
//! port with its name, what it is set to do, and the port it streams on.
//! A scan is one broadcast packet; the answers come back as ordinary UDP
//! replies. Nothing here runs when the window is closed.
//!
//! The one `unsafe` is the system call for the computer's name.

#![allow(clippy::doc_markdown)] // "mdrab" is a name, not an identifier.

use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::link::DEFAULT_PORT;

/// The port every copy of mdrab answers scans on. Unlike the stream port,
/// this one is fixed, so a scan knows where to ask. A firewall on either
/// computer has to let UDP through on it.
pub const DISCOVERY_PORT: u16 = 5005;

/// How long a scan waits for answers.
const SCAN_TIME: Duration = Duration::from_millis(1500);
/// How long each wait for a single packet lasts; short, so a stop is
/// noticed soon.
const READ_TIME: Duration = Duration::from_millis(250);
/// Most bytes read from one packet; the rest of an oversized one is ignored.
const MAX_PACKET: usize = 512;

/// First line of a scan packet.
const PROBE: &str = "mdrab scan 1";
/// First line of an answer.
const HERE: &str = "mdrab here 1";

/// A copy of mdrab that answered a scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instance {
    /// The computer's name, as it reports it.
    pub name: String,
    /// The address its answer came from.
    pub addr: IpAddr,
    /// The port it streams on.
    pub stream_port: u16,
    /// It is set to send audio.
    pub sends: bool,
    /// It is set to receive audio.
    pub receives: bool,
}

impl Instance {
    /// What the computer is set to do, e.g. "sends + receives".
    pub fn role_text(&self) -> String {
        match (self.sends, self.receives) {
            (true, true) => "sends + receives".into(),
            (true, false) => "sends".into(),
            (false, true) => "receives".into(),
            (false, false) => "idle".into(),
        }
    }

    /// What to put in the sending computer's To box to reach this one.
    pub fn address_text(&self) -> String {
        self.addr.to_string()
    }
}

/// Answers a scan gives about one copy of mdrab.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Announce {
    name: String,
    stream_port: u16,
    sends: bool,
    receives: bool,
}

/// The computer's name as the system reports it, or "this computer" if the
/// system call fails.
#[allow(unsafe_code)] // libc::gethostname takes a raw pointer.
fn hostname() -> String {
    let mut bytes = vec![0u8; 256];
    // SAFETY: the buffer holds any name the call can write, and on success
    // the name is null-terminated inside it.
    let asked = unsafe { libc::gethostname(bytes.as_mut_ptr().cast(), bytes.len()) };
    if asked == 0 {
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        if end > 0 {
            return String::from_utf8_lossy(&bytes[..end]).into_owned();
        }
    }
    "this computer".to_string()
}

/// Reads a scan packet; gives back the token the answer should echo.
fn parse_probe(bytes: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut lines = text.lines();
    if lines.next()? != PROBE {
        return None;
    }
    lines.next()?.parse().ok()
}

/// Writes the answer to a scan: the token back, then what this copy is.
fn answer_bytes(token: u32, announce: &Announce) -> Vec<u8> {
    // The name is the only part a user could make contain a newline.
    let name = announce.name.replace('\n', " ");
    format!("{HERE}\n{token}\n{name}\n{}\n{}\n{}\n", u8::from(announce.sends), u8::from(announce.receives), announce.stream_port)
        .into_bytes()
}

/// Reads an answer. Gives back the token it echoes and the instance it
/// describes, with the address it came from.
fn parse_answer(bytes: &[u8], from: SocketAddr) -> Option<(u32, Instance)> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut lines = text.lines();
    if lines.next()? != HERE {
        return None;
    }
    let token = lines.next()?.parse().ok()?;
    let name = lines.next()?.to_string();
    if name.is_empty() {
        return None;
    }
    // The flags are single digits; anything else is not an answer.
    let flags = (lines.next()?, lines.next()?);
    if !matches!(flags, ("0" | "1", "0" | "1")) {
        return None;
    }
    let sends = flags.0 == "1";
    let receives = flags.1 == "1";
    let stream_port = lines.next()?.parse().ok()?;
    Some((token, Instance { name, addr: from.ip(), stream_port, sends, receives }))
}

/// Answers scans for as long as it exists. Made when the window opens,
/// dropped when it closes, so nothing answers once the program is gone.
pub struct Responder {
    announce: Arc<Mutex<Announce>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Responder {
    /// Starts answering scans. If the port is taken, another copy of mdrab
    /// on this machine is answering already and this one stays quiet.
    pub fn start() -> Self {
        let announce = Arc::new(Mutex::new(Announce { name: hostname(), stream_port: DEFAULT_PORT, sends: false, receives: false }));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = thread::Builder::new()
            .name("mdrab-announce".into())
            .spawn({
                let (announce, stop) = (Arc::clone(&announce), Arc::clone(&stop));
                move || {
                    // Another copy on this machine answers already when the
                    // port is taken; then this one stays quiet.
                    if let Ok(socket) = UdpSocket::bind(("0.0.0.0", DISCOVERY_PORT)) {
                        answer_loop(&socket, &announce, &stop);
                    }
                }
            })
            .ok();
        Self { announce, stop, thread }
    }

    /// Says what to tell scanners about this copy.
    pub fn set(&self, stream_port: u16, sends: bool, receives: bool) {
        let mut announce = self.announce.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        announce.stream_port = stream_port;
        announce.sends = sends;
        announce.receives = receives;
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Serves the answering socket until told to stop. The socket is already
/// bound; a test hands one bound anywhere.
fn answer_loop(socket: &UdpSocket, announce: &Mutex<Announce>, stop: &AtomicBool) {
    if socket.set_read_timeout(Some(READ_TIME)).is_err() {
        return;
    }
    let mut buf = vec![0u8; MAX_PACKET];
    while !stop.load(Ordering::Acquire) {
        match socket.recv_from(&mut buf) {
            Ok((n, from)) => {
                let Some(token) = parse_probe(&buf[..n]) else {
                    continue;
                };
                let text = answer_bytes(token, &announce.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
                let _ = socket.send_to(&text, from);
            }
            // A quiet network, or a hiccup from an earlier send. Either way,
            // wait and look again.
            Err(ref e)
                if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::ConnectionRefused) => {}
            Err(_) => thread::sleep(READ_TIME),
        }
    }
}

/// Asks the network who is running mdrab, and waits a moment for answers.
/// The broadcast goes out of every network this computer is attached to.
pub fn scan() -> io::Result<Vec<Instance>> {
    scan_at(DISCOVERY_PORT, SCAN_TIME)
}

/// A scan aimed at one port, so a test can point it at its own answerer.
fn scan_at(port: u16, wait: Duration) -> io::Result<Vec<Instance>> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.set_broadcast(true)?;
    socket.set_read_timeout(Some(READ_TIME))?;
    // The token marks the answers that belong to this scan.
    let token = crate::engine::random_u32();
    socket.send_to(format!("{PROBE}\n{token}\n").as_bytes(), ("255.255.255.255", port))?;

    let started = Instant::now();
    let mut found = Vec::new();
    let mut buf = vec![0u8; MAX_PACKET];
    while started.elapsed() < wait {
        let Ok((n, from)) = socket.recv_from(&mut buf) else {
            continue;
        };
        let Some((answer_token, instance)) = parse_answer(&buf[..n], from) else {
            continue;
        };
        // Only answers to this scan, and each address once: a machine with
        // two networks answers twice, and both are worth having.
        if answer_token == token && !found.iter().any(|known: &Instance| known.addr == instance.addr) {
            found.push(instance);
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn probe_and_answer_round_trip() {
        let announce = Announce { name: "desktop".into(), stream_port: 5004, sends: true, receives: false };
        let bytes = answer_bytes(7, &announce);
        let (token, instance) = parse_answer(&bytes, "192.168.1.2:9999".parse().unwrap()).unwrap();
        assert_eq!(token, 7);
        assert_eq!(instance, Instance {
            name: "desktop".into(),
            addr: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2)),
            stream_port: 5004,
            sends: true,
            receives: false,
        });
    }

    #[test]
    fn junk_packets_are_ignored() {
        assert_eq!(parse_probe(b""), None);
        assert_eq!(parse_probe(b"hello\n1\n"), None);
        assert_eq!(parse_probe(b"mdrab scan 1\nnot a number\n"), None);
        assert_eq!(parse_probe(b"mdrab scan 1"), None, "missing token line");
        assert_eq!(parse_answer(b"", "127.0.0.1:1".parse().unwrap()), None);
        assert_eq!(parse_answer(b"mdrab here 1\n1\n\n1\n0\n5004\n", "127.0.0.1:1".parse().unwrap()), None, "empty name");
        assert_eq!(parse_answer(b"mdrab here 1\n1\npc\nyes\n0\n5004\n", "127.0.0.1:1".parse().unwrap()), None, "bad flag");
        assert_eq!(parse_answer(b"mdrab here 1\n1\npc\n1\n0\nnot a port\n", "127.0.0.1:1".parse().unwrap()), None, "bad port");
    }

    #[test]
    fn a_newline_in_the_name_stays_one_packet_shape() {
        let announce = Announce { name: "two\nlines".into(), stream_port: 1, sends: false, receives: false };
        let (_, instance) = parse_answer(&answer_bytes(1, &announce), "127.0.0.1:1".parse().unwrap()).unwrap();
        assert_eq!(instance.name, "two lines");
    }

    #[test]
    fn answers_a_directed_probe() {
        // The same machine doesn't hear its own broadcasts, so this points
        // a probe straight at the answering socket.
        let socket = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let port = socket.local_addr().unwrap().port();
        let announce = Arc::new(Mutex::new(Announce { name: "here".into(), stream_port: 4321, sends: false, receives: true }));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = thread::spawn({
            let (announce, stop) = (Arc::clone(&announce), Arc::clone(&stop));
            move || answer_loop(&socket, &announce, &stop)
        });

        let asker = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        asker.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        asker.send_to(b"mdrab scan 1\n42\n", ("127.0.0.1", port)).unwrap();
        let mut buf = vec![0u8; MAX_PACKET];
        let (n, _) = asker.recv_from(&mut buf).unwrap();
        let (token, instance) = parse_answer(&buf[..n], "127.0.0.1:1".parse().unwrap()).unwrap();
        assert_eq!(token, 42);
        assert_eq!((instance.name.as_str(), instance.stream_port, instance.sends, instance.receives), ("here", 4321, false, true));

        stop.store(true, Ordering::Release);
        thread.join().unwrap();
    }
}
