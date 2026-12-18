//! Pairing, the whole of `sign-in()` (spec 7; docs, "Pairing" and "After pair-success").
//!
//! The call shows QR codes until the phone answers one, checks and signs what the phone sent,
//! stages the new device, sends `pair-device-sign`, proves the device by logging in with it and
//! only then promotes it. It uses only sockets it opens itself, and the host discards them all
//! when it returns.

use crate::host::{self, Host, INFO, WARN};
use crate::identity::{self, Registration};
use crate::node::{Attr, Domain, Jid, Node};
use crate::proto::{Reader, Value};
use crate::session::{self, Conn, Down, End, Failure, Login, Lost, Module, Outbound, Polled, Progress, Session};
use crate::state::{self, Device, DeviceId};
use crate::xeddsa::KeyPair;
use crate::{ProtoError, adv};

/// Everything before the first QR, the first open included (spec 7).
const FIRST_QR_MS: u64 = 18_000;
/// A replacement connection, from just before its open to its `pair-device`.
const NEXT_QR_MS: u64 = 15_000;
/// How long the first ref is shown, and each of the others.
const FIRST_REF_MS: u64 = 60_000;
const REF_MS: u64 = 20_000;
const REFS: usize = 6;
/// The pauses before the three attempts to replace a lost pairing connection.
const PAUSES_MS: [u32; 3] = [1000, 2000, 5000];
/// The wait for `stream:error` 515 or the connection's end after `pair-device-sign`.
const RESTART_MS: u64 = 10_000;
/// A ref longer than this is not one: the QR text has to fit a code.
const MAX_REF: usize = 512;

const NO_ANSWER: &str = "WhatsApp did not answer in time; try again";
const CONNECTION_LOST: &str = "the connection to WhatsApp was lost; try again";
const ONE_ACCOUNT: &str = "only one WhatsApp account can be connected for now; remove the current one first";
const NOT_LINKED: &str = "the phone did not finish linking; try again";
const CANCELLED: &str = "sign-in cancelled";
const NO_RANDOM: &str = "the system's random source failed";
const REFUSED: &str = "WhatsApp answered in a way open_mess does not understand";
const WRONG_CODE: &str = "the phone's answer does not match the code that was shown; try again";
const BAD_ANSWER: &str = "the phone's answer could not be used; try again";
const NOT_STORED: &str = "the new device could not be stored; try again";
const NOT_CONFIRMED: &str = "WhatsApp did not confirm the new device; try again";

/// `account-info`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: String,
    pub display_name: String,
}

/// What a pairing creates before anything is shown; in memory only until the device is staged.
struct Keys {
    noise: KeyPair,
    identity: KeyPair,
    registration_id: u32,
    signed_pre_key: KeyPair,
    signed_pre_key_signature: [u8; 64],
}

impl Keys {
    fn generate(host: &mut impl Host) -> Option<Keys> {
        let [noise, identity, signed_pre_key] = [host::random(host)?, host::random(host)?, host::random(host)?].map(KeyPair::new);
        let signed_pre_key_signature = identity::sign_pre_key(&identity, &signed_pre_key.public, &host::random(host)?);
        Some(Keys { noise, identity, registration_id: identity::registration_id(host::random(host)?), signed_pre_key, signed_pre_key_signature })
    }

    fn payload(&self) -> Vec<u8> {
        identity::registration_payload(&Registration {
            registration_id: self.registration_id,
            identity: &self.identity.public,
            signed_pre_key: &self.signed_pre_key.public,
            signed_pre_key_signature: &self.signed_pre_key_signature,
        })
    }
}

/// How one pairing connection ended.
enum Shown {
    /// `pair-success` arrived on this connection; the ADV secret is the one of its QR codes.
    Scanned(Box<Conn>, Node, [u8; 32]),
    /// A `blocked` or `timeout`: the sign-in is over, with no further I/O.
    Halt,
    /// The handshake failed a check.
    Refused,
    /// No `pair-device` came in time: nothing was shown.
    NoQr,
    /// The connection ended while its codes were shown.
    Lost,
    /// All six refs were shown.
    UsedUp,
}

fn is_server(attr: Option<&Attr>) -> bool {
    matches!(attr, Some(Attr::Jid(Jid::Pair { user: None, server })) if server == "s.whatsapp.net")
}

/// The first child of an `<iq type="set" xmlns="md">` from the server, with the request's id.
fn request<'a>(node: &'a Node, child: &str) -> Option<(&'a str, &'a Node)> {
    let first = node.children().first().filter(|first| first.tag == child)?;
    let ours = node.tag == "iq" && node.text("type") == Some("set") && node.text("xmlns") == Some("md") && is_server(node.attr("from"));
    ours.then_some((node.text("id")?, first))
}

