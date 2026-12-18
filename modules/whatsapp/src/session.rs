//! Connections, login, the session and its timer, sign-out and owed removals (spec 10 to 13).
//!
//! A connection advances only by polling, so the same state machine is driven from inside a call
//! (`restore`, `sign-in`, `sign-out`) and from timer ticks. `Outbound` is every stanza the module
//! can send (spec 11): there is no way to build another one.

use crate::host::{self, Host, INFO, NetError, SessionState, WARN};
use crate::identity::{self, Login as Identity};
use crate::node::{self, Attr, Content, Domain, Jid, Node};
use crate::noise::{Handshake, Transport};
use crate::state::{self, Device, DeviceId, Registry};
use crate::xeddsa::KeyPair;
use crate::{ProtoError, frame};

const URL: &str = "wss://web.whatsapp.com/ws/chat";
const ORIGIN: (&str, &str) = ("Origin", "https://web.whatsapp.com");
const SERVER: &str = "s.whatsapp.net";

/// The session timer, the module's only one.
pub const TIMER: u32 = 1;
const TICK_MS: u32 = 1000;
/// A tick's receive: at most this many WebSocket messages, or this long.
const TICK_MESSAGES: usize = 32;
const TICK_RECEIVE_MS: u64 = 200;
/// From just before the open to `<success>`.
pub(crate) const LOGIN_MS: u64 = 20_000;
/// The phone-number retry is made in the same attempt only with this much of it left: an open
/// can take the host's 10 s.
const RETRY_ROOM_MS: u64 = 12_000;
const REMOVAL_ANSWER_MS: u64 = 3_000;
const SIGN_OUT_MS: u64 = 20_000;
/// An open is begun in `sign-out` only with this much of its time left.
const OPEN_MS: u64 = 10_000;
const PING_MS: u64 = 15_000;
const DEAD_MS: u64 = 20_000;
/// The longest backoff step, and the wait after a temporary ban.
const BAN_MS: u64 = 900_000;
const OWED_RETRY_MS: u64 = 60_000;
/// Temporary bans in a row after which an owed device is given up: a day.
const MAX_BANS: u32 = 96;
/// The client's reconnect backoff, in seconds.
const BACKOFF: [u64; 16] = [1, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89, 144, 233, 377, 610, 900];

const NOT_SUPPORTED: &str = "WhatsApp messages are not supported yet";
const NO_STATE: &str = "this WhatsApp account has to be linked again";
const REMOVED: &str = "the device was removed from the WhatsApp account; link it again";
const OFFLINE: &str = "WhatsApp cannot be reached now";
const STOPPED: &str = "WhatsApp refused this version of open_mess or the session was replaced; restart open_mess or update it";

