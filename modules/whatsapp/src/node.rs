//! The binary node codec (spec 3; docs, "Node encoding" and "Wire constants", node codec tags).
//!
//! A node is a list header, the tag, attribute pairs and an optional content. The encoder writes
//! what the official client writes, byte for byte: tokens before packed strings before plain
//! bytes, and content always as bytes. The decoder takes input from the server as hostile: it
//! is total, checks every length against what is left before reading, and caps depth and counts.

use std::fmt;

use crate::ProtoError;
use crate::tokens::{DICTIONARIES, SINGLE_BYTE};

/// The deepest nesting of nodes, the outermost being 1 (spec 3).
pub const MAX_DEPTH: usize = 32;
/// The most children of one node (spec 3).
pub const MAX_CHILDREN: usize = 2048;
/// The most nodes of one frame (spec 3).
pub const MAX_NODES: usize = 16384;
/// The most attributes of one frame. Not among the spec's caps: without it a frame of one-byte
/// attributes decodes into about fifty times its size.
pub const MAX_ATTRS: usize = 16384;

const LIST_EMPTY: u8 = 0;
const DICTIONARY_0: u8 = 236;
const INTEROP_JID: u8 = 245;
const FB_JID: u8 = 246;
const AD_JID: u8 = 247;
const LIST_8: u8 = 248;
const LIST_16: u8 = 249;
const JID_PAIR: u8 = 250;
const HEX_8: u8 = 251;
const BINARY_8: u8 = 252;
const BINARY_20: u8 = 253;
const BINARY_32: u8 = 254;
const NIBBLE_8: u8 = 255;

const NIBBLE_ALPHABET: &[u8] = b"0123456789-.";
const HEX_ALPHABET: &[u8] = b"0123456789ABCDEF";

/// One stanza or a part of one. Attributes keep their wire order, which the client fixes per
/// stanza.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub tag: String,
    pub attrs: Vec<(String, Attr)>,
    pub content: Content,
}

impl Node {
    pub fn attr(&self, key: &str) -> Option<&Attr> {
        self.attrs.iter().find(|(name, _)| name == key).map(|(_, value)| value)
    }

    /// An attribute that is text, not a JID.
    pub fn text(&self, key: &str) -> Option<&str> {
        match self.attr(key)? {
            Attr::Text(text) => Some(text),
            Attr::Jid(_) => None,
        }
    }

    pub fn children(&self) -> &[Node] {
        match &self.content {
            Content::Nodes(children) => children,
            _ => &[],
        }
    }

    pub fn child(&self, tag: &str) -> Option<&Node> {
        self.children().iter().find(|child| child.tag == tag)
    }

    pub fn bytes(&self) -> Option<&[u8]> {
        match &self.content {
            Content::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }
}

/// An attribute value. Integers are decimal strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attr {
    Text(String),
    Jid(Jid),
}

/// What a node holds. Text is bytes on the wire, in both directions. Empty bytes and an empty
/// list are no content: the encoder writes neither, and the decoder gives `None` for them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    None,
    Bytes(Vec<u8>),
    Nodes(Vec<Node>),
}

/// The domain-type byte of an AD JID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Domain {
    WhatsApp,
    Lid,
    Hosted,
    HostedLid,
}

impl Domain {
    fn byte(self) -> u8 {
        match self {
            Domain::WhatsApp => 0,
            Domain::Lid => 1,
            Domain::Hosted => 128,
            Domain::HostedLid => 129,
        }
    }

    fn server(self) -> &'static str {
        match self {
            Domain::WhatsApp => "s.whatsapp.net",
            Domain::Lid => "lid",
            Domain::Hosted => "hosted",
            Domain::HostedLid => "hosted.lid",
        }
    }
}

/// An address. `Display` gives the client's string form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Jid {
    /// `user@server`, or only `server` (as in `to="s.whatsapp.net"`).
    Pair { user: Option<String>, server: String },
    /// A device: `user:device@server`, or `user@server` for device 0.
    Ad { domain: Domain, device: u8, user: String },
    /// An FB or interop JID, kept as its string form only: never an address of ours, and the
    /// encoder refuses it.
    Other(String),
}

impl fmt::Display for Jid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Jid::Pair { user: Some(user), server } => write!(f, "{user}@{server}"),
            Jid::Pair { user: None, server } => f.write_str(server),
            Jid::Ad { domain, device: 0, user } => write!(f, "{user}@{}", domain.server()),
            Jid::Ad { domain, device, user } => write!(f, "{user}:{device}@{}", domain.server()),
            Jid::Other(text) => f.write_str(text),
        }
    }
}

/// Encodes a node as the client does. Refused: nesting past `MAX_DEPTH`, more attributes or
/// children than a list header can count, and a `Jid::Other`.
pub fn encode(node: &Node) -> Result<Vec<u8>, ProtoError> {
    let mut out = Vec::new();
    write_node(&mut out, node, 1)?;
    Ok(out)
}