/// `pair-device`: the request's id and its six refs, exactly six as the client requires.
fn pair_device(node: &Node) -> Option<(String, Vec<String>)> {
    let (id, pair) = request(node, "pair-device")?;
    let text = |child: &Node| {
        let bytes = child.bytes().filter(|bytes| child.tag == "ref" && bytes.len() <= MAX_REF)?;
        std::str::from_utf8(bytes).ok().map(str::to_string)
    };
    let refs: Vec<String> = pair.children().iter().map(text).collect::<Option<_>>()?;
    (refs.len() == REFS).then(|| (id.to_string(), refs))
}

/// What the module reads of `pair-success`.
struct Success {
    id: String,
    device_identity: Vec<u8>,
    lid: DeviceId,
    phone: DeviceId,
    /// `client-props`, when present.
    props: Option<Vec<u8>>,
}

/// A device JID of the domain asked for: the AD form, or the pair form for device 0. The user is
/// plain digits (a LID has at most 15, a phone number at most 20; the dotted form is refused) and
/// the device id has at most two.
fn device_id(attr: Option<&Attr>, lid: bool) -> Option<DeviceId> {
    let (user, device) = match attr? {
        Attr::Jid(Jid::Ad { domain, device, user }) if *domain == if lid { Domain::Lid } else { Domain::WhatsApp } => (user, *device),
        Attr::Jid(Jid::Pair { user: Some(user), server }) if server == if lid { "lid" } else { "s.whatsapp.net" } => (user, 0),
        _ => return None,
    };
    let digits = user.len() <= if lid { 15 } else { 20 } && !user.starts_with('0') && user.bytes().all(|byte| byte.is_ascii_digit());
    (digits && device <= 99).then(|| user.parse().ok()).flatten().map(|user| (user, device))
}

fn pair_success(node: &Node) -> Option<Success> {
    let (id, success) = request(node, "pair-success")?;
    let device_identity = success.child("device-identity")?.bytes().filter(|bytes| (1..=500).contains(&bytes.len()))?.to_vec();
    let device = success.child("device")?;
    // The phone-number JID is required, as in the client for ordinary accounts (R13).
    let (lid, phone) = (device_id(device.attr("lid"), true)?, device_id(device.attr("jid"), false)?);
    let props = success.child("client-props").map(|props| props.bytes().unwrap_or_default().to_vec());
    Some(Success { id: id.to_string(), device_identity, lid, phone, props })
}

/// `ClientPairingProps.isChatDbLidMigrated`.
fn migrated(props: &[u8]) -> bool {
    Reader::new(props).any(|field| matches!(field, Ok((1, Value::Varint(value))) if value != 0))
}

impl Module {
    /// `sign-in`.
    pub fn sign_in(&mut self, host: &mut impl Host) -> Result<Account, Failure> {
        let account = self.pair(host);
        // On every way out, when a session or an owed removal exists.
        self.rearm(host);
        account
    }

    fn pair(&mut self, host: &mut impl Host) -> Result<Account, Failure> {
        let start = host.now_ms();
        // Step 1.
        self.load(host);
        // Step 2.
        let keys = Keys::generate(host).ok_or(Failure::Platform(NO_RANDOM))?;
        // Steps 3 to 6: one connection after another until the phone answers a code.
        let mut deadline = start + FIRST_QR_MS;
        let (mut first, mut failed, mut planned) = (true, 0, false);
        loop {
            match self.show(host, &keys, deadline) {
                Shown::Scanned(conn, node, secret) => return self.accept(host, keys, *conn, &node, &secret),
                Shown::Halt => return Err(Failure::Platform(CANCELLED)),
                Shown::Refused => return Err(Failure::Incompatible(REFUSED)),
                Shown::NoQr if first => return Err(Failure::Platform(NO_ANSWER)),
                Shown::NoQr => failed += 1,
                Shown::Lost => (failed, planned) = (0, false),
                Shown::UsedUp => (failed, planned) = (0, true),
            }
            first = false;
            // The old QR stays on screen meanwhile: the module cannot take it off.
            let Some(pause) = PAUSES_MS.get(failed) else {
                return Err(Failure::Platform(CONNECTION_LOST));
            };
            if !std::mem::take(&mut planned) {
                host.sleep(*pause);
            }
            deadline = host.now_ms() + NEXT_QR_MS;
        }
    }

