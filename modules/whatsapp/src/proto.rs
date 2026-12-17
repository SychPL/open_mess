//! A minimal protobuf writer and reader: varint and length-delimited fields only (spec 4).
//!
//! The client's encoder writes fields in ascending number and writes every value that is set,
//! `false`, `0` and `""` included, and its decoder tells an absent field from a zero (docs,
//! "Wire constants", Protobuf). So the writer never leaves a value out, the caller writes the
//! fields in ascending order, and the reader hands every field over as it stands: a decoder keeps
//! an `Option` per field.

use crate::ProtoError;

/// The longest length-delimited field the reader accepts (spec 4).
pub const MAX_FIELD: usize = 64 * 1024;
/// The deepest message nesting the reader accepts, the outermost message being 1 (spec 4).
pub const MAX_NESTING: usize = 8;

const MAX_FIELD_NUMBER: u32 = (1 << 29) - 1;

/// Writes one message. Fields come out in the order of the calls.
#[derive(Debug, Default)]
pub struct Writer(Vec<u8>);

impl Writer {
    pub fn new() -> Self {
        Self::default()
    }

    /// A varint field: integers, booleans and enums.
    pub fn varint(&mut self, field: u32, value: u64) {
        self.raw(u64::from(field) << 3);
        self.raw(value);
    }

    /// A length-delimited field: bytes, a string's UTF-8, or a finished nested message.
    pub fn bytes(&mut self, field: u32, value: &[u8]) {
        self.raw((u64::from(field) << 3) | 2);
        self.raw(value.len() as u64);
        self.0.extend_from_slice(value);
    }

    pub fn finish(self) -> Vec<u8> {
        self.0
    }

    fn raw(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.0.push(value as u8 | 0x80);
            value >>= 7;
        }
        self.0.push(value as u8);
    }
}

/// The value of one field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Value<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

/// Iterates over the fields of one message as `(number, value)`, in wire order. 64-bit and 32-bit
/// fields are skipped; a group, an unknown wire type, field number 0, a varint that does not fit
/// 64 bits, a length past the buffer and a field over `MAX_FIELD` are errors. After an error the
/// iterator ends.
#[derive(Debug, Clone)]
pub struct Reader<'a> {
    rest: &'a [u8],
    depth: usize,
}

impl<'a> Reader<'a> {
    /// A reader for an outermost message.
    pub fn new(message: &'a [u8]) -> Self {
        Reader { rest: message, depth: 1 }
    }

    /// A reader for a message that was a field of this one; refused past `MAX_NESTING`.
    pub fn nested(&self, message: &'a [u8]) -> Result<Reader<'a>, ProtoError> {
        if self.depth >= MAX_NESTING {
            return Err(ProtoError::TooLarge("protobuf nesting"));
        }
        Ok(Reader { rest: message, depth: self.depth + 1 })
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], ProtoError> {
        let (taken, rest) = self.rest.split_at_checked(len).ok_or(ProtoError::Malformed("protobuf field past the end"))?;
        self.rest = rest;
        Ok(taken)
    }

    fn varint(&mut self) -> Result<u64, ProtoError> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = self.rest.split_first().ok_or(ProtoError::Malformed("protobuf varint past the end"))?;
            self.rest = rest;
            // The tenth byte holds bit 63 only.
            if shift == 63 && byte > 1 {
                break;
            }
            value |= u64::from(byte & 0x7F) << shift;
            if byte < 0x80 {
                return Ok(value);
            }
        }
        Err(ProtoError::Malformed("protobuf varint too long"))
    }

    fn field(&mut self) -> Result<Option<(u32, Value<'a>)>, ProtoError> {
        while !self.rest.is_empty() {
            let key = self.varint()?;
            let number = u32::try_from(key >> 3).ok().filter(|n| (1..=MAX_FIELD_NUMBER).contains(n));
            let number = number.ok_or(ProtoError::Malformed("protobuf field number"))?;
            match key & 7 {
                0 => return Ok(Some((number, Value::Varint(self.varint()?)))),
                1 => self.take(8)?,
                2 => {
                    let len = usize::try_from(self.varint()?).ok().filter(|len| *len <= MAX_FIELD);
                    let len = len.ok_or(ProtoError::TooLarge("protobuf field"))?;
                    return Ok(Some((number, Value::Bytes(self.take(len)?))));
                }
                5 => self.take(4)?,
                _ => return Err(ProtoError::Malformed("protobuf wire type")),
            };
        }
        Ok(None)
    }
}

