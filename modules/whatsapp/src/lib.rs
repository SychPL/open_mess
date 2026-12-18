//! The WhatsApp platform module of open_mess.
//!
//! The plain modules hold the protocol logic: no network and no clock, so they are tested
//! natively. Protocol facts: `docs/protocols/whatsapp.md`, "Web client linking and login" and
//! "Wire constants"; design: `.specs/2026-12-17-whatsapp-sign-in.md`.

pub mod adv;
pub mod cert;
pub mod frame;
pub mod identity;
pub mod node;
pub mod noise;
pub mod proto;
mod tokens;
pub mod xeddsa;

/// Why bytes could not be decoded, encoded or accepted. The text is fixed and names the place; it never
/// quotes the input, so it can be logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtoError {
    /// The input is not what the format allows: truncated, an unknown tag, a bad length.
    Malformed(&'static str),
    /// A cap of the spec was passed (a frame, a buffer, a field, a depth, a count).
    TooLarge(&'static str),
    /// A check failed: an authentication tag, a signature, an HMAC, a certificate rule, or a
    /// counter at its limit.
    Refused(&'static str),
}