/// What an export answers when it fails: the variant of `module-error` and a fixed text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    AuthRequired(&'static str),
    Incompatible(&'static str),
    Platform(&'static str),
    NotSupported(&'static str),
}

/// `call`, `get-attachment` and `describe-target`, for every tool (spec 13).
pub fn not_supported() -> Failure {
    Failure::NotSupported(NOT_SUPPORTED)
}

/// Why a connection is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lost {
    /// A `blocked` or `timeout` from the host: no more socket I/O in this call.
    Halt,
    /// The connection ended, failed, went silent or ran out of time.
    Gone,
    /// The server sent what the module refuses: a failed certificate check, a damaged frame.
    Refused,
}

impl From<NetError> for Lost {
    fn from(error: NetError) -> Self {
        match error {
            NetError::Blocked | NetError::Timeout => Lost::Halt,
            NetError::Failed => Lost::Gone,
        }
    }
}

impl From<ProtoError> for Lost {
    fn from(_: ProtoError) -> Self {
        Lost::Refused
    }
}

/// Every stanza the module sends (spec 11), attributes in the client's order (docs, "Wire
/// constants", Stanzas).
pub(crate) enum Outbound<'a> {
    /// The answer to `pair-device`.
    Result { id: &'a str },
    /// The answer to a server ping: no `id`.
    Pong { to: Jid },
    /// The answer to `pair-success`.
    PairDeviceSign { id: &'a str, key_index: u32, identity: &'a [u8] },
    /// The answer to a `pair-success` whose HMAC or account signature is wrong.
    NotAuthorized { id: &'a str },
    /// The client ping.
    Ping { id: &'a str },
    /// Removes the device itself from the account.
    Remove { id: &'a str, device: DeviceId },
}

fn text(value: &str) -> Attr {
    Attr::Text(value.to_string())
}

fn server() -> Attr {
    Attr::Jid(Jid::Pair { user: None, server: SERVER.to_string() })
}

fn element(tag: &str, attrs: Vec<(&str, Attr)>, content: Content) -> Node {
    Node { tag: tag.to_string(), attrs: attrs.into_iter().map(|(key, value)| (key.to_string(), value)).collect(), content }
}

impl Outbound<'_> {
    fn node(self) -> Node {
        let iq = |attrs, children: Vec<Node>| element("iq", attrs, Content::Nodes(children));
        match self {
            Outbound::Result { id } => iq(vec![("id", text(id)), ("to", server()), ("type", text("result"))], vec![]),
            Outbound::Pong { to } => iq(vec![("type", text("result")), ("to", Attr::Jid(to))], vec![]),
            Outbound::PairDeviceSign { id, key_index, identity } => {
                let identity = element("device-identity", vec![("key-index", text(&key_index.to_string()))], Content::Bytes(identity.to_vec()));
                let sign = element("pair-device-sign", vec![], Content::Nodes(vec![identity]));
                iq(vec![("id", text(id)), ("to", server()), ("type", text("result"))], vec![sign])
            }
            Outbound::NotAuthorized { id } => {
                let error = element("error", vec![("text", text("not-authorized")), ("code", text("401"))], Content::None);
                iq(vec![("id", text(id)), ("to", server()), ("type", text("error"))], vec![error])
            }
            Outbound::Ping { id } => iq(vec![("id", text(id)), ("type", text("get")), ("xmlns", text("w:p")), ("to", server())], vec![]),
            Outbound::Remove { id, device: (user, device) } => {
                let jid = Attr::Jid(Jid::Ad { domain: Domain::Lid, device, user: user.to_string() });
                let remove = element("remove-companion-device", vec![("jid", jid), ("reason", text("user_initiated"))], Content::None);
                iq(vec![("to", server()), ("type", text("set")), ("id", text(id)), ("xmlns", text("md"))], vec![remove])
            }
        }
    }
}

/// The inbound stanzas that are counted and dropped (spec 10); the last two places count the
/// other tags and the `iq`s.
const DROPPED: [&str; 7] = ["message", "receipt", "notification", "call", "presence", "chatstate", "ib"];

/// What a connection keeps until the `ServerHello` arrives.
struct Hello {
    handshake: Handshake,
    root: [u8; 32],
    static_key: KeyPair,
    payload: Vec<u8>,
}

enum Stage {
    /// The `ClientHello` is out; the `ServerHello` is awaited.
    Hello(Box<Hello>),
    Open(Box<Transport>),
    Ended,
}

/// What one poll of a connection brought.
pub(crate) enum Polled {
    /// Nothing arrived within the wait.
    Idle,
    /// A message arrived and was dealt with.
    Busy,
    Stanza(Node),
}

/// One connection: the socket, the handshake or the ciphers, and the keepalive.
pub(crate) struct Conn {
    socket: u32,
    stage: Stage,
    buffer: frame::Reassembler,
    /// The two random numbers of this connection's stanza ids, and their counter.
    ids: (u16, u16, u32),
    ping_at: u64,
    /// When the request that is still unanswered was sent.
    asked_at: Option<u64>,
    dropped: [u64; 9],
    /// Compressed frames logged so far.
    packed: u8,
}

/// Logs where the server's bytes were refused: the stage and the error's fixed text.
fn refused(host: &mut impl Host, stage: &'static str, error: ProtoError) -> Lost {
    let (ProtoError::Malformed(why) | ProtoError::TooLarge(why) | ProtoError::Refused(why)) = error;
    host::log_why(host, WARN, stage, why);
    Lost::Refused
}

impl Conn {
    /// Opens the socket and sends the `ClientHello`. `payload` is the `ClientPayload` that
    /// goes out once the server's certificate chain has verified under `root`.
    pub(crate) fn open(host: &mut impl Host, root: &[u8; 32], static_key: &KeyPair, payload: Vec<u8>) -> Result<Conn, Lost> {
        let (ephemeral, [a, b, c, d]) = host::random::<32>(host).zip(host::random::<4>(host)).ok_or(Lost::Gone)?;
        let (handshake, hello) = Handshake::start(KeyPair::new(ephemeral));
        let first = frame::encode_first(&hello)?;
        let socket = match host.open(URL, &[ORIGIN]) {
            Ok(socket) => socket,
            Err(error) => {
                host::log(host, WARN, "socket not opened; kind", &[error as u64]);
                return Err(error.into());
            }
        };
        let stage = Stage::Hello(Box::new(Hello { handshake, root: *root, static_key: static_key.clone(), payload }));
        let ids = (u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d]), 0);
        let mut conn = Conn { socket, stage, buffer: frame::Reassembler::new(), ids, ping_at: 0, asked_at: None, dropped: [0; 9], packed: 0 };
        conn.heard(host);
        match host.send(socket, &first) {
            Ok(()) => Ok(conn),
            Err(error) => {
                conn.close(host);
                Err(error.into())
            }
        }
    }

    pub(crate) fn socket(&self) -> u32 {
        self.socket
    }

    pub(crate) fn close(self, host: &mut impl Host) {
        host.close(self.socket);
        if self.dropped.iter().any(|count| *count > 0) {
            host::log(host, INFO, "connection closed; inbound stanzas dropped by kind", &self.dropped);
        }
    }

    /// Something arrived: no request is outstanding, and the next ping is 15 to 30 s away.
    fn heard(&mut self, host: &mut impl Host) {
        let jitter = host::random::<2>(host).map_or(0, |bytes| u64::from(u16::from_be_bytes(bytes)) * PING_MS / 65536);
        self.asked_at = None;
        self.ping_at = host.now_ms() + PING_MS + jitter;
    }

    pub(crate) fn next_id(&mut self) -> String {
        self.ids.2 += 1;
        format!("{}.{}-{}", self.ids.0, self.ids.1, self.ids.2)
    }

    /// The only way a stanza leaves the module.
    pub(crate) fn send(&mut self, host: &mut impl Host, stanza: Outbound) -> Result<(), Lost> {
        let Stage::Open(transport) = &mut self.stage else {
            return Err(Lost::Gone);
        };
        let sealed = transport.send.encrypt(&frame::pack(&node::encode(&stanza.node())?))?;
        Ok(host.send(self.socket, &frame::encode(&sealed)?)?)
    }

    /// Sends the client ping when it is due, and tells a socket that went silent after a request
    /// (spec 10, Keepalive).
    pub(crate) fn keepalive(&mut self, host: &mut impl Host) -> Result<(), Lost> {
        let now = host.now_ms();
        match self.asked_at {
            Some(asked) if now.saturating_sub(asked) >= DEAD_MS => {
                host::log(host, INFO, "no answer to the ping", &[]);
                Err(Lost::Gone)
            }
            None if now >= self.ping_at && matches!(self.stage, Stage::Open(_)) => {
                let id = self.next_id();
                self.send(host, Outbound::Ping { id: &id })?;
                self.asked_at = Some(now);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// The next stanza for the caller: one that is already buffered, or after one receive of at
    /// most `wait_ms`. The handshake, server pings and the stanzas the module drops are dealt
    /// with here.
    pub(crate) fn poll(&mut self, host: &mut impl Host, wait_ms: u32) -> Result<Polled, Lost> {
        if let Some(node) = self.buffered(host)? {
            return Ok(Polled::Stanza(node));
        }
        let Some(message) = host.receive(self.socket, wait_ms)? else {
            return Ok(Polled::Idle);
        };
        self.heard(host);
        self.buffer.push(&message)?;
        Ok(self.buffered(host)?.map_or(Polled::Busy, Polled::Stanza))
    }

    fn buffered(&mut self, host: &mut impl Host) -> Result<Option<Node>, Lost> {
        loop {
            let Some(frame) = self.buffer.next_frame()?.map(<[u8]>::to_vec) else {
                return Ok(None);
            };
            match std::mem::replace(&mut self.stage, Stage::Ended) {
                Stage::Hello(hello) => {
                    let verified = hello.handshake.server_hello(&frame, &hello.root).map_err(|error| refused(host, "server hello refused", error))?;
                    let (finish, transport) =
                        verified.finish(&hello.static_key, &hello.payload).map_err(|error| refused(host, "handshake not finished", error))?;
                    host.send(self.socket, &frame::encode(&finish)?)?;
                    host::log(host, INFO, "handshake finished; server hello bytes", &[frame.len() as u64]);
                    self.stage = Stage::Open(Box::new(transport));
                }
                Stage::Open(mut transport) => {
                    let plain = transport.receive.decrypt(&frame).map_err(|error| refused(host, "frame not decrypted", error))?;
                    self.stage = Stage::Open(transport);
                    if let [flag, first, second, ..] = *plain
                        && flag & 2 != 0
                        && self.packed < 3
                    {
                        self.packed += 1;
                        // 0 gzip, 1 zlib, 2 raw deflate.
                        let format = frame::format(first, second);
                        host::log(host, INFO, "compressed frame; format", &[format]);
                    }
                    let unpacked = frame::unpack(&plain).map_err(|error| refused(host, "frame not unpacked", error))?;
                    let node = node::decode(&unpacked).map_err(|error| refused(host, "stanza not decoded", error))?;
                    if let Some(node) = self.sort(host, node)? {
                        return Ok(Some(node));
                    }
                }
                Stage::Ended => return Err(Lost::Gone),
            }
        }
    }

    /// Answers a server ping, counts and drops what the module does not handle, and hands on the
    /// login's verdicts and the other `iq`s.
    fn sort(&mut self, host: &mut impl Host, node: Node) -> Result<Option<Node>, Lost> {
        let kind = match node.tag.as_str() {
            "success" | "failure" | "stream:error" => return Ok(Some(node)),
            "iq" if node.text("xmlns") == Some("urn:xmpp:ping") => {
                // `to` is the request's `from`, when that is an address the encoder writes.
                if let Some(Attr::Jid(to @ (Jid::Pair { .. } | Jid::Ad { .. }))) = node.attr("from") {
                    self.send(host, Outbound::Pong { to: to.clone() })?;
                }
                return Ok(None);
            }
            "iq" => 8,
            tag => DROPPED.iter().position(|dropped| *dropped == tag).unwrap_or(7),
        };
        if let Some(count) = self.dropped.get_mut(kind) {
            *count += 1;
        }
        Ok((kind == 8).then_some(node))
    }
}

/// How the server ended a login or a session (spec 10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    /// The server does not know the device (any more).
    Removed,
    /// A client update is required, or another connection replaced this one.
    Stopped,
    /// A temporary ban.
    Banned,
    Temporary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ending {
    pub end: End,
    /// A `<failure>` 400, 401 or 403: a LID login is tried once more by phone number.
    pub retry_by_phone: bool,
    /// The failure's reason or the stream error's code, 0 without one.
    pub code: u64,
}

/// Reads a `<failure>` or a `<stream:error>`.
pub(crate) fn ending(node: &Node) -> Ending {
    if node.tag == "failure" {
        let reason = node.text("reason").and_then(|reason| reason.parse::<u64>().ok()).unwrap_or(0);
        let end = match reason {
            401 | 403 | 406 => End::Removed,
            405 | 409 => End::Stopped,
            402 => End::Banned,
            _ => End::Temporary,
        };
        return Ending { end, retry_by_phone: matches!(reason, 400 | 401 | 403), code: reason };
    }
    let code = node.text("code").and_then(|code| code.parse::<u64>().ok()).unwrap_or(0);
    let end = match node.child("conflict").map(|conflict| conflict.text("type")) {
        Some(Some("replaced")) => End::Stopped,
        Some(Some(_)) => End::Removed,
        // A conflict without a type is not one the client reads.
        Some(None) => End::Temporary,
        None if code == 516 => End::Removed,
        None => End::Temporary,
    };
    Ending { end, retry_by_phone: false, code }
}

pub(crate) enum Down {
    Ended(Ending),
    Lost(Lost),
}

pub(crate) enum Progress {
    /// Nothing arrived.
    Waiting,
    /// Something arrived and was dealt with.
    Moved,
    /// An `iq` that is not a server ping.
    Iq(Node),
    /// `<success>` arrived just now.
    Online,
    /// The LID login was refused and the device has a phone number: `begin` again. `started`
    /// tells whether that is still the same attempt.
    Retry,
    /// The connection is over and closed.
    Down(Down),
}

/// A device logging in or logged in: its connection of the moment and its attempt.
pub(crate) struct Login {
    pub device: Device,
    conn: Option<Conn>,
    online: bool,
    /// This connection logs in by phone number.
    by_phone: bool,
    /// The next connection logs in by phone number.
    phone_next: bool,
    /// When the running attempt began, just before its first open.
    pub started: Option<u64>,
}

impl Login {
    pub(crate) fn new(device: Device) -> Login {
        Login { device, conn: None, online: false, by_phone: false, phone_next: false, started: None }
    }

    pub(crate) fn connected(&self) -> bool {
        self.conn.is_some()
    }

    pub(crate) fn online(&self) -> bool {
        self.online
    }

    fn connecting(&self) -> bool {
        self.conn.is_some() && !self.online
    }

    pub(crate) fn socket(&self) -> Option<u32> {
        self.conn.as_ref().map(Conn::socket)
    }

    pub(crate) fn close(&mut self, host: &mut impl Host) {
        self.online = false;
        if let Some(conn) = self.conn.take() {
            conn.close(host);
        }
    }

    /// Opens a connection with the login payload: the one socket open of an attempt's step.
    /// `logins` is the connect attempt count.
    pub(crate) fn begin(&mut self, host: &mut impl Host, root: &[u8; 32], logins: u32) -> Result<(), Lost> {
        self.close(host);
        self.started.get_or_insert(host.now_ms());
        self.by_phone = std::mem::take(&mut self.phone_next);
        let (user, device) = if self.by_phone { self.device.phone.unwrap_or(self.device.lid) } else { self.device.lid };
        let login = Identity { user, device, lid: !self.by_phone, login_counter: self.device.login_counter, connect_attempts: logins };
        match Conn::open(host, root, &self.device.noise, identity::login_payload(&login)) {
            Ok(conn) => {
                self.conn = Some(conn);
                Ok(())
            }
            Err(lost) => {
                self.started = None;
                Err(lost)
            }
        }
    }

    /// One poll of the connection, with the login's time limit and the keepalive.
    pub(crate) fn advance(&mut self, host: &mut impl Host, wait_ms: u32) -> Progress {
        let Some(conn) = &mut self.conn else {
            return Progress::Down(Down::Lost(Lost::Gone));
        };
        let late = !self.online && self.started.is_some_and(|started| host.now_ms().saturating_sub(started) >= LOGIN_MS);
        let polled = if late { Err(Lost::Gone) } else { conn.keepalive(host).and_then(|()| conn.poll(host, wait_ms)) };
        let down = match polled {
            Ok(Polled::Idle) => return Progress::Waiting,
            Ok(Polled::Busy) => return Progress::Moved,
            Ok(Polled::Stanza(node)) if node.tag == "iq" => return Progress::Iq(node),
            Ok(Polled::Stanza(node)) if node.tag == "success" => {
                self.online = true;
                self.started = None;
                return Progress::Online;
            }
            Ok(Polled::Stanza(node)) => Down::Ended(ending(&node)),
            Err(lost) => Down::Lost(lost),
        };
        let attempt = self.started.take();
        self.close(host);
        if let Down::Ended(Ending { retry_by_phone: true, .. }) = down
            && !self.by_phone
            && self.device.phone.is_some()
        {
            self.phone_next = true;
            // In the same attempt only when an open still fits; else the next attempt's first step.
            self.started = attempt.filter(|started| host.now_ms().saturating_sub(*started) + RETRY_ROOM_MS <= LOGIN_MS);
            return Progress::Retry;
        }
        Progress::Down(down)
    }
}

/// Whether `node` answers the `iq` we sent as `id`: `Some(true)` for a result.
fn answer(node: &Node, id: &str) -> Option<bool> {
    (node.tag == "iq" && node.text("id") == Some(id)).then(|| node.text("type") == Some("result"))
}

/// What a tick or a call saw of the session.
enum Seen {
    Waiting,
    /// A stanza came and was dealt with.
    Moved,
    Online,
    Retry,
    Down(End),
}

/// The slot's account and its connection.
pub(crate) struct Session {
    pub account: String,
    pub generation: u64,
    pub login: Login,
    /// No reconnect until the daemon restarts.
    stopped: bool,
    /// When the next attempt may begin, and how many failed in a row.
    next_at: u64,
    failures: usize,
    reported: Option<SessionState>,
    /// The removal was seen but the device could not be stored with it: stored again on a tick.
    unsaved: bool,
    /// The host stopped this call's socket I/O (a `blocked` or a `timeout`): the timer touches
    /// no other socket in the same call.
    halted: bool,
}

impl Session {
    pub(crate) fn new(account: String, generation: u64, device: Device) -> Session {
        Session {
            account,
            generation,
            login: Login::new(device),
            stopped: false,
            next_at: 0,
            failures: 0,
            reported: None,
            unsaved: false,
            halted: false,
        }
    }

    /// Whether the timer has anything to do for it.
    fn alive(&self) -> bool {
        !self.stopped && !self.login.device.revoked
    }

    /// Whether a tick still has something to store or to try.
    fn pending(&self) -> bool {
        self.alive() || self.unsaved
    }

    fn report(&mut self, host: &mut impl Host, state: SessionState) {
        if self.reported != Some(state) {
            self.reported = Some(state);
            host.session(&self.account, state);
        }
    }

    fn begin(&mut self, host: &mut impl Host, root: &[u8; 32], logins: u32) -> Result<(), Lost> {
        let begun = self.login.begin(host, root, logins);
        if begun.is_err() {
            self.down(host, End::Temporary);
        }
        begun
    }

    fn advance(&mut self, host: &mut impl Host, wait_ms: u32, logins: &mut u32) -> Seen {
        match self.login.advance(host, wait_ms) {
            Progress::Waiting => Seen::Waiting,
            Progress::Moved | Progress::Iq(_) => Seen::Moved,
            Progress::Online => {
                self.failures = 0;
                *logins = logins.wrapping_add(1);
                let device = &mut self.login.device;
                // The client's counter: one per opened stream, back to 0 at 2^31 - 1.
                device.login_counter = if device.login_counter >= i32::MAX as u32 - 1 { 0 } else { device.login_counter + 1 };
                state::save_device(host, &self.account, self.generation, &self.login.device);
                self.report(host, SessionState::Online);
                Seen::Online
            }
            Progress::Retry => {
                self.next_at = host.now_ms();
                Seen::Retry
            }
            Progress::Down(Down::Ended(ending)) => {
                host::log(host, INFO, "the server ended the connection, code", &[ending.code]);
                self.down(host, ending.end);
                Seen::Down(ending.end)
            }
            Progress::Down(Down::Lost(lost)) => {
                host::log(host, INFO, "the connection was lost; kind", &[lost as u64]);
                self.halted = lost == Lost::Halt;
                self.down(host, End::Temporary);
                Seen::Down(End::Temporary)
            }
        }
    }

    fn down(&mut self, host: &mut impl Host, end: End) {
        let now = host.now_ms();
        match end {
            End::Removed => {
                self.login.device.revoked = true;
                self.unsaved = !state::save_device(host, &self.account, self.generation, &self.login.device);
                host::log(host, WARN, "the device was removed from the account", &[]);
                self.report(host, SessionState::AuthRequired);
                return;
            }
            End::Stopped => {
                self.stopped = true;
                host::log(host, WARN, "the session is stopped until open_mess restarts: update required or replaced", &[]);
            }
            End::Banned => {
                self.failures = BACKOFF.len();
                self.next_at = now + BAN_MS;
            }
            End::Temporary => {
                let step = BACKOFF.get(self.failures).or(BACKOFF.last()).copied().unwrap_or(900) * 1000;
                let jitter = host::random::<2>(host).map_or(0, |bytes| u64::from(u16::from_be_bytes(bytes)) * step / 655_360);
                self.failures += 1;
                self.next_at = now + step + jitter;
            }
        }
        self.report(host, SessionState::Offline);
    }

    /// A timer tick's share: receive, or begin the next attempt. True when it opened a socket.
    fn tick(&mut self, host: &mut impl Host, root: &[u8; 32], logins: &mut u32) -> bool {
        if self.unsaved {
            self.unsaved = !state::save_device(host, &self.account, self.generation, &self.login.device);
        }
        if self.login.connected() {
            let from = host.now_ms();
            for _ in 0..TICK_MESSAGES {
                if !matches!(self.advance(host, 0, logins), Seen::Moved | Seen::Online) || host.now_ms().saturating_sub(from) >= TICK_RECEIVE_MS {
                    break;
                }
            }
            return false;
        }
        if !self.alive() || host.now_ms() < self.next_at {
            return false;
        }
        if self.begin(host, root, *logins) == Err(Lost::Halt) {
            self.halted = true;
        }
        true
    }
}

/// How a removal within a call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Removal {
    Done,
    /// The server does not know the device: nothing to remove.
    NotThere,
    Failed,
    /// No more socket I/O in this call.
    Halt,
}

/// Logs the device in, unless it is online already, and removes it from the account, all before
/// `deadline` (spec 12).
fn remove_now(host: &mut impl Host, root: &[u8; 32], logins: u32, login: &mut Login, deadline: u64) -> Removal {
    while !login.online() {
        if !login.connected() {
            if host.now_ms() + OPEN_MS > deadline {
                return Removal::Failed;
            }
            match login.begin(host, root, logins) {
                Ok(()) => {}
                Err(Lost::Halt) => return Removal::Halt,
                Err(_) => return Removal::Failed,
            }
        }
        match login.advance(host, 100) {
            Progress::Down(Down::Ended(Ending { end: End::Removed, .. })) => return Removal::NotThere,
            Progress::Down(Down::Lost(Lost::Halt)) => return Removal::Halt,
            Progress::Down(_) => return Removal::Failed,
            _ if host.now_ms() >= deadline => return Removal::Failed,
            _ => {}
        }
    }
    let Some(conn) = &mut login.conn else {
        return Removal::Failed;
    };
    let id = conn.next_id();
    match conn.send(host, Outbound::Remove { id: &id, device: login.device.lid }) {
        Ok(()) => {}
        Err(Lost::Halt) => return Removal::Halt,
        Err(_) => return Removal::Failed,
    }
    let until = deadline.min(host.now_ms() + REMOVAL_ANSWER_MS);
    while host.now_ms() < until {
        match login.advance(host, 100) {
            Progress::Iq(node) => match answer(&node, &id) {
                Some(true) => return Removal::Done,
                Some(false) => return Removal::Failed,
                None => {}
            },
            Progress::Down(Down::Lost(Lost::Halt)) => return Removal::Halt,
            Progress::Down(_) => return Removal::Failed,
            _ => {}
        }
    }
    Removal::Failed
}

/// The owed removal the timer is working on.
struct Owing {
    account: String,
    generation: u64,
    login: Login,
    /// The id of the removal request and when it was sent.
    sent: Option<(String, u64)>,
}

/// When an owed device may be tried next, and its temporary bans in a row. Kept in memory.
struct Due {
    account: String,
    generation: u64,
    at: u64,
    bans: u32,
}

/// The module: everything it holds between calls.
pub struct Module {
    pub(crate) root: [u8; 32],
    pub(crate) registry: Registry,
    /// The registry was read in this instance's life.
    loaded: bool,
    /// The account this instance restored or signed in: it never gives way to another (spec 7).
    pub(crate) served: Option<String>,
    pub(crate) session: Option<Session>,
    /// Sockets of a device that is no longer the current one; the next tick closes them.
    pub(crate) stale: Vec<u32>,
    owing: Option<Owing>,
    due: Vec<Due>,
    /// Logins that succeeded in this instance: the payload's connect attempt count.
    pub(crate) logins: u32,
}

impl Module {
    /// `root` is the key the server's certificate chain must lead to: `cert::ROOT`, and a test
    /// root in tests.
    pub const fn new(root: [u8; 32]) -> Module {
        let registry = Registry { slot: None, owed: Vec::new(), last_generation: 0 };
        Module { root, registry, loaded: false, served: None, session: None, stale: Vec::new(), owing: None, due: Vec::new(), logins: 0 }
    }

    pub(crate) fn load(&mut self, host: &mut impl Host) {
        self.registry = Registry::load(host);
        self.loaded = true;
    }

    /// The session timer runs while a session or an owed removal exists (spec 10).
    pub(crate) fn rearm(&mut self, host: &mut impl Host) {
        if self.session.as_ref().is_some_and(Session::pending) || !self.registry.owed.is_empty() || !self.stale.is_empty() {
            host.set_timer(TIMER, TICK_MS);
        }
    }

    /// `restore`: the session is up when this answers `Ok` (spec 10).
    pub fn restore(&mut self, host: &mut impl Host, account: &str) -> Result<(), Failure> {
        self.load(host);
        let restored = self.connect(host, account);
        self.rearm(host);
        restored
    }

    fn connect(&mut self, host: &mut impl Host, account: &str) -> Result<(), Failure> {
        let Some(slot) = self.registry.slot.clone().filter(|slot| slot.account == account) else {
            return Err(Failure::AuthRequired(NO_STATE));
        };
        self.registry.confirm(host);
        self.served = Some(slot.account.clone());
        if !self.session.as_ref().is_some_and(|session| session.account == slot.account && session.generation == slot.generation) {
            if let Some(mut old) = self.session.take() {
                old.login.close(host);
            }
            let device = state::load_device(host, account, slot.generation).ok_or(Failure::AuthRequired(NO_STATE))?;
            self.session = Some(Session::new(slot.account, slot.generation, device));
        }
        let Some(session) = &mut self.session else {
            return Err(Failure::AuthRequired(NO_STATE));
        };
        if session.login.device.revoked {
            return Err(Failure::AuthRequired(REMOVED));
        }
        if session.login.online() {
            return Ok(());
        }
        if session.stopped {
            return Err(Failure::Platform(STOPPED));
        }
        if !session.login.connected() && host.now_ms() < session.next_at {
            return Err(Failure::Platform(OFFLINE));
        }
        loop {
            // A login the timer has begun is taken over: a device has one connection at most.
            if !session.login.connected() && session.begin(host, &self.root, self.logins).is_err() {
                return Err(Failure::Platform(OFFLINE));
            }
            match session.advance(host, 100, &mut self.logins) {
                Seen::Online => return Ok(()),
                Seen::Waiting | Seen::Moved => {}
                Seen::Retry if session.login.started.is_some() => {}
                Seen::Retry => return Err(Failure::Platform(OFFLINE)),
                Seen::Down(End::Removed) => return Err(Failure::AuthRequired(REMOVED)),
                Seen::Down(End::Stopped) => return Err(Failure::Platform(STOPPED)),
                Seen::Down(_) => return Err(Failure::Platform(OFFLINE)),
            }
        }
    }

    /// `events.on-timer`.
    pub fn timer(&mut self, host: &mut impl Host, id: u32) {
        if id != TIMER {
            return;
        }
        if !self.loaded {
            self.load(host);
        }
        for socket in self.stale.drain(..) {
            host.close(socket);
        }
        // Only a halt met in this call counts: one left by another call has cost this one nothing.
        if let Some(session) = &mut self.session {
            session.halted = false;
        }
        // At most one socket open a tick: it is the only step that can take seconds.
        let opened = self.session.as_mut().is_some_and(|session| session.tick(host, &self.root, &mut self.logins));
        let halted = self.session.as_mut().is_some_and(|session| std::mem::take(&mut session.halted));
        if !halted && !self.session.as_ref().is_some_and(|session| session.login.connecting()) {
            self.owed(host, !opened);
        }
        self.rearm(host);
    }

    /// Sets when the owed device may be tried next, and returns its temporary bans in a row.
    fn wait(&mut self, account: &str, generation: u64, at: u64, banned: bool) -> u32 {
        if !self.due.iter().any(|due| due.account == account && due.generation == generation) {
            self.due.push(Due { account: account.to_string(), generation, at: 0, bans: 0 });
        }
        let Some(due) = self.due.iter_mut().find(|due| due.account == account && due.generation == generation) else {
            return 0;
        };
        due.at = at;
        due.bans = if banned { due.bans + 1 } else { 0 };
        due.bans
    }

    /// One step of one owed removal (spec 9, "The owed list").
    fn owed(&mut self, host: &mut impl Host, may_open: bool) {
        let now = host.now_ms();
        self.due.retain(|due| self.registry.owed.iter().any(|owed| owed.account == due.account && owed.generation == due.generation));
        // An entry that left the list meanwhile (pushed out, signed out) is no longer worked on.
        if let Some(mut gone) =
            self.owing.take_if(|owing| !self.registry.owed.iter().any(|o| o.account == owing.account && o.generation == owing.generation))
        {
            gone.login.close(host);
        }
        if self.owing.is_none() {
            let ready =
                |owed: &&state::Owed| !self.due.iter().any(|due| due.account == owed.account && due.generation == owed.generation && due.at > now);
            let Some(next) = self.registry.owed.iter().find(ready).cloned() else {
                return;
            };
            if self.registry.is_current(&next.account, next.generation) {
                self.registry.drop_entry(host, &next.account, next.generation);
                return;
            }
            match state::load_device(host, &next.account, next.generation) {
                // A device the server removed already: nothing to remove.
                Some(device) if device.revoked => self.registry.forget(host, &next.account, next.generation),
                Some(device) => {
                    self.owing = Some(Owing { account: next.account, generation: next.generation, login: Login::new(device), sent: None })
                }
                // Unreadable is a failed attempt: a read error and a missing value look alike.
                None => self.failed(host, &next.account, next.generation),
            }
        }
        let Some(owing) = &mut self.owing else {
            return;
        };
        let (account, generation) = (owing.account.clone(), owing.generation);
        if !owing.login.connected() {
            if may_open && owing.login.begin(host, &self.root, self.logins).is_err() {
                self.failed(host, &account, generation);
            }
            return;
        }
        for _ in 0..TICK_MESSAGES {
            let progress = owing.login.advance(host, 0);
            match (progress, &owing.sent) {
                (Progress::Online, _) => {
                    let Some(conn) = &mut owing.login.conn else {
                        return;
                    };
                    let id = conn.next_id();
                    if conn.send(host, Outbound::Remove { id: &id, device: owing.login.device.lid }).is_err() {
                        return self.failed(host, &account, generation);
                    }
                    owing.sent = Some((id, host.now_ms()));
                }
                (Progress::Iq(node), Some((id, sent))) => match answer(&node, id) {
                    // Only an `iq result` counts as removed (R11).
                    Some(true) => {
                        owing.login.close(host);
                        self.owing = None;
                        return self.registry.forget(host, &account, generation);
                    }
                    Some(false) => return self.failed(host, &account, generation),
                    None if host.now_ms().saturating_sub(*sent) >= REMOVAL_ANSWER_MS => return self.failed(host, &account, generation),
                    None => {}
                },
                // Other traffic does not stretch the time the answer has.
                (Progress::Moved | Progress::Waiting, Some((_, sent))) if host.now_ms().saturating_sub(*sent) >= REMOVAL_ANSWER_MS => {
                    return self.failed(host, &account, generation);
                }
                (Progress::Moved | Progress::Iq(_), _) => {}
                (Progress::Waiting, _) => return,
                // The next tick opens the phone-number login; a new attempt is due at once and
                // is not a failed one.
                (Progress::Retry, _) => return,
                (Progress::Down(Down::Ended(Ending { end: End::Removed, .. })), None) => {
                    self.owing = None;
                    return self.registry.forget(host, &account, generation);
                }
                (Progress::Down(Down::Ended(Ending { end: End::Banned, .. })), None) => {
                    self.owing = None;
                    // Not one of the three attempts: the device can still be removed after the ban.
                    if self.wait(&account, generation, now + BAN_MS, true) >= MAX_BANS {
                        self.registry.give_up(host, &account, generation);
                    }
                    return;
                }
                (Progress::Down(_), _) => return self.failed(host, &account, generation),
            }
        }
    }

    /// An attempt at an owed removal failed: the next one is a minute away, the third is the last.
    fn failed(&mut self, host: &mut impl Host, account: &str, generation: u64) {
        if let Some(mut owing) = self.owing.take() {
            owing.login.close(host);
        }
        let at = host.now_ms() + OWED_RETRY_MS;
        if self.registry.failed(host, account, generation) {
            self.wait(account, generation, at, false);
        }
    }

    /// `sign-out`: removes the device from the account when it can, and its state from this
    /// machine whatever happened (spec 12).
    pub fn sign_out(&mut self, host: &mut impl Host, account: &str) {
        self.load(host);
        let deadline = host.now_ms() + SIGN_OUT_MS;
        let mut halted = false;
        if let Some(mut owing) = self.owing.take() {
            owing.login.close(host);
        }
        let session = self.session.take_if(|session| session.account == account);
        if let Some(slot) = self.registry.slot.clone().filter(|slot| slot.account == account) {
            let stopped = session.as_ref().is_some_and(|session| session.stopped);
            let login = match session {
                Some(session) if session.generation == slot.generation => Some(session.login),
                other => {
                    if let Some(mut other) = other {
                        other.login.close(host);
                    }
                    state::load_device(host, account, slot.generation).map(Login::new)
                }
            };
            let removed = match login {
                Some(login) if login.device.revoked => Removal::NotThere,
                Some(mut login) => {
                    let removed = if stopped { Removal::Failed } else { remove_now(host, &self.root, self.logins, &mut login, deadline) };
                    login.close(host);
                    removed
                }
                None => Removal::Failed,
            };
            halted = removed == Removal::Halt;
            if matches!(removed, Removal::Failed | Removal::Halt) {
                host::log(host, WARN, "signed out without removing the device from the account; check Linked devices on the phone", &[]);
            }
        } else if let Some(mut session) = session {
            session.login.close(host);
        }
        // The core deletes every secret of the account right after this call, so its owed
        // devices get their one attempt now.
        let owed: Vec<_> = self.registry.owed.iter().filter(|owed| owed.account == account).cloned().collect();
        let mut kept = Vec::new();
        for owed in owed {
            let removed = match state::load_device(host, account, owed.generation) {
                Some(device) if device.revoked => Removal::NotThere,
                Some(device) if !halted => {
                    let mut login = Login::new(device);
                    let removed = remove_now(host, &self.root, self.logins, &mut login, deadline);
                    login.close(host);
                    removed
                }
                _ => Removal::Failed,
            };
            halted |= removed == Removal::Halt;
            kept.push((owed.generation, matches!(removed, Removal::Done | Removal::NotThere)));
        }
        // The local state goes whatever happened: the secret first, then the blob and the slot.
        if self.registry.slot.as_ref().is_some_and(|slot| slot.account == account) {
            self.registry.clear_slot(host);
        }
        for (generation, removed) in kept {
            if removed {
                self.registry.forget(host, account, generation);
            } else {
                self.registry.give_up(host, account, generation);
            }
        }
        self.served.take_if(|served| served == account);
        self.rearm(host);
    }
}