impl<'a> Iterator for Reader<'a> {
    type Item = Result<(u32, Value<'a>), ProtoError>;

    fn next(&mut self) -> Option<Self::Item> {
        let field = self.field();
        if field.is_err() {
            self.rest = &[];
        }
        field.transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(message: &[u8]) -> Result<Vec<(u32, Value<'_>)>, ProtoError> {
        Reader::new(message).collect()
    }

    #[test]
    fn known_encodings() {
        // The examples of the protobuf encoding guide: 150 in field 1, "testing" in field 2, and
        // the first message nested in field 3.
        let mut inner = Writer::new();
        inner.varint(1, 150);
        let inner = inner.finish();
        assert_eq!(inner, [0x08, 0x96, 0x01]);
        let mut w = Writer::new();
        w.bytes(2, b"testing");
        w.bytes(3, &inner);
        let bytes = w.finish();
        assert_eq!(bytes, [0x12, 0x07, b't', b'e', b's', b't', b'i', b'n', b'g', 0x1A, 0x03, 0x08, 0x96, 0x01]);
        assert_eq!(read(&bytes).unwrap(), [(2, Value::Bytes(b"testing")), (3, Value::Bytes(&inner))]);

        // Field numbers past 15 take a two-byte key (`pull` = 33), and the largest values fit.
        let mut w = Writer::new();
        w.varint(33, 1);
        w.varint(1, u64::MAX);
        w.varint(MAX_FIELD_NUMBER, 0);
        let bytes = w.finish();
        assert_eq!(bytes.get(..3).unwrap(), [0x88, 0x02, 0x01]);
        assert_eq!(read(&bytes).unwrap(), [(33, Value::Varint(1)), (1, Value::Varint(u64::MAX)), (MAX_FIELD_NUMBER, Value::Varint(0))]);
    }

    #[test]
    fn zero_and_empty_are_written_and_differ_from_absent() {
        let mut w = Writer::new();
        w.varint(3, 0);
        w.bytes(6, b"");
        let bytes = w.finish();
        assert_eq!(bytes, [0x18, 0x00, 0x32, 0x00]);
        // A decoder in the shape the messages will use: one `Option` per field.
        let (mut passive, mut manufacturer, mut pull) = (None, None, None);
        for field in Reader::new(&bytes) {
            match field.unwrap() {
                (3, Value::Varint(v)) => passive = Some(v),
                (6, Value::Bytes(b)) => manufacturer = Some(b),
                (33, Value::Varint(v)) => pull = Some(v),
                _ => {}
            }
        }
        assert_eq!((passive, manufacturer, pull), (Some(0), Some(&b""[..]), None));
        assert_eq!(read(&[]).unwrap(), []);
    }

    #[test]
    fn fixed_width_fields_are_skipped() {
        let mut bytes = vec![0x09, 1, 2, 3, 4, 5, 6, 7, 8]; // field 1, 64-bit
        bytes.extend([0x08, 0x05]); // field 1, varint 5
        bytes.extend([0x4D, 1, 2, 3, 4]); // field 9, 32-bit (`sessionId`)
        bytes.extend([0x12, 0x01, 0xAA]); // field 2, bytes
        bytes.extend([0x15, 9, 9, 9, 9]); // field 2, 32-bit, last
        assert_eq!(read(&bytes).unwrap(), [(1, Value::Varint(5)), (2, Value::Bytes(&[0xAA]))]);
    }

    #[test]
    fn malformed_input_is_refused() {
        let malformed: [&[u8]; 14] = [
            &[0x0B],                                                                   // start group
            &[0x0C],                                                                   // end group
            &[0x0E],                                                                   // wire type 6
            &[0x0F],                                                                   // wire type 7
            &[0x00, 0x00],                                                             // field number 0
            &[0x80, 0x80, 0x80, 0x80, 0x10],                                           // field number 2^29
            &[0x08],                                                                   // no value
            &[0x08, 0x80],                                                             // varint cut
            &[0x12, 0x02, 0xAA],                                                       // length past the buffer
            &[0x12],                                                                   // no length
            &[0x09, 1, 2, 3, 4, 5, 6, 7],                                              // 64-bit cut
            &[0x0D, 1, 2, 3],                                                          // 32-bit cut
            &[0x08, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x00], // 11 bytes
            &[0x08, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x02],       // bit 64
        ];
        for bytes in malformed {
            assert!(matches!(read(bytes), Err(ProtoError::Malformed(_))), "{bytes:02X?}");
        }
        // A good field before the bad one is read, then the iterator ends.
        let mut reader = Reader::new(&[0x08, 0x01, 0x0B, 0x08, 0x01]);
        assert_eq!(reader.next(), Some(Ok((1, Value::Varint(1)))));
        assert!(matches!(reader.next(), Some(Err(ProtoError::Malformed(_)))));
        assert_eq!(reader.next(), None);
    }

    #[test]
    fn caps() {
        let field = |len: usize| {
            let mut w = Writer::new();
            w.bytes(1, &vec![0; len]);
            w.finish()
        };
        assert_eq!(read(&field(MAX_FIELD)).unwrap().len(), 1);
        assert_eq!(read(&field(MAX_FIELD + 1)), Err(ProtoError::TooLarge("protobuf field")));
        // A declared length alone is refused, before anything is taken.
        assert_eq!(read(&[0x0A, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F]), Err(ProtoError::TooLarge("protobuf field")));

        let mut reader = Reader::new(&[]);
        for _ in 1..MAX_NESTING {
            reader = reader.nested(&[]).unwrap();
        }
        assert_eq!(reader.nested(&[]).unwrap_err(), ProtoError::TooLarge("protobuf nesting"));
    }

    #[test]
    fn every_prefix_and_random_input_is_decided() {
        let mut w = Writer::new();
        w.varint(1, 300);
        w.bytes(2, &[7; 200]);
        w.varint(33, 1);
        let mut bytes = w.finish();
        bytes.extend([0x4D, 1, 2, 3, 4]);
        // A prefix that ends between fields is a shorter message; any other is an error.
        let boundaries = [0, 3, 206, 209, 214];
        for cut in 0..=bytes.len() {
            assert_eq!(read(bytes.get(..cut).unwrap()).is_ok(), boundaries.contains(&cut), "cut {cut}");
        }

        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut random = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for round in 0..20_000 {
            let mut input = if round % 2 == 0 { bytes.clone() } else { (0..random() % 48).map(|_| random() as u8).collect() };
            for _ in 0..random() % 4 {
                let at = random() as usize % input.len().max(1);
                if let Some(byte) = input.get_mut(at) {
                    *byte = random() as u8;
                }
            }
            input.truncate(random() as usize % (input.len() + 1));
            let mut reader = Reader::new(&input);
            let fields = reader.by_ref().take_while(Result::is_ok).count();
            assert!(fields <= input.len() / 2);
            assert_eq!(reader.next(), None);
        }
    }
}