fn write_node(out: &mut Vec<u8>, node: &Node, depth: usize) -> Result<(), ProtoError> {
    if depth > MAX_DEPTH {
        return Err(ProtoError::TooLarge("node depth"));
    }
    let has_content = match &node.content {
        Content::None => false,
        Content::Bytes(bytes) => !bytes.is_empty(),
        Content::Nodes(children) => !children.is_empty(),
    };
    write_list(out, 1 + 2 * node.attrs.len() + usize::from(has_content))?;
    write_string(out, &node.tag)?;
    for (key, value) in &node.attrs {
        write_string(out, key)?;
        match value {
            Attr::Text(text) => write_string(out, text)?,
            Attr::Jid(jid) => write_jid(out, jid)?,
        }
    }
    match &node.content {
        Content::Bytes(bytes) if has_content => write_bytes(out, bytes)?,
        Content::Nodes(children) if has_content => {
            write_list(out, children.len())?;
            for child in children {
                write_node(out, child, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn write_list(out: &mut Vec<u8>, size: usize) -> Result<(), ProtoError> {
    if let Ok(size) = u8::try_from(size) {
        out.extend([LIST_8, size]);
    } else {
        // The client writes a longer list with no header at all; such a node is never built.
        let size = u16::try_from(size).map_err(|_| ProtoError::TooLarge("node list"))?;
        out.push(LIST_16);
        out.extend(size.to_be_bytes());
    }
    Ok(())
}

fn write_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), ProtoError> {
    let len = bytes.len();
    if len < 1 << 8 {
        out.extend([BINARY_8, len as u8]);
    } else if len < 1 << 20 {
        out.extend([BINARY_20, (len >> 16) as u8, (len >> 8) as u8, len as u8]);
    } else {
        out.push(BINARY_32);
        out.extend(u32::try_from(len).map_err(|_| ProtoError::TooLarge("node bytes"))?.to_be_bytes());
    }
    out.extend_from_slice(bytes);
    Ok(())
}

/// A tag, an attribute key or value, or a part of a JID, in the client's order: the empty
/// string, a single-byte token, a dictionary token, a packed string, plain bytes.
fn write_string(out: &mut Vec<u8>, text: &str) -> Result<(), ProtoError> {
    if text.is_empty() {
        out.extend([BINARY_8, 0]);
        return Ok(());
    }
    if write_token(out, text) || write_packed(out, NIBBLE_8, NIBBLE_ALPHABET, text) || write_packed(out, HEX_8, HEX_ALPHABET, text) {
        return Ok(());
    }
    write_bytes(out, text.as_bytes())
}

/// ponytail: a linear scan of the 1259 tokens for every string written. A session sends a stanza
/// every few seconds; a sorted static table and a binary search when sending gets busy.
fn write_token(out: &mut Vec<u8>, text: &str) -> bool {
    if let Some(index) = SINGLE_BYTE.iter().position(|token| *token == text) {
        out.push(index as u8 + 1);
        return true;
    }
    for (dictionary, tokens) in DICTIONARIES.iter().enumerate() {
        if let Some(index) = tokens.iter().position(|token| *token == text) {
            out.extend([DICTIONARY_0 + dictionary as u8, index as u8]);
            return true;
        }
    }
    false
}

/// A string under 128 bytes whose characters are all in the alphabet: two per byte, the first in
/// the high nibble, an odd tail padded with nibble 15.
fn write_packed(out: &mut Vec<u8>, tag: u8, alphabet: &[u8], text: &str) -> bool {
    if text.len() >= 128 {
        return false;
    }
    let nibbles: Option<Vec<u8>> = text.bytes().map(|c| alphabet.iter().position(|a| *a == c).map(|n| n as u8)).collect();
    let Some(nibbles) = nibbles else {
        return false;
    };
    let odd = if nibbles.len() % 2 == 1 { 0x80 } else { 0 };
    out.extend([tag, nibbles.len().div_ceil(2) as u8 | odd]);
    out.extend(nibbles.chunks(2).map(|pair| match *pair {
        [high, low] => high << 4 | low,
        [high] => high << 4 | 15,
        _ => 0,
    }));
    true
}

fn write_jid(out: &mut Vec<u8>, jid: &Jid) -> Result<(), ProtoError> {
    match jid {
        Jid::Pair { user, server } => {
            out.push(JID_PAIR);
            match user {
                Some(user) => write_string(out, user)?,
                None => out.push(LIST_EMPTY),
            }
            write_string(out, server)
        }
        Jid::Ad { domain, device, user } => {
            out.extend([AD_JID, domain.byte(), *device]);
            write_string(out, user)
        }
        Jid::Other(_) => Err(ProtoError::Malformed("a JID form that is never sent")),
    }
}

/// Decodes one node, which must be all of `bytes`. Any input gives a node or an error.
pub fn decode(bytes: &[u8]) -> Result<Node, ProtoError> {
    let mut decoder = Decoder { rest: bytes, nodes: 0, attrs: 0 };
    let node = decoder.node(1)?;
    if !decoder.rest.is_empty() {
        return Err(ProtoError::Malformed("bytes after the node"));
    }
    Ok(node)
}

/// A value that is neither a list nor a JID.
enum Scalar<'a> {
    Text(String),
    Bytes(&'a [u8]),
}

struct Decoder<'a> {
    rest: &'a [u8],
    nodes: usize,
    attrs: usize,
}

impl<'a> Decoder<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], ProtoError> {
        let (taken, rest) = self.rest.split_at_checked(len).ok_or(ProtoError::Malformed("node past the end"))?;
        self.rest = rest;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], ProtoError> {
        let (taken, rest) = self.rest.split_first_chunk().ok_or(ProtoError::Malformed("node past the end"))?;
        self.rest = rest;
        Ok(*taken)
    }

    fn byte(&mut self) -> Result<u8, ProtoError> {
        self.array().map(|[byte]| byte)
    }

    fn uint16(&mut self) -> Result<u16, ProtoError> {
        self.array().map(u16::from_be_bytes)
    }

    /// The only recursion of the decoder: a node, its child list, a node. `depth` bounds it.
    fn node(&mut self, depth: usize) -> Result<Node, ProtoError> {
        if depth > MAX_DEPTH {
            return Err(ProtoError::TooLarge("node depth"));
        }
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(ProtoError::TooLarge("node count"));
        }
        let header = self.byte()?;
        let size = self.list(header)?.ok_or(ProtoError::Malformed("node header"))?;
        let pairs = size.checked_sub(1).ok_or(ProtoError::Malformed("empty node"))? / 2;
        self.attrs += pairs;
        if self.attrs > MAX_ATTRS {
            return Err(ProtoError::TooLarge("attribute count"));
        }
        let tag = self.string()?;
        let mut attrs = Vec::new();
        for _ in 0..pairs {
            let key = self.string()?;
            attrs.push((key, self.attr()?));
        }
        let content = if size % 2 == 0 { self.content(depth)? } else { Content::None };
        Ok(Node { tag, attrs, content })
    }

    /// The size of a list whose tag was just read; `None` for any other tag.
    fn list(&mut self, tag: u8) -> Result<Option<usize>, ProtoError> {
        Ok(match tag {
            LIST_8 => Some(usize::from(self.byte()?)),
            LIST_16 => Some(usize::from(self.uint16()?)),
            _ => None,
        })
    }

    fn content(&mut self, depth: usize) -> Result<Content, ProtoError> {
        let tag = self.byte()?;
        if let Some(count) = self.list(tag)? {
            if count > MAX_CHILDREN {
                return Err(ProtoError::TooLarge("node children"));
            }
            let mut children = Vec::new();
            for _ in 0..count {
                children.push(self.node(depth + 1)?);
            }
            return Ok(if children.is_empty() { Content::None } else { Content::Nodes(children) });
        }
        // Like the client, anything else becomes bytes: a string its UTF-8, a JID its string form.
        let bytes = if tag == LIST_EMPTY {
            Vec::new()
        } else if let Some(jid) = self.jid(tag)? {
            jid.to_string().into_bytes()
        } else {
            match self.scalar(tag)? {
                Scalar::Text(text) => text.into_bytes(),
                Scalar::Bytes(bytes) => bytes.to_vec(),
            }
        };
        Ok(if bytes.is_empty() { Content::None } else { Content::Bytes(bytes) })
    }

    fn attr(&mut self) -> Result<Attr, ProtoError> {
        let tag = self.byte()?;
        Ok(match self.jid(tag)? {
            Some(jid) => Attr::Jid(jid),
            None => Attr::Text(self.string_of(tag)?),
        })
    }

    fn string(&mut self) -> Result<String, ProtoError> {
        let tag = self.byte()?;
        self.string_of(tag)
    }

    /// A string whose tag was just read: a token, a packed string, or bytes that are UTF-8.
    fn string_of(&mut self, tag: u8) -> Result<String, ProtoError> {
        match self.scalar(tag)? {
            Scalar::Text(text) => Ok(text),
            Scalar::Bytes(bytes) => Ok(std::str::from_utf8(bytes).map_err(|_| ProtoError::Malformed("node string"))?.to_string()),
        }
    }

    /// The JID whose tag was just read; `None` for any other tag. The parts of a JID are strings,
    /// never JIDs, so this does not recurse.
    fn jid(&mut self, tag: u8) -> Result<Option<Jid>, ProtoError> {
        Ok(Some(match tag {
            INTEROP_JID => {
                let user = self.string()?;
                let (device, integrator) = (self.uint16()?, self.uint16()?);
                self.string()?;
                Jid::Other(format!("{integrator}-{user}:{device}@interop"))
            }
            FB_JID => {
                let user = self.string()?;
                let device = self.uint16()?;
                self.string()?;
                Jid::Other(format!("{user}:{device}@msgr"))
            }
            AD_JID => {
                let [domain, device] = self.array()?;
                let domain = match domain {
                    0 => Domain::WhatsApp,
                    1 => Domain::Lid,
                    129 => Domain::HostedLid,
                    hosted if hosted & 0x81 == 0x80 => Domain::Hosted,
                    _ => return Err(ProtoError::Malformed("JID domain type")),
                };
                Jid::Ad { domain, device, user: self.string()? }
            }
            JID_PAIR => {
                let tag = self.byte()?;
                let user = if tag == LIST_EMPTY { None } else { Some(self.string_of(tag)?) };
                Jid::Pair { user, server: self.string()? }
            }
            _ => return Ok(None),
        }))
    }

    fn scalar(&mut self, tag: u8) -> Result<Scalar<'a>, ProtoError> {
        let token = |token: Option<&&str>| token.map(|token| Scalar::Text(token.to_string())).ok_or(ProtoError::Malformed("node token"));
        match tag {
            1..DICTIONARY_0 => token(SINGLE_BYTE.get(usize::from(tag) - 1)),
            DICTIONARY_0..=239 => {
                let index = usize::from(self.byte()?);
                token(DICTIONARIES.get(usize::from(tag - DICTIONARY_0)).and_then(|tokens| tokens.get(index)))
            }
            HEX_8 => self.packed(HEX_ALPHABET).map(Scalar::Text),
            NIBBLE_8 => self.packed(NIBBLE_ALPHABET).map(Scalar::Text),
            BINARY_8 => {
                let len = usize::from(self.byte()?);
                self.take(len).map(Scalar::Bytes)
            }
            BINARY_20 => {
                let [high, middle, low] = self.array()?;
                self.take(usize::from(high & 15) << 16 | usize::from(middle) << 8 | usize::from(low)).map(Scalar::Bytes)
            }
            BINARY_32 => {
                let len = usize::try_from(u32::from_be_bytes(self.array()?)).map_err(|_| ProtoError::Malformed("node past the end"))?;
                self.take(len).map(Scalar::Bytes)
            }
            // 0, the invalid tags 240..=244, a list or a JID where a string or bytes must be.
            _ => Err(ProtoError::Malformed("node tag")),
        }
    }

    /// A packed string: a byte with the count of bytes and, in its high bit, "the last nibble is
    /// padding". A nibble outside the alphabet reads as U+FFFD, as in the client.
    fn packed(&mut self, alphabet: &[u8]) -> Result<String, ProtoError> {
        let header = self.byte()?;
        let bytes = self.take(usize::from(header & 0x7F))?;
        let count = (2 * bytes.len()).checked_sub(usize::from(header >> 7)).ok_or(ProtoError::Malformed("packed string length"))?;
        let nibbles = bytes.iter().flat_map(|byte| [byte >> 4, byte & 15]).take(count);
        Ok(nibbles.map(|nibble| alphabet.get(usize::from(nibble)).map_or('\u{FFFD}', |c| char::from(*c))).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `s.whatsapp.net` as an address: a pair without a user.
    fn server() -> Attr {
        Attr::Jid(Jid::Pair { user: None, server: "s.whatsapp.net".into() })
    }

    fn text(value: &str) -> Attr {
        Attr::Text(value.into())
    }

    fn node(tag: &str, attrs: &[(&str, Attr)], content: Content) -> Node {
        Node { tag: tag.into(), attrs: attrs.iter().map(|(key, value)| (key.to_string(), value.clone())).collect(), content }
    }

    fn string(value: &str) -> Vec<u8> {
        let mut out = Vec::new();
        write_string(&mut out, value).unwrap();
        out
    }

    /// The stanzas the module sends (docs, "Wire constants", Stanzas), with hand-assembled bytes.
    fn stanzas() -> Vec<(Node, Vec<u8>)> {
        // "12345.6789-1" as NIBBLE_8: twelve characters, `.` is 11 and `-` is 10.
        let id = [0xFF, 0x06, 0x12, 0x34, 0x5B, 0x67, 0x89, 0xA1];
        let own = Jid::Ad { domain: Domain::Lid, device: 7, user: "123456789".into() };
        let mut out = Vec::new();

        let ping = node("iq", &[("id", text("12345.6789-1")), ("type", text("get")), ("xmlns", text("w:p")), ("to", server())], Content::None);
        out.push((ping, [&[0xF8, 0x09, 0x19, 0x08][..], &id, &[0x04, 0x29, 0x16, 0x57, 0x11, 0xFA, 0x00, 0x03]].concat()));

        let result = node("iq", &[("id", text("12345.6789-1")), ("to", server()), ("type", text("result"))], Content::None);
        out.push((result, [&[0xF8, 0x07, 0x19, 0x08][..], &id, &[0x11, 0xFA, 0x00, 0x03, 0x04, 0x14]].concat()));

        let pong = node("iq", &[("type", text("result")), ("to", server())], Content::None);
        out.push((pong, vec![0xF8, 0x05, 0x19, 0x04, 0x14, 0x11, 0xFA, 0x00, 0x03]));

        let error = node("error", &[("text", text("not-authorized")), ("code", text("401"))], Content::None);
        let refusal = node("iq", &[("id", text("12345.6789-1")), ("to", server()), ("type", text("error"))], Content::Nodes(vec![error]));
        let tail = [0x11, 0xFA, 0x00, 0x03, 0x04, 0xA8, 0xF8, 0x01, 0xF8, 0x05, 0xA8, 0x38, 0xD1, 0x70, 0x8D];
        out.push((refusal, [&[0xF8, 0x08, 0x19, 0x08][..], &id, &tail].concat()));

        let identity = node("device-identity", &[("key-index", text("12345"))], Content::Bytes(vec![0x0A, 0x00, 0xFF]));
        let sign = node("pair-device-sign", &[], Content::Nodes(vec![identity]));
        let answer = node("iq", &[("id", text("12345.6789-1")), ("to", server()), ("type", text("result"))], Content::Nodes(vec![sign]));
        let tail = [&[0x11, 0xFA, 0x00, 0x03, 0x04, 0x14, 0xF8, 0x01, 0xF8, 0x02, 0xFC, 16][..], b"pair-device-sign"].concat();
        let tail = [&tail[..], &[0xF8, 0x01, 0xF8, 0x04, 0xE6, 0x50, 0xFF, 0x83, 0x12, 0x34, 0x5F, 0xFC, 0x03, 0x0A, 0x00, 0xFF]].concat();
        out.push((answer, [&[0xF8, 0x08, 0x19, 0x08][..], &id, &tail].concat()));

        let remove = node("remove-companion-device", &[("jid", Attr::Jid(own)), ("reason", text("user_initiated"))], Content::None);
        let unpair =
            node("iq", &[("to", server()), ("type", text("set")), ("id", text("12345.6789-1")), ("xmlns", text("md"))], Content::Nodes(vec![remove]));
        let head = [&[0xF8, 0x0A, 0x19, 0x11, 0xFA, 0x00, 0x03, 0x04, 0x5A, 0x08][..], &id, &[0x16, 0xFC, 0x02, b'm', b'd', 0xF8, 0x01]].concat();
        let child =
            [&[0xF8, 0x05, 0xFC, 23][..], b"remove-companion-device", &[0x0C, 0xF7, 0x01, 0x07, 0xFF, 0x85, 0x12, 0x34, 0x56, 0x78, 0x9F]].concat();
        out.push((unpair, [&head[..], &child, &[0xEC, 0x2E, 0xFC, 14], b"user_initiated"].concat()));
        out
    }

    #[test]
    fn stanzas_are_byte_exact() {
        for (stanza, bytes) in stanzas() {
            assert_eq!(encode(&stanza).unwrap(), bytes, "{}", stanza.tag);
            assert_eq!(decode(&bytes).unwrap(), stanza, "{}", stanza.tag);
        }
    }

    #[test]
    fn token_numbers_of_the_login() {
        // The wire bytes of the strings the login uses, read from the client build together with
        // the tables: they pin `tokens.rs` and the `n - 1` rule.
        let single: [(&str, u8); 34] = [
            ("iq", 25),
            ("id", 8),
            ("type", 4),
            ("to", 17),
            ("from", 6),
            ("result", 20),
            ("set", 90),
            ("get", 41),
            ("error", 168),
            ("xmlns", 22),
            ("w:p", 87),
            ("urn:xmpp:ping", 43),
            ("s.whatsapp.net", 3),
            ("text", 56),
            ("code", 112),
            ("not-authorized", 209),
            ("401", 141),
            ("device-identity", 230),
            ("key-index", 80),
            ("device", 59),
            ("jid", 12),
            ("lid", 118),
            ("platform", 74),
            ("name", 137),
            ("success", 76),
            ("stream:error", 157),
            ("t", 26),
            ("display_name", 72),
            ("abprops", 75),
            ("location", 61),
            ("message", 19),
            ("url", 210),
            ("ack", 27),
            ("version", 84),
        ];
        for (token, byte) in single {
            assert_eq!(SINGLE_BYTE[usize::from(byte) - 1], token);
            assert_eq!(string(token), [byte], "{token}");
        }
        let dictionary: [(&str, u8, u8); 8] = [
            ("pair-device", 237, 238),
            ("ref", 237, 80),
            ("biz", 238, 84),
            ("reason", 236, 46),
            ("failure", 238, 60),
            ("conflict", 236, 14),
            ("replaced", 236, 17),
            ("companion_enc_static", 236, 230),
        ];
        for (token, tag, index) in dictionary {
            assert_eq!(DICTIONARIES[usize::from(tag) - 236][usize::from(index)], token);
            assert_eq!(string(token), [tag, index], "{token}");
        }
        for plain in ["md", "pair-success", "pair-device-sign", "client-props", "jurisdiction", "remove-companion-device", "user_initiated"] {
            assert_eq!(string(plain), [&[BINARY_8, plain.len() as u8][..], plain.as_bytes()].concat(), "{plain}");
        }
        // The ends of the tables.
        assert_eq!(string(SINGLE_BYTE[0]), [1]);
        assert_eq!(string(SINGLE_BYTE[234]), [235]);
        assert_eq!(string(DICTIONARIES[0][0]), [236, 0]);
        assert_eq!(string(DICTIONARIES[3][255]), [239, 255]);
        // No string is in two tables, so the encoder's order among them decides nothing.
        let all: Vec<&str> = SINGLE_BYTE.iter().chain(DICTIONARIES.iter().flatten()).copied().collect();
        let unique: std::collections::HashSet<&str> = all.iter().copied().collect();
        assert_eq!((all.len(), unique.len()), (1259, 1259));
    }

    #[test]
    fn string_encoding_order() {
        assert_eq!(string(""), [0xFC, 0x00]);
        // A token wins over a packed string: "0" and "401" are digits and tokens.
        assert_eq!(string("0"), [SINGLE_BYTE.iter().position(|t| *t == "0").unwrap() as u8 + 1]);
        assert_eq!(string("401"), [141]);
        // NIBBLE_8 before HEX_8.
        assert_eq!(string("123"), [0xFF, 0x82, 0x12, 0x3F]);
        assert_eq!(string("5550-10.9"), [0xFF, 0x85, 0x55, 0x50, 0xA1, 0x0B, 0x9F]);
        assert_eq!(string("C0FFEE"), [0xFB, 0x03, 0xC0, 0xFF, 0xEE]);
        assert_eq!(string("ABC"), [0xFB, 0x82, 0xAB, 0xCF]);
        assert_eq!(string("1A-"), [0xFC, 0x03, b'1', b'A', b'-']);
        assert_eq!(string("c0ffee"), [&[0xFC, 0x06][..], b"c0ffee"].concat());
        // Packed only under 128 bytes.
        let digits = "7".repeat(127);
        assert_eq!(string(&digits), [&[0xFF, 0xC0][..], &[0x77; 63], &[0x7F]].concat());
        let digits = "7".repeat(128);
        assert_eq!(string(&digits), [&[0xFC, 128][..], digits.as_bytes()].concat());
        let hex = "F".repeat(126);
        assert_eq!(string(&hex), [&[0xFB, 63][..], &[0xFF; 63]].concat());
        // Plain bytes by length.
        for (len, header) in [
            (255, vec![0xFC, 0xFF]),
            (256, vec![0xFD, 0x00, 0x01, 0x00]),
            (0xF_FFFF, vec![0xFD, 0x0F, 0xFF, 0xFF]),
            (0x10_0000, vec![0xFE, 0x00, 0x10, 0x00, 0x00]),
        ] {
            let value = "z".repeat(len);
            let bytes = string(&value);
            assert_eq!(bytes.get(..header.len()).unwrap(), header, "{len}");
            assert_eq!(bytes.len(), header.len() + len);
            // And content of that length takes the same form and comes back.
            let holder = node("iq", &[], Content::Bytes(value.into_bytes()));
            let encoded = encode(&holder).unwrap();
            assert_eq!(encoded.get(..3 + header.len()).unwrap(), [&[0xF8, 0x02, 0x19][..], &header].concat());
            assert_eq!(decode(&encoded).unwrap(), holder);
        }
    }

    #[test]
    fn content_is_always_bytes_on_send() {
        // "result" is a token and "123" packs, but as content both are plain bytes.
        assert_eq!(encode(&node("iq", &[], Content::Bytes(b"result".to_vec()))).unwrap(), [&[0xF8, 0x02, 0x19, 0xFC, 0x06][..], b"result"].concat());
        assert_eq!(encode(&node("iq", &[], Content::Bytes(b"123".to_vec()))).unwrap(), [0xF8, 0x02, 0x19, 0xFC, 0x03, b'1', b'2', b'3']);
        // Empty content and an empty child list are no content.
        for empty in [Content::None, Content::Bytes(Vec::new()), Content::Nodes(Vec::new())] {
            assert_eq!(encode(&node("iq", &[], empty)).unwrap(), [0xF8, 0x01, 0x19]);
        }
    }

    #[test]
    fn every_tag_decodes() {
        let iq = |content: &[u8]| decode(&[&[0xF8, 0x02, 0x19][..], content].concat()).map(|node| node.content);
        let attr = |value: &[u8]| decode(&[&[0xF8, 0x03, 0x19, 0x08][..], value].concat()).map(|mut node| node.attrs.remove(0).1);
        let bytes = |content: &[u8]| Ok(Content::Bytes(content.to_vec()));
        fn malformed<T>(what: &'static str) -> Result<T, ProtoError> {
            Err(ProtoError::Malformed(what))
        }

        // 0: no content; not a tag, a key or an attribute value.
        assert_eq!(iq(&[0x00]), Ok(Content::None));
        assert_eq!(attr(&[0x00]), malformed("node tag"));
        assert_eq!(decode(&[0xF8, 0x01, 0x00]), malformed("node tag"));
        assert_eq!(decode(&[0xF8, 0x03, 0x19, 0x00, 0x08]), malformed("node tag"));
        // 1..=235: single-byte tokens, as a tag, a value and content.
        assert_eq!(decode(&[0xF8, 0x01, 0x01]).unwrap().tag, "xmlstreamstart");
        assert_eq!(decode(&[0xF8, 0x01, 0xEB]).unwrap().tag, SINGLE_BYTE[234]);
        assert_eq!(attr(&[0x14]), Ok(text("result")));
        assert_eq!(iq(&[0x14]), bytes(b"result"));
        // 236..=239: dictionaries.
        assert_eq!(decode(&[0xF8, 0x01, 0xED, 0xEE]).unwrap().tag, "pair-device");
        assert_eq!(attr(&[0xEC, 0x11]), Ok(text("replaced")));
        assert_eq!(attr(&[0xEF, 0xFF]), Ok(text(DICTIONARIES[3][255])));
        assert_eq!(iq(&[0xEE, 0x54]), bytes(b"biz"));
        assert_eq!(attr(&[0xEC]), malformed("node past the end"));
        // 240..=244: invalid everywhere.
        for tag in 240..=244 {
            assert_eq!(decode(&[0xF8, 0x01, tag]), malformed("node tag"));
            assert_eq!(attr(&[tag, 0x00]), malformed("node tag"));
            assert_eq!(iq(&[tag, 0x00]), malformed("node tag"));
        }
        // 245: interop JID - user, device, integrator, server.
        let interop = [0xF5, 0xFF, 0x01, 0x55, 0x00, 0x02, 0x00, 0x09, 0xFC, 0x07, b'i', b'n', b't', b'e', b'r', b'o', b'p'];
        assert_eq!(attr(&interop), Ok(Attr::Jid(Jid::Other("9-55:2@interop".into()))));
        assert_eq!(iq(&interop), bytes(b"9-55:2@interop"));
        // 246: FB JID - user, device, server.
        let fb = [0xF6, 0xFF, 0x01, 0x55, 0x01, 0x00, 0xFC, 0x04, b'm', b's', b'g', b'r'];
        assert_eq!(attr(&fb), Ok(Attr::Jid(Jid::Other("55:256@msgr".into()))));
        // 247: AD JID - domain type, device, user.
        let ad = |domain, device| attr(&[0xF7, domain, device, 0xFF, 0x02, 0x12, 0x34]);
        let jid = |domain, device| Ok(Attr::Jid(Jid::Ad { domain, device, user: "1234".into() }));
        assert_eq!(ad(0, 0), jid(Domain::WhatsApp, 0));
        assert_eq!(ad(1, 7), jid(Domain::Lid, 7));
        assert_eq!(ad(128, 99), jid(Domain::Hosted, 99));
        assert_eq!(ad(129, 99), jid(Domain::HostedLid, 99));
        // Any even byte with bit 7 set is hosted; everything else is refused.
        assert_eq!(ad(130, 99), jid(Domain::Hosted, 99));
        assert_eq!(ad(254, 99), jid(Domain::Hosted, 99));
        for domain in [2, 3, 127, 131, 255] {
            assert_eq!(ad(domain, 0), malformed("JID domain type"));
        }
        assert_eq!(iq(&[0xF7, 0x01, 0x07, 0xFF, 0x02, 0x12, 0x34]), bytes(b"1234:7@lid"));
        assert_eq!(iq(&[0xF7, 0x00, 0x00, 0xFF, 0x02, 0x12, 0x34]), bytes(b"1234@s.whatsapp.net"));
        // 248, 249: a node header and a child list, in both sizes; never a tag or a value.
        assert_eq!(decode(&[0xF9, 0x00, 0x01, 0x19]).unwrap(), node("iq", &[], Content::None));
        let child = node("ref", &[], Content::None);
        assert_eq!(iq(&[0xF8, 0x01, 0xF8, 0x01, 0xED, 0x50]), Ok(Content::Nodes(vec![child.clone()])));
        assert_eq!(iq(&[0xF9, 0x00, 0x01, 0xF9, 0x00, 0x01, 0xED, 0x50]), Ok(Content::Nodes(vec![child])));
        assert_eq!(iq(&[0xF8, 0x00]), Ok(Content::None));
        assert_eq!(attr(&[0xF8, 0x00]), malformed("node tag"));
        assert_eq!(decode(&[0xF8, 0x01, 0xF8, 0x00]), malformed("node tag"));
        assert_eq!(decode(&[0xF8, 0x00]), malformed("empty node"));
        assert_eq!(decode(&[0xF9, 0x00, 0x00]), malformed("empty node"));
        assert_eq!(decode(&[0x19]), malformed("node header"));
        assert_eq!(decode(&[0x00]), malformed("node header"));
        // 250: JID pair - user or 0, server.
        assert_eq!(attr(&[0xFA, 0x00, 0x03]), Ok(server()));
        let pair = Jid::Pair { user: Some("1234".into()), server: "s.whatsapp.net".into() };
        assert_eq!(attr(&[0xFA, 0xFF, 0x02, 0x12, 0x34, 0x03]), Ok(Attr::Jid(pair)));
        assert_eq!(iq(&[0xFA, 0xFF, 0x02, 0x12, 0x34, 0x76]), bytes(b"1234@lid"));
        assert_eq!(iq(&[0xFA, 0x00, 0x03]), bytes(b"s.whatsapp.net"));
        // A JID inside a JID is not a string.
        assert_eq!(attr(&[0xFA, 0xFA, 0x00, 0x03, 0x03]), malformed("node tag"));
        assert_eq!(attr(&[0xFA, 0x00, 0xFA, 0x00, 0x03]), malformed("node tag"));
        assert_eq!(attr(&[0xF7, 0x00, 0x00, 0xF7, 0x00, 0x00, 0x03]), malformed("node tag"));
        // 251: HEX_8.
        assert_eq!(attr(&[0xFB, 0x03, 0xC0, 0xFF, 0xEE]), Ok(text("C0FFEE")));
        assert_eq!(attr(&[0xFB, 0x82, 0xAB, 0xCF]), Ok(text("ABC")));
        assert_eq!(attr(&[0xFB, 0x00]), Ok(text("")));
        // 252, 253, 254: bytes; a string where a string is wanted. Only the low 20 bits of the
        // 3-byte length count.
        assert_eq!(attr(&[0xFC, 0x02, b'm', b'd']), Ok(text("md")));
        assert_eq!(attr(&[0xFD, 0x00, 0x00, 0x02, b'm', b'd']), Ok(text("md")));
        assert_eq!(attr(&[0xFD, 0xF0, 0x00, 0x02, b'm', b'd']), Ok(text("md")));
        assert_eq!(attr(&[0xFE, 0x00, 0x00, 0x00, 0x02, b'm', b'd']), Ok(text("md")));
        assert_eq!(attr(&[0xFC, 0x00]), Ok(text("")));
        assert_eq!(iq(&[0xFC, 0x02, 0xFF, 0x00]), bytes(&[0xFF, 0x00]));
        assert_eq!(iq(&[0xFE, 0x00, 0x00, 0x00, 0x01, 0xFF]), bytes(&[0xFF]));
        assert_eq!(iq(&[0xFC, 0x00]), Ok(Content::None));
        assert_eq!(attr(&[0xFC, 0x02, 0xFF, 0x00]), malformed("node string"));
        assert_eq!(decode(&[0xF8, 0x01, 0xFC, 0x01, 0x80]), malformed("node string"));
        // 255: NIBBLE_8; nibbles 12..=15 read as U+FFFD, the padding nibble is not read.
        assert_eq!(attr(&[0xFF, 0x06, 0x12, 0x34, 0x5B, 0x67, 0x89, 0xA1]), Ok(text("12345.6789-1")));
        assert_eq!(attr(&[0xFF, 0x82, 0x12, 0x3F]), Ok(text("123")));
        assert_eq!(attr(&[0xFF, 0x82, 0x12, 0x30]), Ok(text("123")));
        assert_eq!(attr(&[0xFF, 0x02, 0x1C, 0xDF]), Ok(text("1\u{FFFD}\u{FFFD}\u{FFFD}")));
        // "Odd" with no byte at all has no length.
        assert_eq!(attr(&[0xFF, 0x80]), malformed("packed string length"));
        assert_eq!(attr(&[0xFB, 0x80]), malformed("packed string length"));
    }

    #[test]
    fn lengths_past_the_end() {
        let past = Err(ProtoError::Malformed("node past the end"));
        let attr = |value: &[u8]| decode(&[&[0xF8, 0x03, 0x19, 0x08][..], value].concat());
        assert_eq!(attr(&[0xFC, 0x05, b'a']), past);
        assert_eq!(attr(&[0xFD, 0x0F, 0xFF, 0xFF, b'a']), past);
        // 4 GiB declared, one byte there: refused before anything is allocated.
        assert_eq!(attr(&[0xFE, 0xFF, 0xFF, 0xFF, 0xFF, b'a']), past);
        assert_eq!(attr(&[0xFF, 0x7F, 0x12]), past);
        assert_eq!(attr(&[0xFB, 0xFF, 0x12]), past);
        assert_eq!(decode(&[0xF8, 0x02, 0x19, 0xFE, 0x7F, 0xFF, 0xFF, 0xFF]), past);
        // More attributes or children declared than there are.
        assert_eq!(decode(&[0xF8, 0xFF, 0x19, 0x08, 0x08]), past);
        assert_eq!(decode(&[0xF9, 0x7F, 0xFF, 0x19]), past);
        assert_eq!(decode(&[0xF8, 0x02, 0x19, 0xF8, 0x05, 0xF8, 0x01, 0x19]), past);
        assert_eq!(decode(&[]), past);
        // And bytes left over are refused too.
        assert_eq!(decode(&[0xF8, 0x01, 0x19, 0x00]), Err(ProtoError::Malformed("bytes after the node")));
    }

    #[test]
    fn round_trips() {
        let jids = [
            Jid::Pair { user: None, server: "s.whatsapp.net".into() },
            Jid::Pair { user: Some("15550001111".into()), server: "s.whatsapp.net".into() },
            Jid::Pair { user: Some("120363000000000000".into()), server: "g.us".into() },
            Jid::Pair { user: Some(String::new()), server: "example".into() },
            Jid::Ad { domain: Domain::WhatsApp, device: 0, user: "15550001111".into() },
            Jid::Ad { domain: Domain::Lid, device: 12, user: "100000000000001".into() },
            Jid::Ad { domain: Domain::Hosted, device: 99, user: "15550001111".into() },
            Jid::Ad { domain: Domain::HostedLid, device: 99, user: "100000000000001".into() },
        ];
        let mut attrs: Vec<(String, Attr)> = jids.into_iter().enumerate().map(|(i, jid)| (format!("jid{i}"), Attr::Jid(jid))).collect();
        for value in ["", "result", "replaced", "12345.6789-1", "0", "C0FFEE", "plain text", "za\u{17C}\u{F3}\u{142}\u{107}", &"9".repeat(300)] {
            attrs.push((format!("text{}", attrs.len()), text(value)));
        }
        let leaf = |content| Node { tag: "ref".into(), attrs: attrs.clone(), content };
        let contents =
            [Content::None, Content::Bytes(vec![0]), Content::Bytes(vec![0xFF; 255]), Content::Bytes(vec![1; 256]), Content::Bytes(vec![2; 70_000])];
        let mut children: Vec<Node> = contents.into_iter().map(leaf).collect();
        // A child list and an attribute list that need the 2-byte size.
        children.push(node("list", &[], Content::Nodes(vec![node("item", &[], Content::None); 300])));
        children.push(Node { tag: "wide".into(), attrs: (0..200).map(|i| (format!("k{i}"), text("v"))).collect(), content: Content::None });
        let root = node("iq", &[("id", text("1.2-3"))], Content::Nodes(children));
        let bytes = encode(&root).unwrap();
        assert_eq!(decode(&bytes).unwrap(), root);
        assert_eq!(encode(&decode(&bytes).unwrap()).unwrap(), bytes);
    }

    #[test]
    fn jid_string_forms() {
        let ad = |domain, device| Jid::Ad { domain, device, user: "1234".into() }.to_string();
        assert_eq!(ad(Domain::Lid, 0), "1234@lid");
        assert_eq!(ad(Domain::Lid, 7), "1234:7@lid");
        assert_eq!(ad(Domain::WhatsApp, 12), "1234:12@s.whatsapp.net");
        assert_eq!(ad(Domain::Hosted, 99), "1234:99@hosted");
        assert_eq!(ad(Domain::HostedLid, 99), "1234:99@hosted.lid");
        assert_eq!(Jid::Pair { user: Some("1234".into()), server: "g.us".into() }.to_string(), "1234@g.us");
        assert_eq!(Jid::Pair { user: None, server: "s.whatsapp.net".into() }.to_string(), "s.whatsapp.net");
    }

    /// `depth` nodes, each the only child of the one before.
    fn nested(depth: usize) -> Vec<u8> {
        let mut bytes = [0xF8, 0x02, 0x19, 0xF8, 0x01].repeat(depth - 1);
        bytes.extend([0xF8, 0x01, 0x19]);
        bytes
    }

    /// A node with `count` children without attributes.
    fn parent(count: usize) -> Vec<u8> {
        let mut bytes = vec![0xF8, 0x02, 0x19, 0xF9, (count >> 8) as u8, count as u8];
        bytes.extend([0xF8, 0x01, 0x19].repeat(count));
        bytes
    }

    #[test]
    fn decoder_caps() {
        // Depth.
        assert!(decode(&nested(MAX_DEPTH)).is_ok());
        assert_eq!(decode(&nested(MAX_DEPTH + 1)), Err(ProtoError::TooLarge("node depth")));
        assert_eq!(decode(&nested(5000)), Err(ProtoError::TooLarge("node depth")));
        // Children of one node; refused from the count, before any child is read.
        assert!(decode(&parent(MAX_CHILDREN)).is_ok());
        assert_eq!(decode(&parent(MAX_CHILDREN + 1)), Err(ProtoError::TooLarge("node children")));
        assert_eq!(decode(&[0xF8, 0x02, 0x19, 0xF9, 0xFF, 0xFF]), Err(ProtoError::TooLarge("node children")));
        // Nodes of one frame: a root, 8 parents and 16375 leaves are 16384.
        let frame = |leaves: usize| {
            let mut bytes = vec![0xF8, 0x02, 0x19, 0xF8, 0x08];
            for index in 0..8 {
                bytes.extend(parent(if index < 7 { MAX_CHILDREN } else { leaves - 7 * MAX_CHILDREN }));
            }
            bytes
        };
        assert!(decode(&frame(MAX_NODES - 9)).is_ok());
        assert_eq!(decode(&frame(MAX_NODES - 8)), Err(ProtoError::TooLarge("node count")));
        // Attributes of one frame.
        let attributes = |count: usize| {
            let mut bytes = vec![0xF9, ((1 + 2 * count) >> 8) as u8, (1 + 2 * count) as u8, 0x19];
            bytes.extend([0x08, 0x08].repeat(count));
            bytes
        };
        assert_eq!(decode(&attributes(MAX_ATTRS)).unwrap().attrs.len(), MAX_ATTRS);
        assert_eq!(decode(&attributes(MAX_ATTRS + 1)), Err(ProtoError::TooLarge("attribute count")));
        let mut spread = vec![0xF8, 0x02, 0x19, 0xF8, 0x02];
        spread.extend(attributes(MAX_ATTRS));
        spread.extend([0xF8, 0x03, 0x19, 0x08, 0x08]);
        assert_eq!(decode(&spread), Err(ProtoError::TooLarge("attribute count")));
    }

    #[test]
    fn encoder_refusals() {
        let deep = |depth: usize| (1..depth).fold(node("iq", &[], Content::None), |inner, _| node("iq", &[], Content::Nodes(vec![inner])));
        assert_eq!(encode(&deep(MAX_DEPTH)).unwrap(), nested(MAX_DEPTH));
        assert_eq!(encode(&deep(MAX_DEPTH + 1)), Err(ProtoError::TooLarge("node depth")));
        // A list header counts to 65535: 32767 attributes, 65535 children.
        let wide = |count: usize| Node { tag: "iq".into(), attrs: vec![("id".into(), text("1")); count], content: Content::None };
        assert_eq!(encode(&wide(32767)).unwrap().get(..3).unwrap(), [0xF9, 0xFF, 0xFF]);
        assert_eq!(encode(&wide(32768)), Err(ProtoError::TooLarge("node list")));
        let full = |count: usize| node("iq", &[], Content::Nodes(vec![node("iq", &[], Content::None); count]));
        assert_eq!(encode(&full(65535)).unwrap().get(..6).unwrap(), [0xF8, 0x02, 0x19, 0xF9, 0xFF, 0xFF]);
        assert_eq!(encode(&full(65536)), Err(ProtoError::TooLarge("node list")));
        // An opaque JID has no wire form here.
        let opaque = node("iq", &[("from", Attr::Jid(Jid::Other("1:2@msgr".into())))], Content::None);
        assert_eq!(encode(&opaque), Err(ProtoError::Malformed("a JID form that is never sent")));
    }

    #[test]
    fn truncated_at_every_byte() {
        let mut samples: Vec<Vec<u8>> = stanzas().into_iter().map(|(_, bytes)| bytes).collect();
        let jids = [&[0xF5, 0xFF, 0x01, 0x55, 0x00, 0x02, 0x00, 0x09, 0xFC, 0x01, b'i'][..], &[0xF6, 0xFF, 0x01, 0x55, 0x01, 0x00, 0xFC, 0x01, b'm']];
        for jid in jids {
            samples.push([&[0xF8, 0x04, 0x19, 0x06][..], jid, &[0xFE, 0x00, 0x00, 0x00, 0x02, 0xAA, 0xBB]].concat());
        }
        samples.push(vec![0xF9, 0x00, 0x04, 0xED, 0xEE, 0xEC, 0x2E, 0xFB, 0x82, 0xAB, 0xCF, 0xFD, 0x00, 0x00, 0x03, 1, 2, 3]);
        samples.push(nested(MAX_DEPTH));
        for sample in samples {
            assert!(decode(&sample).is_ok());
            for cut in 0..sample.len() {
                assert!(matches!(decode(sample.get(..cut).unwrap()), Err(ProtoError::Malformed(_))), "cut at {cut} of {sample:02X?}");
            }
        }
    }

    #[test]
    fn mutated_and_random_input_is_decided() {
        let mut state = 0x0123_4567_89AB_CDEFu64;
        let mut random = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut samples: Vec<Vec<u8>> = stanzas().into_iter().map(|(_, bytes)| bytes).collect();
        samples.push(nested(MAX_DEPTH));
        samples.push(parent(40));
        // Bytes that start values of every kind, so that random input gets past the header.
        let starts = [0x00, 0x03, 0x19, 0xEC, 0xF0, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9, 0xFA, 0xFB, 0xFC, 0xFD, 0xFE, 0xFF];
        let mut accepted = 0;
        for round in 0..60_000 {
            let mut input = match round % 3 {
                0 => Vec::new(),
                _ => samples[random() as usize % samples.len()].clone(),
            };
            if input.is_empty() {
                input.extend([0xF8, random() as u8 % 8]);
                input.extend(
                    (0..random() % 40).map(|_| if random() % 2 == 0 { starts[random() as usize % starts.len()] } else { random() as u8 % 6 }),
                );
            }
            for _ in 0..random() % 4 {
                if input.is_empty() {
                    break;
                }
                let at = random() as usize % input.len();
                match random() % 4 {
                    0 => input[at] = random() as u8,
                    1 => input[at] = starts[random() as usize % starts.len()],
                    2 => input.insert(at, starts[random() as usize % starts.len()]),
                    _ => drop(input.remove(at)),
                }
            }
            // Whatever decodes is within the caps, and what of it can be sent comes back the same.
            if let Ok(decoded) = decode(&input) {
                accepted += 1;
                if let Ok(encoded) = encode(&decoded) {
                    assert_eq!(decode(&encoded).as_ref(), Ok(&decoded), "{input:02X?}");
                }
            }
        }
        // The loop is not all rejections.
        assert!(accepted > 1000, "{accepted}");
    }
}
