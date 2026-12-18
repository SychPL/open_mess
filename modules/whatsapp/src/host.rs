//! What the module uses of the outside world (spec 1): the host imports of `wit/module.wit` it
//! needs, a clock and randomness. `component.rs` implements it over the imports; the tests use
//! the fake below, which is why this trait exists at all.

/// Why a binary socket operation failed. `Blocked` and `Timeout` end the network part of the
/// call that saw them (spec 7 and 10); `Failed` is the end of that one socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetError {
    Blocked,
    Timeout,
    Failed,
}

/// `host.session-state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Online,
    Offline,
    AuthRequired,
}

pub trait Host {
    /// `websocket.open-binary`.
    fn open(&mut self, url: &str, headers: &[(&str, &str)]) -> Result<u32, NetError>;
    /// `websocket.send-binary`.
    fn send(&mut self, socket: u32, data: &[u8]) -> Result<(), NetError>;
    /// `websocket.receive-binary`: `None` when nothing came within the wait.
    fn receive(&mut self, socket: u32, wait_ms: u32) -> Result<Option<Vec<u8>>, NetError>;
    /// `websocket.close`.
    fn close(&mut self, socket: u32);
    /// `storage.get`: a missing value and a failed read look the same.
    fn storage_get(&mut self, key: &str) -> Option<Vec<u8>>;
    /// `storage.set`; false when the write failed.
    fn storage_set(&mut self, key: &str, value: &[u8]) -> bool;
    fn storage_delete(&mut self, key: &str);
    /// `secrets.get`: a missing value and a failed read look the same.
    fn secret_get(&mut self, account: &str, key: &str) -> Option<String>;
    /// `secrets.set`; false when the write failed.
    fn secret_set(&mut self, account: &str, key: &str, value: &str) -> bool;
    fn secret_delete(&mut self, account: &str, key: &str);
    /// `sign-in.show-qr`.
    fn show_qr(&mut self, text: &str);
    /// `host.set-timer`: fires once.
    fn set_timer(&mut self, id: u32, after_ms: u32);
    /// `host.session`.
    fn session(&mut self, account: &str, state: SessionState);
    /// `host.log`; only `log` and `log_why` below call it.
    fn log(&mut self, level: u8, line: &str);
    /// A clock that only goes forward, in milliseconds from any start.
    fn now_ms(&mut self) -> u64;
    fn sleep(&mut self, ms: u32);
    /// Fills `bytes` from the system's random source; false when it failed (spec 5: no fallback).
    fn random(&mut self, bytes: &mut [u8]) -> bool;
}

pub const WARN: u8 = 1;
pub const INFO: u8 = 2;

/// The module's only way to log: a fixed text and numbers (states, codes, counts), so that no
/// id, key, ref or server text can reach a log line (AGENTS.md, "Logs carry states, codes and
/// counts").
pub fn log(host: &mut impl Host, level: u8, text: &'static str, numbers: &[u64]) {
    if numbers.is_empty() {
        host.log(level, text);
    } else {
        host.log(level, &format!("{text}: {numbers:?}"));
    }
}

/// A fixed text with a second fixed text: the place and a `ProtoError`'s reason.
pub fn log_why(host: &mut impl Host, level: u8, text: &'static str, why: &'static str) {
    host.log(level, &format!("{text}: {why}"));
}

/// `N` random bytes, or `None` when the random source failed.
pub fn random<const N: usize>(host: &mut impl Host) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    host.random(&mut bytes).then_some(bytes)
}

#[cfg(test)]
pub(crate) mod fake {
    use std::collections::BTreeMap;

    use super::*;

    /// The other end of the fake host's sockets.
    pub(crate) trait Peer {
        /// A socket was opened.
        fn opened(&mut self, socket: u32);
        /// The module sent one WebSocket message.
        fn sent(&mut self, socket: u32, data: &[u8]);
        /// The next message for the module, `Ok(None)` for none now, `Err` when the peer closed.
        /// `qr` are the codes shown so far.
        fn poll(&mut self, socket: u32, now: u64, qr: &[String]) -> Result<Option<Vec<u8>>, ()>;
    }