    /// One pairing connection: the handshake, `pair-device`, then its six codes.
    fn show(&mut self, host: &mut impl Host, keys: &Keys, deadline: u64) -> Shown {
        let before_qr = |lost| match lost {
            Lost::Halt => Shown::Halt,
            Lost::Refused => Shown::Refused,
            Lost::Gone => Shown::NoQr,
        };
        let mut conn = match Conn::open(host, &self.root, &keys.noise, keys.payload()) {
            Ok(conn) => conn,
            Err(lost) => return before_qr(lost),
        };
        // Step 4.
        let opened = host.now_ms();
        let (id, refs) = loop {
            let polled = if host.now_ms() >= deadline { Err(Lost::Gone) } else { conn.poll(host, 100) };
            match polled {
                Ok(Polled::Stanza(node)) if node.tag == "iq" => {
                    if let Some(pair) = pair_device(&node) {
                        break pair;
                    }
                }
                Ok(Polled::Idle | Polled::Busy) => {}
                Ok(Polled::Stanza(node)) => {
                    host::log(
                        host,
                        WARN,
                        "the server ended the connection before a code; failure, code",
                        &[u64::from(node.tag == "failure"), session::ending(&node).code],
                    );
                    conn.close(host);
                    return Shown::NoQr;
                }
                Err(lost) => {
                    let ms = host.now_ms().saturating_sub(opened);
                    host::log(host, WARN, "no code: connection lost; kind, ms", &[lost as u64, ms]);
                    conn.close(host);
                    return before_qr(lost);
                }
            }
        };
        let ms = host.now_ms().saturating_sub(opened);
        host::log(host, INFO, "pair-device received; refs, ms", &[refs.len() as u64, ms]);
        let secret = host::random::<32>(host);
        let answered = conn.send(host, Outbound::Result { id: &id });
        let (Some(secret), Ok(())) = (secret, answered) else {
            conn.close(host);
            return if answered == Err(Lost::Halt) { Shown::Halt } else { Shown::NoQr };
        };
        // Steps 5 and 6.
        let mut refs = refs.iter();
        let (mut shown_at, mut life) = (host.now_ms(), FIRST_REF_MS);
        if let Some(first) = refs.next() {
            host.show_qr(&identity::qr_text(first, &keys.noise.public, &keys.identity.public, &secret));
        }
        loop {
            let now = host.now_ms();
            if now.saturating_sub(shown_at) >= life {
                let Some(next) = refs.next() else {
                    conn.close(host);
                    return Shown::UsedUp;
                };
                host.show_qr(&identity::qr_text(next, &keys.noise.public, &keys.identity.public, &secret));
                (shown_at, life) = (now, REF_MS);
            }
            match conn.keepalive(host).and_then(|()| conn.poll(host, 100)) {
                Ok(Polled::Stanza(node)) if node.tag == "iq" => {
                    if request(&node, "pair-success").is_some() {
                        host::log(host, INFO, "pair-success received", &[]);
                        return Shown::Scanned(Box::new(conn), node, secret);
                    }
                }
                Ok(Polled::Idle | Polled::Busy) => {}
                Err(Lost::Halt) => return Shown::Halt,
                // A stream error, a failure, a close or a damaged frame: the connection is replaced.
                Ok(Polled::Stanza(_)) | Err(_) => {
                    conn.close(host);
                    return Shown::Lost;
                }
            }
        }
    }

