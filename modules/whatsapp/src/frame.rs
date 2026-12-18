//! Transport framing (spec 2; docs, "Transport" and "Node encoding").
//!
//! Outbound: the connection header once, then one frame per WebSocket message, a frame being a
//! 3-byte big-endian length and the payload. Inbound: frames are not aligned with WebSocket
//! messages, so every message goes into one buffer and complete frames are taken from its front.
//! A decrypted frame is a flag byte and a node.

use std::borrow::Cow;

use crate::ProtoError;

/// The connection header, `"WA"`, protocol 6 and the dictionary version: sent once, before the
/// first frame and in the same WebSocket message. It is also the handshake's prologue.
pub const HEADER: [u8; 4] = [b'W', b'A', 6, crate::tokens::DICT_VERSION];
/// The largest frame payload, in either direction (spec 2).
pub const MAX_FRAME: usize = 1024 * 1024;
/// The most that may wait in a `Reassembler` (spec 2).
pub const MAX_BUFFER: usize = 2 * 1024 * 1024;

/// The flag of a decrypted frame that says the rest is compressed.
const COMPRESSED: u8 = 0x02;

/// One frame, the content of one outbound WebSocket message.
pub fn encode(payload: &[u8]) -> Result<Vec<u8>, ProtoError> {
    framed(&[], payload)
}

/// The first outbound WebSocket message of a connection: the header and the first frame.
pub fn encode_first(payload: &[u8]) -> Result<Vec<u8>, ProtoError> {
    framed(&HEADER, payload)
}

fn framed(header: &[u8], payload: &[u8]) -> Result<Vec<u8>, ProtoError> {
    if payload.len() > MAX_FRAME {
        return Err(ProtoError::TooLarge("outbound frame"));
    }
    let len = payload.len();
    let mut out = Vec::with_capacity(header.len() + 3 + len);
    out.extend_from_slice(header);
    out.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8]);
    out.extend_from_slice(payload);
    Ok(out)
}

/// The receive buffer of one connection. Any error is final: the connection ends, and every
/// later call answers the same error.
#[derive(Debug, Default)]
pub struct Reassembler {
    buf: Vec<u8>,
    /// Where the bytes not yet handed out begin.
    start: usize,
    failed: Option<ProtoError>,
}

impl Reassembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends the payload of one WebSocket message. Take every complete frame with
    /// `next_frame` before the next push.
    pub fn push(&mut self, message: &[u8]) -> Result<(), ProtoError> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        self.buf.drain(..self.start.min(self.buf.len()));
        self.start = 0;
        if self.buf.len() + message.len() > MAX_BUFFER {
            return Err(self.fail(ProtoError::TooLarge("receive buffer")));
        }
        self.buf.extend_from_slice(message);
        Ok(())
    }

    /// The next complete frame's payload, or `None` when more bytes are needed. A frame over
    /// `MAX_FRAME` is refused as soon as its length is known.
    pub fn next_frame(&mut self) -> Result<Option<&[u8]>, ProtoError> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let Some(&[high, middle, low]) = self.buf.get(self.start..).and_then(<[u8]>::first_chunk) else {
            return Ok(None);
        };
        let len = usize::from(high) << 16 | usize::from(middle) << 8 | usize::from(low);
        if len > MAX_FRAME {
            return Err(self.fail(ProtoError::TooLarge("inbound frame")));
        }
        let begin = self.start + 3;
        let Some(frame) = self.buf.get(begin..begin + len) else {
            return Ok(None);
        };
        self.start = begin + len;
        Ok(Some(frame))
    }

    fn fail(&mut self, error: ProtoError) -> ProtoError {
        self.failed = Some(error);
        self.buf = Vec::new();
        error
    }
}

/// A decrypted outbound frame: the flag byte, always 0 (the client never compresses), and the node.
pub fn pack(node: &[u8]) -> Vec<u8> {
    [&[0][..], node].concat()
}

/// The encoded node of a decrypted inbound frame, inflated when the flag byte says so. No other
/// bit of the flag is read, as in the client.
pub fn unpack(frame: &[u8]) -> Result<Cow<'_, [u8]>, ProtoError> {
    let (&flag, rest) = frame.split_first().ok_or(ProtoError::Malformed("empty frame"))?;
    if flag & COMPRESSED == 0 {
        return Ok(Cow::Borrowed(rest));
    }
    inflate(rest).map(Cow::Owned)
}

/// Which container a compressed stream's first two bytes announce: 0 gzip, 1 zlib, 2 raw deflate.
pub fn format(first: u8, second: u8) -> u64 {
    if (first, second) == (0x1F, 0x8B) {
        0
    } else if first & 0x0F == 8 && first >> 4 <= 7 && (u16::from(first) << 8 | u16::from(second)) % 31 == 0 {
        1
    } else {
        2
    }
}