    /// Everything the module did to the outside, in order.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum Event {
        Open(u32),
        Send(u32),
        Receive(u32),
        Close(u32),
        StorageSet(String),
        StorageDelete(String),
        SecretSet(String, String),
        SecretDelete(String, String),
        Qr,
        Timer(u32),
        Session(String, SessionState),
    }

    type Trigger = Box<dyn Fn(&[Event]) -> bool>;

    pub(crate) struct Fake<P: Peer> {
        pub peer: P,
        pub clock: u64,
        pub storage: BTreeMap<String, Vec<u8>>,
        pub secrets: BTreeMap<(String, String), String>,
        pub events: Vec<Event>,
        pub qr: Vec<String>,
        /// When each code was shown, and when each socket open began.
        pub qr_at: Vec<u64>,
        pub opened_at: Vec<u64>,
        pub logs: Vec<String>,
        /// A timer is set and has not fired.
        pub timer: bool,
        /// Reads that answer nothing, as a failed read does.
        pub storage_unreadable: bool,
        pub secrets_unreadable: bool,
        /// Writes left before the process "dies": later writes are lost and every socket
        /// operation fails.
        pub writes_left: Option<usize>,
        /// `storage.set` fails while the rest of the host works.
        pub storage_fails: bool,
        /// From when this holds every socket operation answers `net_error`, for good.
        pub net_fails_when: Option<Trigger>,
        pub net_error: NetError,
        /// What the next opens answer instead of a socket, and how long each open takes.
        pub open_errors: std::collections::VecDeque<NetError>,
        pub open_ms: u64,
        /// When the running call's budget ends: from then every socket operation answers `Timeout`.
        pub budget_until: u64,
        /// The first socket of the running sign-in: older ones answer `Blocked`.
        sign_in_from: Option<u32>,
        open: Vec<u32>,
        next_socket: u32,
        seed: u64,
    }

    impl<P: Peer> Fake<P> {
        pub(crate) fn new(peer: P) -> Self {
            Fake {
                peer,
                clock: 1_000_000,
                storage: BTreeMap::new(),
                secrets: BTreeMap::new(),
                events: Vec::new(),
                qr: Vec::new(),
                qr_at: Vec::new(),
                opened_at: Vec::new(),
                budget_until: u64::MAX,
                logs: Vec::new(),
                timer: false,
                storage_unreadable: false,
                secrets_unreadable: false,
                writes_left: None,
                storage_fails: false,
                net_fails_when: None,
                net_error: NetError::Blocked,
                open_errors: Default::default(),
                open_ms: 0,
                sign_in_from: None,
                open: Vec::new(),
                next_socket: 1,
                seed: 0x5EED,
            }
        }

        /// What the host does around a `sign-in()` call: sockets opened before it cannot be
        /// used during it, and the ones it opened are gone when it returns.
        pub(crate) fn sign_in<T>(&mut self, call: impl FnOnce(&mut Self) -> T) -> T {
            self.sign_in_from = Some(self.next_socket);
            // The 30 s of a call and the 10 minutes of a shown code.
            self.budget_until = self.clock + 630_000;
            let result = call(self);
            self.budget_until = u64::MAX;
            let from = self.sign_in_from.take().unwrap_or_default();
            self.open.retain(|socket| *socket < from);
            result
        }

        /// The daemon restarted: the module's sockets and timers are gone, its stores stay.
        pub(crate) fn restart(&mut self) {
            self.open.clear();
            self.timer = false;
        }

        fn dead(&self) -> bool {
            self.writes_left == Some(0)
        }

        fn write(&mut self) -> bool {
            match &mut self.writes_left {
                Some(0) => false,
                Some(left) => {
                    *left -= 1;
                    true
                }
                None => true,
            }
        }

        fn net(&mut self, socket: Option<u32>) -> Result<(), NetError> {
            if self.dead() {
                return Err(NetError::Failed);
            }
            if self.clock >= self.budget_until {
                return Err(NetError::Timeout);
            }
            if self.net_fails_when.as_ref().is_some_and(|when| when(&self.events)) {
                return Err(self.net_error);
            }
            match socket {
                Some(socket) if self.sign_in_from.is_some_and(|from| socket < from) => Err(NetError::Blocked),
                Some(socket) if !self.open.contains(&socket) => Err(NetError::Failed),
                _ => Ok(()),
            }
        }
    }

    impl<P: Peer> Host for Fake<P> {
        fn open(&mut self, url: &str, headers: &[(&str, &str)]) -> Result<u32, NetError> {
            assert_eq!(url, "wss://web.whatsapp.com/ws/chat");
            assert_eq!(headers, [("Origin", "https://web.whatsapp.com")]);
            assert!(self.open.len() < 4, "the host allows four sockets");
            let socket = self.next_socket;
            self.events.push(Event::Open(socket));
            self.opened_at.push(self.clock);
            self.net(None)?;
            self.clock += self.open_ms;
            if let Some(error) = self.open_errors.pop_front() {
                return Err(error);
            }
            self.next_socket += 1;
            self.open.push(socket);
            self.peer.opened(socket);
            Ok(socket)
        }

        fn send(&mut self, socket: u32, data: &[u8]) -> Result<(), NetError> {
            self.events.push(Event::Send(socket));
            self.net(Some(socket))?;
            self.peer.sent(socket, data);
            Ok(())
        }

        fn receive(&mut self, socket: u32, wait_ms: u32) -> Result<Option<Vec<u8>>, NetError> {
            self.events.push(Event::Receive(socket));
            self.net(Some(socket))?;
            match self.peer.poll(socket, self.clock, &self.qr) {
                Ok(Some(message)) => Ok(Some(message)),
                Ok(None) => {
                    self.clock += u64::from(wait_ms.min(100));
                    Ok(None)
                }
                Err(()) => {
                    self.open.retain(|open| *open != socket);
                    Err(NetError::Failed)
                }
            }
        }

        fn close(&mut self, socket: u32) {
            self.events.push(Event::Close(socket));
            if self.sign_in_from.is_none_or(|from| socket >= from) {
                self.open.retain(|open| *open != socket);
            }
        }

        fn storage_get(&mut self, key: &str) -> Option<Vec<u8>> {
            if self.storage_unreadable { None } else { self.storage.get(key).cloned() }
        }

        fn storage_set(&mut self, key: &str, value: &[u8]) -> bool {
            if self.storage_fails || !self.write() {
                return false;
            }
            self.events.push(Event::StorageSet(key.to_string()));
            self.storage.insert(key.to_string(), value.to_vec());
            true
        }

        fn storage_delete(&mut self, key: &str) {
            if self.write() {
                self.events.push(Event::StorageDelete(key.to_string()));
                self.storage.remove(key);
            }
        }

        fn secret_get(&mut self, account: &str, key: &str) -> Option<String> {
            if self.secrets_unreadable { None } else { self.secrets.get(&(account.to_string(), key.to_string())).cloned() }
        }

        fn secret_set(&mut self, account: &str, key: &str, value: &str) -> bool {
            if !self.write() {
                return false;
            }
            self.events.push(Event::SecretSet(account.to_string(), key.to_string()));
            self.secrets.insert((account.to_string(), key.to_string()), value.to_string());
            true
        }

        fn secret_delete(&mut self, account: &str, key: &str) {
            if self.write() {
                self.events.push(Event::SecretDelete(account.to_string(), key.to_string()));
                self.secrets.remove(&(account.to_string(), key.to_string()));
            }
        }

        fn show_qr(&mut self, text: &str) {
            self.events.push(Event::Qr);
            self.qr_at.push(self.clock);
            self.qr.push(text.to_string());
        }

        fn set_timer(&mut self, id: u32, after_ms: u32) {
            assert!(after_ms >= 100);
            self.events.push(Event::Timer(id));
            self.timer = true;
        }

        fn session(&mut self, account: &str, state: SessionState) {
            self.events.push(Event::Session(account.to_string(), state));
        }

        fn log(&mut self, _level: u8, line: &str) {
            self.logs.push(line.to_string());
        }

        fn now_ms(&mut self) -> u64 {
            self.clock
        }

        fn sleep(&mut self, ms: u32) {
            self.clock += u64::from(ms);
        }

        fn random(&mut self, bytes: &mut [u8]) -> bool {
            for byte in bytes {
                self.seed ^= self.seed << 13;
                self.seed ^= self.seed >> 7;
                self.seed ^= self.seed << 17;
                *byte = (self.seed >> 24) as u8;
            }
            true
        }
    }
}