    /// Steps 7 to 10: from `pair-success` to the account.
    fn accept(&mut self, host: &mut impl Host, keys: Keys, mut conn: Conn, node: &Node, secret: &[u8; 32]) -> Result<Account, Failure> {
        let fail = |host: &mut _, conn: Conn, text| {
            conn.close(host);
            Err(Failure::Platform(text))
        };
        // A missing field or a bad length ends the pairing with no answer, as in the client.
        let Some(success) = pair_success(node) else {
            host::log(host, WARN, "pair-success not readable", &[]);
            return fail(host, conn, BAD_ANSWER);
        };
        let Some(random) = host::random(host) else {
            return fail(host, conn, NO_RANDOM);
        };
        // The primary is taken not to be the business app (R14).
        let signed = match adv::sign(&success.device_identity, secret, false, &keys.identity, &random) {
            Ok(signed) => signed,
            // A wrong HMAC or account signature, and only those, get the client's error answer.
            Err(ProtoError::Refused(why)) => {
                host::log(host, WARN, why, &[]);
                conn.send(host, Outbound::NotAuthorized { id: &success.id }).ok();
                return fail(host, conn, WRONG_CODE);
            }
            Err(ProtoError::Malformed(why) | ProtoError::TooLarge(why)) => {
                host::log(host, WARN, why, &[]);
                return fail(host, conn, BAD_ANSWER);
            }
        };
        if success.props.as_deref().is_some_and(|props| !migrated(props)) {
            return fail(host, conn, BAD_ANSWER);
        }
        let account = format!("{}@lid", success.lid.0);
        // One account: the slot's gives way only when the core evidently does not have it.
        if let Some(slot) = self.registry.slot.clone().filter(|slot| slot.account != account) {
            let core_has_it =
                self.served.as_deref() == Some(&slot.account) || (slot.confirmed && state::has_secret(host, &slot.account, slot.generation));
            if core_has_it {
                return fail(host, conn, ONE_ACCOUNT);
            }
        }
        let mut device = Device {
            noise: keys.noise,
            identity: keys.identity,
            registration_id: keys.registration_id,
            signed_pre_key: keys.signed_pre_key,
            signed_pre_key_signature: keys.signed_pre_key_signature,
            adv_identity: signed.identity,
            account_key: signed.account_key,
            lid: success.lid,
            phone: Some(success.phone),
            revoked: false,
            login_counter: 0,
        };
        let Some(generation) = self.registry.stage(host, &account, &device) else {
            return fail(host, conn, NOT_STORED);
        };
        // A cancel seen here came before anything was sent: the staged device goes.
        if let Err(lost) = conn.poll(host, 0) {
            self.registry.forget(host, &account, generation);
            return if lost == Lost::Halt { Err(Failure::Platform(CANCELLED)) } else { fail(host, conn, CONNECTION_LOST) };
        }
        // The point of no return: from here the phone may list the device, and the owed list
        // says so until the device is promoted.
        let sign = Outbound::PairDeviceSign { id: &success.id, key_index: signed.key_index, identity: &device.adv_identity };
        match conn.send(host, sign) {
            Ok(()) => {}
            Err(Lost::Halt) => return Err(Failure::Platform(CANCELLED)),
            Err(_) => return Err(Failure::Platform(NOT_CONFIRMED)),
        }
        // Step 8: `stream:error` 515 or the connection's end, neither of which proves anything.
        let signed_at = host.now_ms();
        let until = signed_at + RESTART_MS;
        // 0 nothing in time, 1 a stream error (with its code), 2 the connection's end.
        let mut restart = [0, 0];
        while host.now_ms() < until {
            match conn.poll(host, 100) {
                Ok(Polled::Stanza(node)) if node.tag == "stream:error" => {
                    restart = [1, session::ending(&node).code];
                    break;
                }
                Ok(_) => {}
                Err(Lost::Halt) => return Err(Failure::Platform(CANCELLED)),
                Err(_) => {
                    restart = [2, 0];
                    break;
                }
            }
        }
        let [how, code] = restart;
        let ms = host.now_ms().saturating_sub(signed_at);
        host::log(host, INFO, "after pair-device-sign; how, code, ms", &[how, code, ms]);
        conn.close(host);
        // The proof: a login with the new keys.
        let mut login = Login::new(device.clone());
        let proof = loop {
            if !login.connected() && login.begin(host, &self.root, self.logins).is_err() {
                break None;
            }
            match login.advance(host, 100) {
                Progress::Online => break Some(true),
                Progress::Waiting | Progress::Moved | Progress::Iq(_) => {}
                // The phone-number retry is a second login with 20 s of its own.
                Progress::Retry => login.started = None,
                Progress::Down(Down::Ended(ending)) => {
                    host::log(host, WARN, "the proving login was ended; code", &[ending.code]);
                    if ending.end == End::Removed {
                        break Some(false);
                    }
                    break None;
                }
                Progress::Down(Down::Lost(lost)) => {
                    host::log(host, WARN, "the proving login was lost; kind", &[lost as u64]);
                    break None;
                }
            }
        };
        login.close(host);
        match proof {
            Some(true) => {}
            // The server does not know the device: nothing is owed.
            Some(false) => {
                self.registry.forget(host, &account, generation);
                return Err(Failure::Platform(NOT_LINKED));
            }
            // Unknown: the staged device stays owed, and the timer removes it if it exists.
            None => return Err(Failure::Platform(NOT_CONFIRMED)),
        }
        device.login_counter = 1;
        state::save_device(host, &account, generation, &device);
        // Step 9: the commit.
        if !self.registry.promote(host, &account, generation) {
            return Err(Failure::Platform(NOT_STORED));
        }
        // The previous session's socket cannot be touched in this call: the next tick closes it.
        if let Some(old) = self.session.take() {
            self.stale.extend(old.login.socket());
        }
        self.session = Some(Session::new(account.clone(), generation, device));
        self.served = Some(account.clone());
        // Step 10. The id is the LID's user, never a phone number.
        Ok(Account { id: account, display_name: format!("+{}", success.phone.0) })
    }
}