/// Inflates what the client's decompressor takes: gzip and zlib by their headers (RFC 1952 magic;
/// RFC 1950 method 8, window at most 32 KiB and the header check), anything else as raw deflate.
/// The stream must be complete and its output at most `MAX_FRAME`.
fn inflate(data: &[u8]) -> Result<Vec<u8>, ProtoError> {
    use std::io::Read;
    let cut = ProtoError::Malformed("compressed frame");
    let zlib = match *data {
        [0x1F, 0x8B, ..] => {
            // The gzip reader checks the trailer, so a cut stream is an error there.
            let mut out = Vec::new();
            flate2::read::GzDecoder::new(data).take(MAX_FRAME as u64 + 1).read_to_end(&mut out).map_err(|_| cut)?;
            return if out.len() > MAX_FRAME { Err(ProtoError::TooLarge("inflated frame")) } else { Ok(out) };
        }
        [cmf, flg, ..] => format(cmf, flg) == 1,
        _ => false,
    };
    // The zlib and deflate readers of flate2 hand out what they have when the input ends early,
    // so these two run on the decompressor itself and must reach the end of the stream.
    let mut stream = flate2::Decompress::new(zlib);
    let mut out = Vec::new();
    loop {
        out.reserve_exact(32 * 1024);
        let before = (stream.total_in(), stream.total_out());
        let input = data.get(before.0 as usize..).unwrap_or_default();
        let status = stream.decompress_vec(input, &mut out, flate2::FlushDecompress::None).map_err(|_| cut)?;
        if out.len() > MAX_FRAME {
            return Err(ProtoError::TooLarge("inflated frame"));
        }
        if status == flate2::Status::StreamEnd {
            return Ok(out);
        }
        if before == (stream.total_in(), stream.total_out()) {
            return Err(cut);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn xorshift(mut state: u64) -> impl FnMut() -> u64 {
        move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        }
    }

    /// Every frame the reassembler gives for these WebSocket messages.
    fn frames(messages: &[&[u8]]) -> Result<Vec<Vec<u8>>, ProtoError> {
        let mut reassembler = Reassembler::new();
        let mut out = Vec::new();
        for message in messages {
            reassembler.push(message)?;
            while let Some(frame) = reassembler.next_frame()? {
                out.push(frame.to_vec());
            }
        }
        Ok(out)
    }

    #[test]
    fn outbound_bytes() {
        assert_eq!(HEADER, [0x57, 0x41, 0x06, 0x03]);
        assert_eq!(encode(&[0xAA, 0xBB]).unwrap(), [0, 0, 2, 0xAA, 0xBB]);
        assert_eq!(encode_first(&[0xAA]).unwrap(), [0x57, 0x41, 0x06, 0x03, 0, 0, 1, 0xAA]);
        assert_eq!(encode(&[]).unwrap(), [0, 0, 0]);
        let long = encode(&vec![7; 0x01_02_03]).unwrap();
        assert_eq!(long.get(..3).unwrap(), [1, 2, 3]);
        assert_eq!(long.len(), 3 + 0x01_02_03);
        assert_eq!(encode(&vec![0; MAX_FRAME]).unwrap().get(..3).unwrap(), [0x10, 0, 0]);
        assert_eq!(encode(&vec![0; MAX_FRAME + 1]), Err(ProtoError::TooLarge("outbound frame")));
        assert_eq!(encode_first(&vec![0; MAX_FRAME + 1]), Err(ProtoError::TooLarge("outbound frame")));
        assert_eq!(pack(&[0xF8, 0x01, 0x19]), [0x00, 0xF8, 0x01, 0x19]);
    }

    #[test]
    fn frames_split_and_merged() {
        let payloads: [&[u8]; 4] = [b"first", b"", &[0xEE; 300], b"x"];
        let stream: Vec<u8> = payloads.iter().flat_map(|p| encode(p).unwrap()).collect();
        // All in one WebSocket message.
        assert_eq!(frames(&[&stream]).unwrap(), payloads);
        // Byte by byte.
        let bytes: Vec<&[u8]> = stream.chunks(1).collect();
        assert_eq!(frames(&bytes).unwrap(), payloads);
        // Every two-way and (coarser) three-way split.
        for first in 0..=stream.len() {
            let (a, b) = stream.split_at(first);
            assert_eq!(frames(&[a, b]).unwrap(), payloads, "split at {first}");
            for second in (0..=b.len()).step_by(7) {
                let (b, c) = b.split_at(second);
                assert_eq!(frames(&[a, b, c]).unwrap(), payloads, "split at {first} and {second}");
            }
        }
        // A cut stream gives the complete frames and then waits.
        for cut in 0..stream.len() {
            let got = frames(&[stream.get(..cut).unwrap()]).unwrap();
            assert!(got.len() < payloads.len());
            assert_eq!(got, payloads.get(..got.len()).unwrap(), "cut at {cut}");
        }
    }

    #[test]
    fn frame_cap() {
        // Exactly the cap passes.
        let stream = encode(&vec![5; MAX_FRAME]).unwrap();
        assert_eq!(frames(&[&stream]).unwrap(), [vec![5; MAX_FRAME]]);
        // One byte more is refused from its three length bytes alone, and for good.
        let mut reassembler = Reassembler::new();
        reassembler.push(&[0x10, 0x00]).unwrap();
        assert_eq!(reassembler.next_frame(), Ok(None));
        reassembler.push(&[0x01]).unwrap();
        assert_eq!(reassembler.next_frame(), Err(ProtoError::TooLarge("inbound frame")));
        assert_eq!(reassembler.next_frame(), Err(ProtoError::TooLarge("inbound frame")));
        assert_eq!(reassembler.push(&[0, 0, 0]), Err(ProtoError::TooLarge("inbound frame")));
        assert_eq!(frames(&[&[0xFF, 0xFF, 0xFF]]), Err(ProtoError::TooLarge("inbound frame")));
        // A good frame before it is still handed out.
        let mut reassembler = Reassembler::new();
        reassembler.push(&[0, 0, 1, 9, 0xFF, 0xFF, 0xFF]).unwrap();
        assert_eq!(reassembler.next_frame(), Ok(Some(&[9][..])));
        assert!(reassembler.next_frame().is_err());
    }

    #[test]
    fn buffer_cap() {
        // A second frame of the largest size on top of one that was not taken passes the cap.
        let frame = encode(&vec![1; MAX_FRAME]).unwrap();
        let mut reassembler = Reassembler::new();
        reassembler.push(&frame).unwrap();
        assert_eq!(reassembler.push(&frame), Err(ProtoError::TooLarge("receive buffer")));
        assert_eq!(reassembler.next_frame(), Err(ProtoError::TooLarge("receive buffer")));
        // Exactly the cap in one message passes, one byte more does not.
        let mut reassembler = Reassembler::new();
        assert_eq!(reassembler.push(&vec![0; MAX_BUFFER]), Ok(()));
        let mut reassembler = Reassembler::new();
        assert_eq!(reassembler.push(&vec![0; MAX_BUFFER + 1]), Err(ProtoError::TooLarge("receive buffer")));
        // Frames that were taken no longer count.
        let mut reassembler = Reassembler::new();
        for _ in 0..5 {
            reassembler.push(&frame).unwrap();
            assert_eq!(reassembler.next_frame().unwrap().map(<[u8]>::len), Some(MAX_FRAME));
            assert_eq!(reassembler.next_frame(), Ok(None));
        }
        // A buffer full of empty frames is drained in one pass.
        let mut reassembler = Reassembler::new();
        reassembler.push(&vec![0; MAX_BUFFER - 2]).unwrap();
        let mut count = 0;
        while reassembler.next_frame().unwrap().is_some() {
            count += 1;
        }
        assert_eq!(count, (MAX_BUFFER - 2) / 3);
    }

    fn deflated(data: &[u8], format: u8) -> Vec<u8> {
        let level = flate2::Compression::fast();
        match format {
            0 => {
                let mut e = flate2::write::ZlibEncoder::new(Vec::new(), level);
                e.write_all(data).unwrap();
                e.finish().unwrap()
            }
            1 => {
                let mut e = flate2::write::GzEncoder::new(Vec::new(), level);
                e.write_all(data).unwrap();
                e.finish().unwrap()
            }
            _ => {
                let mut e = flate2::write::DeflateEncoder::new(Vec::new(), level);
                e.write_all(data).unwrap();
                e.finish().unwrap()
            }
        }
    }

    fn flagged(flag: u8, body: &[u8]) -> Vec<u8> {
        [&[flag][..], body].concat()
    }

    #[test]
    fn flag_byte() {
        assert_eq!(unpack(&[]), Err(ProtoError::Malformed("empty frame")));
        assert_eq!(unpack(&[0]).unwrap(), Cow::Borrowed(&[][..]));
        assert_eq!(unpack(&[0, 0xF8, 0x01, 0x19]).unwrap(), Cow::Borrowed(&[0xF8, 0x01, 0x19][..]));
        // Only the mask 0x02 is read.
        assert_eq!(unpack(&[0xFD, 1, 2]).unwrap(), Cow::Borrowed(&[1, 2][..]));
        let node: Vec<u8> = (0..2000u32).map(|i| (i % 7) as u8).collect();
        for flag in [0x02, 0x03, 0xFF] {
            assert_eq!(unpack(&flagged(flag, &deflated(&node, 0))).unwrap(), node.as_slice());
        }
        assert_eq!(unpack(&pack(&node)).unwrap(), node.as_slice());
    }

    #[test]
    fn names_the_container_the_way_the_decoder_picks_it() {
        let node = vec![7u8; 300];
        // `deflated` numbers zlib 0 and gzip 1; `format` numbers gzip 0 and zlib 1.
        for (made, named) in [(0, 1), (1, 0), (2, 2)] {
            let body = deflated(&node, made);
            assert_eq!(format(body[0], body[1]), named);
        }
        // A raw deflate stream may begin with a byte whose low nibble is 8: the header check tells.
        assert_eq!(format(0x08, 0x06), 2);
        assert_eq!(format(0x78, 0x9C), 1);
        assert_eq!(format(0x88, 0x1C), 2, "a window over 32 KiB is not zlib");
    }

    #[test]
    fn inflates_zlib_gzip_and_raw_deflate() {
        let mut random = xorshift(7);
        let node: Vec<u8> = (0..5000).map(|i| if i % 3 == 0 { random() as u8 } else { 0x41 }).collect();
        for format in 0..3 {
            let body = deflated(&node, format);
            assert_eq!(unpack(&flagged(2, &body)).unwrap(), node.as_slice(), "format {format}");
            assert_eq!(unpack(&flagged(2, &deflated(&[], format))).unwrap(), &[0u8; 0][..], "format {format}");
            // A stream cut anywhere is an error, never a shorter node.
            for cut in 0..body.len() {
                let frame = flagged(2, body.get(..cut).unwrap());
                assert_eq!(unpack(&frame), Err(ProtoError::Malformed("compressed frame")), "format {format} cut at {cut}");
            }
            // A damaged stream is an error or other bytes, never a panic.
            for _ in 0..300 {
                let mut damaged = body.clone();
                let at = random() as usize % damaged.len();
                *damaged.get_mut(at).unwrap() ^= 1 << (random() % 8);
                let _ = unpack(&flagged(2, &damaged));
            }
        }
        assert_eq!(unpack(&[2]), Err(ProtoError::Malformed("compressed frame")));
        assert_eq!(unpack(&[2, 0xFF, 0xFF, 0xFF]), Err(ProtoError::Malformed("compressed frame")));
    }

    #[test]
    fn inflated_size_cap() {
        for format in 0..3 {
            let most = deflated(&vec![0; MAX_FRAME], format);
            assert_eq!(unpack(&flagged(2, &most)).unwrap().len(), MAX_FRAME, "format {format}");
            let over = deflated(&vec![0; MAX_FRAME + 1], format);
            assert_eq!(unpack(&flagged(2, &over)), Err(ProtoError::TooLarge("inflated frame")), "format {format}");
            // A few KiB that would inflate to 64 MiB stop at the cap.
            let bomb = deflated(&vec![0; 64 * MAX_FRAME], format);
            assert!(bomb.len() < MAX_FRAME);
            assert_eq!(unpack(&flagged(2, &bomb)), Err(ProtoError::TooLarge("inflated frame")), "format {format}");
        }
    }

    #[test]
    fn random_streams() {
        let mut random = xorshift(0x2545_F491_4F6C_DD1D);
        for _ in 0..300 {
            // Valid frames in random pieces come out unchanged.
            let payloads: Vec<Vec<u8>> = (0..random() % 8).map(|_| (0..random() % 400).map(|_| random() as u8).collect()).collect();
            let stream: Vec<u8> = payloads.iter().flat_map(|p| encode(p).unwrap()).collect();
            let mut pieces = Vec::new();
            let mut rest = stream.as_slice();
            while !rest.is_empty() {
                let (piece, after) = rest.split_at(1 + random() as usize % rest.len().min(500));
                pieces.push(piece);
                rest = after;
            }
            assert_eq!(frames(&pieces).unwrap(), payloads);
        }
        for _ in 0..3000 {
            // Random bytes give frames no longer than the input, or an error.
            let mut reassembler = Reassembler::new();
            let mut pushed = 0;
            let mut taken = 0;
            for _ in 0..random() % 6 {
                let message: Vec<u8> = (0..random() % 64).map(|i| if i < 2 { 0 } else { random() as u8 }).collect();
                pushed += message.len();
                if reassembler.push(&message).is_err() {
                    break;
                }
                while let Ok(Some(frame)) = reassembler.next_frame() {
                    taken += 3 + frame.len();
                }
            }
            assert!(taken <= pushed);
            // And as a decrypted frame they are decided too.
            let frame: Vec<u8> = (0..random() % 64).map(|_| random() as u8).collect();
            let _ = unpack(&frame);
        }
    }
}
