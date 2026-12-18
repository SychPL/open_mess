//! The WhatsApp platform module of open_mess.
//!
//! The plain modules hold the protocol logic, and reach the network, the clock and the stores
//! only through the `Host` trait, so they are tested natively. `component` wires them to the
//! `platform-module` world of `wit/module.wit` when built for wasm32-wasip2. Protocol facts:
//! `docs/protocols/whatsapp.md`, "Web client linking and login" and "Wire constants"; design:
//! `.specs/2026-12-17-whatsapp-sign-in.md`.

pub mod adv;
pub mod cert;
pub mod frame;
pub mod host;
pub mod identity;
pub mod manifest;
pub mod node;
pub mod noise;
pub mod pair;
pub mod proto;
pub mod session;
pub mod state;
mod tokens;
pub mod xeddsa;

// The wiring to the host: wasm only, tested in the real host (crates/open-mess-host/tests/whatsapp.rs).
#[cfg(target_arch = "wasm32")]
mod component;
// The fake WhatsApp server and the tests that need it (spec, T6 to T13).
#[cfg(test)]
mod tests;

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
