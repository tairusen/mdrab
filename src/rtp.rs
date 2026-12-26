//! Wire format.
//!
//! Each UDP datagram is a 12-byte RTP header (RFC 3550) followed by raw
//! audio: 48 kHz, stereo, 32-bit IEEE float, little-endian, interleaved L R.

/// Sample rate of the audio on the wire, in Hz.
pub const RATE: u32 = 48_000;
/// Number of channels on the wire.
pub const CHANNELS: usize = 2;
/// Size of the RTP header in bytes.
pub const HEADER_LEN: usize = 12;
/// Largest packet the sender produces, in frames. 128 frames is 2.7 ms and
/// keeps a datagram under the Ethernet MTU, so no IP fragmentation.
pub const MAX_FRAMES_PER_PACKET: usize = 128;
/// Largest datagram, in bytes.
pub const MAX_PACKET_LEN: usize = HEADER_LEN + MAX_FRAMES_PER_PACKET * CHANNELS * 4;
/// Bytes per frame on the wire.
const FRAME_LEN: usize = CHANNELS * 4;
/// Dynamic payload type for our float samples.
const PAYLOAD_TYPE: u8 = 96;

/// The RTP fields the receiver needs. Everything else in the header is fixed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// Counts packets, wraps around, used to detect loss.
    pub seq: u16,
    /// Counts frames since the stream started, wraps around, used to place
    /// the packet on the audio timeline.
    pub timestamp: u32,
    /// Identifies the stream. A new sender picks a new one at random.
    pub ssrc: u32,
}

/// Writes `header` and `frames` into `out`. Returns the bytes written, or
/// `None` if `out` is too small or `frames` is not a whole number of frames.
pub fn encode(out: &mut [u8], header: Header, frames: &[f32]) -> Option<usize> {
    if !frames.len().is_multiple_of(CHANNELS) || frames.is_empty() {
        return None;
    }
    let packet_len = HEADER_LEN + frames.len() * 4;
    if out.len() < packet_len {
        return None;
    }
    out[..HEADER_LEN].copy_from_slice(&[
        2 << 6, // version 2, no padding, no extension, no CSRCs
        PAYLOAD_TYPE, // no marker bit
        (header.seq >> 8) as u8,
        header.seq as u8,
        (header.timestamp >> 24) as u8,
        (header.timestamp >> 16) as u8,
        (header.timestamp >> 8) as u8,
        header.timestamp as u8,
        (header.ssrc >> 24) as u8,
        (header.ssrc >> 16) as u8,
        (header.ssrc >> 8) as u8,
        header.ssrc as u8,
    ]);
    for (bytes, sample) in out[HEADER_LEN..packet_len]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(frames)
    {
        bytes.copy_from_slice(&sample.to_le_bytes());
    }
    Some(packet_len)
}

/// Validates a received datagram and returns its header and payload.
/// Returns `None` for anything that is not one of our packets.
pub fn decode(packet: &[u8]) -> Option<(Header, &[u8])> {
    if packet.len() <= HEADER_LEN {
        return None;
    }
    let h = &packet[..HEADER_LEN];
    let version = h[0] >> 6;
    let has_extras = h[0] & 0x3f != 0 || h[1] & 0x80 != 0;
    let payload_type = h[1] & 0x7f;
    let payload_len = packet.len() - HEADER_LEN;
    if version != 2 || has_extras || payload_type != PAYLOAD_TYPE || !payload_len.is_multiple_of(FRAME_LEN) {
        return None;
    }
    let be16 = |b: &[u8]| u16::from_be_bytes([b[0], b[1]]);
    let be32 = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    Some((
        Header {
            seq: be16(&h[2..4]),
            timestamp: be32(&h[4..8]),
            ssrc: be32(&h[8..12]),
        },
        &packet[HEADER_LEN..],
    ))
}

/// Number of frames in a payload returned by [`decode`].
pub fn frame_count(payload: &[u8]) -> usize {
    payload.len() / FRAME_LEN
}

/// Reads one frame from a payload returned by [`decode`].
///
/// # Panics
///
/// Panics if `index` is out of range.
pub fn frame(payload: &[u8], index: usize) -> [f32; CHANNELS] {
    let at = index * FRAME_LEN;
    let mut out = [0.0; CHANNELS];
    for (i, sample) in out.iter_mut().enumerate() {
        let b = &payload[at + i * 4..at + i * 4 + 4];
        *sample = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn samples(frames: usize) -> Vec<f32> {
        (0..frames * CHANNELS).map(|i| i as f32 * 0.25 - 300.0).collect()
    }

    #[test]
    fn round_trips_samples_and_header() {
        let frames = samples(128);
        let header = Header {
            seq: 0xbeef,
            timestamp: 0xdead_beef,
            ssrc: 0x1234_5678,
        };
        let mut packet = [0u8; MAX_PACKET_LEN];
        let len = encode(&mut packet, header, &frames).unwrap();
        assert_eq!(len, MAX_PACKET_LEN);

        let (decoded, payload) = decode(&packet[..len]).unwrap();
        assert_eq!(decoded, header);
        assert_eq!(frame_count(payload), 128);
        for i in 0..128 {
            let f = frame(payload, i);
            assert_eq!(f[0], frames[i * 2]);
            assert_eq!(f[1], frames[i * 2 + 1]);
        }
    }

    #[test]
    fn rejects_foreign_datagrams() {
        let frames = samples(10);
        let mut packet = [0u8; MAX_PACKET_LEN];
        let len = encode(&mut packet, Header { seq: 1, timestamp: 0, ssrc: 7 }, &frames).unwrap();

        assert!(decode(&packet[..HEADER_LEN]).is_none());
        assert!(decode(&packet[..len - 1]).is_none(), "truncated frame");
        packet[0] = 1 << 6; // wrong RTP version
        assert!(decode(&packet[..len]).is_none());
        packet[0] = 2 << 6 | 0x10; // padding bit set
        assert!(decode(&packet[..len]).is_none());
        packet[0] = 2 << 6;
        packet[1] = 0x61; // another payload type
        assert!(decode(&packet[..len]).is_none());
    }

    #[test]
    fn encode_checks_its_input() {
        let mut out = [0u8; MAX_PACKET_LEN];
        let header = Header { seq: 0, timestamp: 0, ssrc: 0 };
        assert_eq!(encode(&mut out, header, &[]), None);
        assert_eq!(encode(&mut out, header, &[1.0]), None, "half a frame");
        let long = samples(MAX_FRAMES_PER_PACKET + 1);
        assert_eq!(encode(&mut out, header, &long), None, "too large");
        assert_eq!(encode(&mut out[..8], header, &samples(1)), None, "no room");
    }
}
