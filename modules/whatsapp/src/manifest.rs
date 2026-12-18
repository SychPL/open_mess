//! The module manifest (spec 1): one host, no sign-in page, no WAM, no media and no tools of its
//! own. The shared tools need no declaration: the core sends them to `call`, which answers
//! `not-supported` for each (spec 13).

pub const NAME: &str = "whatsapp";
pub const PLATFORM: &str = "whatsapp";
/// The only host the module connects to (`wss://web.whatsapp.com/ws/chat`).
pub const HOSTS: [&str; 1] = ["web.whatsapp.com"];
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
