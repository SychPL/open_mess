//! The module against a fake WhatsApp server, natively (spec, T6 to T13).
//!
//! `Server` is the responder side of the handshake under a test root key, the pairing and
//! login stanzas, and a phone that scans the code. It is the peer of the fake `Host`, which
//! holds the clock: a test scripts what the server and the host do and then makes calls.

use std::collections::{BTreeMap, VecDeque};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::host::fake::{Event, Fake, Peer};
use crate::host::{NetError, SessionState};
use crate::node::{self, Attr, Content, Domain, Jid, Node};
use crate::noise::Transport;
use crate::noise::tests::Responder;
use crate::pair::Account;
use crate::proto::{Reader, Value, Writer};
use crate::session::{Failure, Module, TIMER};
use crate::state::{self, DeviceId, Registry};
use crate::xeddsa::KeyPair;
use crate::xeddsa::tests::key;
use crate::{cert, frame};

fn text(value: &str) -> Attr {
    Attr::Text(value.to_string())
}

fn server_jid() -> Attr {
    Attr::Jid(Jid::Pair { user: None, server: "s.whatsapp.net".to_string() })
}

fn element(tag: &str, attrs: &[(&str, Attr)], content: Content) -> Node {
    Node { tag: tag.to_string(), attrs: attrs.iter().map(|(key, value)| (key.to_string(), value.clone())).collect(), content }
}

fn message(fields: &[(u32, Value)]) -> Vec<u8> {
    let mut writer = Writer::new();
    for &(number, value) in fields {
        match value {
            Value::Varint(value) => writer.varint(number, value),
            Value::Bytes(bytes) => writer.bytes(number, bytes),
        }
    }
    writer.finish()
}

/// What the phone does with a code it sees.
#[derive(Clone, Copy, PartialEq)]
enum Scan {
    Good,
    WrongHmac,
    WrongSignature,
    /// No `jid` on `<device>`.
    NoPhoneNumber,
    /// `client-props` with `isChatDbLidMigrated = false`.
    NotMigrated,
    /// A `device-identity` of 501 bytes.
    TooLong,
}

/// What the server does on a connection that registers.
#[derive(Clone, Copy, PartialEq)]
enum Pairing {
    Refs,
    /// The handshake, then nothing.
    Silent,
}

/// What the server answers a login with.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Answer {
    Success,
    Failure(u32),
    Conflict(&'static str),
    Code(u32),
    Silent,
    Close,
}

/// What the server does after `pair-device-sign`, and with a removal request.
#[derive(Clone, Copy, PartialEq)]
enum Reply {
    /// `stream:error` 515 for a pairing, an `iq result` for a removal.
    Usual,
    /// A close for a pairing, an `iq error` for a removal.
    Other,
    Silent,
}

#[derive(Clone, Debug, PartialEq)]
enum Kind {
    Registration,
    Login { user: u64, device: u64, lid: bool, counter: u64, attempts: u64, passive: u64, pull: u64 },
}

/// A connection the server accepted, once its `ClientFinish` arrived.
#[derive(Clone, Debug)]
struct Seen {
    socket: u32,
    kind: Kind,
    client_static: [u8; 32],
}

struct Wire {
    responder: Option<Responder>,
    transport: Option<Transport>,
    outbox: VecDeque<Vec<u8>>,
    closed: bool,
}

struct Phone {
    account: KeyPair,
    lid: DeviceId,
    number: DeviceId,
}

fn phone(n: u64) -> Phone {
    Phone { account: key(500 + n), lid: (100_000_000_000_000 + n, 7), number: (48_600_000_000 + n, 7) }
}

const PLATFORM_NAME: &str = "test-phone-os";
const LOCATION: &str = "test-edge";

struct Server {
    root: KeyPair,
    static_key: KeyPair,
    wires: BTreeMap<u32, Wire>,
    phone: Phone,
    /// Scripts: the front is used by the next connection or request; the usual answer when empty.
    pairings: VecDeque<Pairing>,
    logins: VecDeque<Answer>,
    removals: VecDeque<Reply>,
    after_sign: Reply,
    scan: Option<Scan>,
    /// The phone scans once this many codes are on screen.
    scan_at: usize,
    scanned: bool,
    /// The next connections get no `ServerHello`.
    mute: usize,
    /// Client pings get no answer.
    deaf: bool,
    /// One stanza of every inbound kind after each `pair-device`, `<success>` and removal answer.
    chatty: bool,
    /// The pairing connection is closed at this time.
    drop_pairing_at: Option<u64>,
    /// After a removal request its socket never falls silent: a stanza for every poll.
    flood_after_removal: bool,
    flood: Option<u32>,
    /// Records.
    seen: Vec<Seen>,
    stanzas: Vec<(u32, Node)>,
    removed: Vec<String>,
}

impl Server {
    fn new() -> Server {
        Server {
            root: key(100),
            static_key: key(101),
            wires: BTreeMap::new(),
            phone: phone(1),
            pairings: VecDeque::new(),
            logins: VecDeque::new(),
            removals: VecDeque::new(),
            after_sign: Reply::Usual,
            scan: Some(Scan::Good),
            scan_at: 1,
            scanned: false,
            mute: 0,
            deaf: false,
            chatty: false,
            drop_pairing_at: None,
            flood_after_removal: false,
            flood: None,
            seen: Vec::new(),
            stanzas: Vec::new(),
            removed: Vec::new(),
        }
    }

    fn push(&mut self, socket: u32, node: &Node) {
        let wire = self.wires.get_mut(&socket).unwrap();
        let sealed = wire.transport.as_mut().unwrap().send.encrypt(&frame::pack(&node::encode(node).unwrap())).unwrap();
        wire.outbox.push_back(frame::encode(&sealed).unwrap());
    }

    fn close(&mut self, socket: u32) {
        self.wires.get_mut(&socket).unwrap().closed = true;
    }

    fn logins(&self) -> Vec<&Seen> {
        self.seen.iter().filter(|seen| seen.kind != Kind::Registration).collect()
    }

    fn registrations(&self) -> usize {
        self.seen.iter().filter(|seen| seen.kind == Kind::Registration).count()
    }

    /// One stanza of every kind the module drops, and a server ping.
    fn chatter(&mut self, socket: u32) {
        for tag in ["message", "receipt", "presence", "chatstate", "call", "notification", "ib", "made-up"] {
            self.push(socket, &element(tag, &[("from", server_jid()), ("id", text("chatter-1"))], Content::Bytes(b"chatter".to_vec())));
        }
        self.push(
            socket,
            &element("iq", &[("from", server_jid()), ("type", text("get")), ("xmlns", text("w:stats")), ("id", text("chatter-2"))], Content::None),
        );
        self.ping(socket);
    }

    fn ping(&mut self, socket: u32) {
        let ping = [("from", server_jid()), ("type", text("get")), ("xmlns", text("urn:xmpp:ping")), ("id", text("server-ping"))];
        self.push(socket, &element("iq", &ping, Content::None));
    }

    fn stream_error(&mut self, socket: u32, code: Option<u32>, conflict: Option<&str>) {
        let attrs: Vec<_> = code.iter().map(|code| ("code", text(&code.to_string()))).collect();
        let children = conflict.iter().map(|kind| element("conflict", &[("type", text(kind))], Content::None)).collect();
        self.push(socket, &element("stream:error", &attrs, Content::Nodes(children)));
        self.close(socket);
    }

    /// The `ClientFinish` arrived: the connection is a registration or a login.
    fn accepted(&mut self, socket: u32, client_static: [u8; 32], payload: &[u8]) {
        let mut numbers = BTreeMap::new();
        let mut registration = false;
        for field in Reader::new(payload) {
            match field.unwrap() {
                (19, Value::Bytes(_)) => registration = true,
                (number, Value::Varint(value)) => drop(numbers.insert(number, value)),
                _ => {}
            }
        }
        let number = |field: u32| numbers.get(&field).copied();
        if registration {
            self.seen.push(Seen { socket, kind: Kind::Registration, client_static });
            if self.pairings.pop_front().unwrap_or(Pairing::Refs) == Pairing::Refs {
                let refs = (0..6).map(|n| element("ref", &[], Content::Bytes(format!("ref-{socket}-{n}").into_bytes()))).collect();
                let pair = element("pair-device", &[], Content::Nodes(refs));
                let attrs = [("from", server_jid()), ("xmlns", text("md")), ("id", text("pair-1")), ("type", text("set"))];
                self.push(socket, &element("iq", &attrs, Content::Nodes(vec![pair])));
                if self.chatty {
                    self.chatter(socket);
                }
            }
            return;
        }
        let kind = Kind::Login {
            user: number(1).unwrap(),
            device: number(18).unwrap(),
            lid: number(20) == Some(4),
            counter: number(24).unwrap(),
            attempts: number(16).unwrap(),
            passive: number(3).unwrap(),
            pull: number(33).unwrap(),
        };
        self.seen.push(Seen { socket, kind, client_static });
        match self.logins.pop_front().unwrap_or(Answer::Success) {
            Answer::Success => {
                let attrs = [("t", text("1800000000")), ("lid", text(&format!("{}@lid", self.phone.lid.0))), ("display_name", text("Test Person"))];
                self.push(socket, &element("success", &attrs, Content::None));
                if self.chatty {
                    self.chatter(socket);
                }
            }
            Answer::Failure(reason) => {
                self.push(socket, &element("failure", &[("reason", text(&reason.to_string())), ("location", text(LOCATION))], Content::None));
                self.close(socket);
            }
            Answer::Conflict(kind) => self.stream_error(socket, None, Some(kind)),
            Answer::Code(code) => self.stream_error(socket, Some(code), None),
            Answer::Silent => {}
            Answer::Close => self.close(socket),
        }
    }

    /// A stanza from the module.
    fn stanza(&mut self, socket: u32, node: Node) {
        self.stanzas.push((socket, node.clone()));
        let id = node.text("id").unwrap_or_default().to_string();
        let result = element("iq", &[("from", server_jid()), ("type", text("result")), ("id", text(&id)), ("t", text("1800000001"))], Content::None);
        if node.child("pair-device-sign").is_some() {
            match self.after_sign {
                Reply::Usual => self.stream_error(socket, Some(515), None),
                Reply::Other => self.close(socket),
                Reply::Silent => {}
            }
        } else if node.text("xmlns") == Some("w:p") && !self.deaf {
            self.push(socket, &result);
        } else if let Some(remove) = node.child("remove-companion-device") {
            let Some(Attr::Jid(jid)) = remove.attr("jid") else { panic!("removal without a JID") };
            self.removed.push(jid.to_string());
            match self.removals.pop_front().unwrap_or(Reply::Usual) {
                Reply::Usual => self.push(socket, &result),
                Reply::Other => {
                    let error = element("error", &[("code", text("500")), ("text", text("internal-server-error"))], Content::None);
                    self.push(
                        socket,
                        &element("iq", &[("from", server_jid()), ("type", text("error")), ("id", text(&id))], Content::Nodes(vec![error])),
                    );
                }
                Reply::Silent => {}
            }
            if self.chatty {
                self.chatter(socket);
            }
            if self.flood_after_removal {
                self.flood = Some(socket);
            }
        }
    }

    /// The phone scans the code on screen and the server passes its answer on.
    fn pair_success(&mut self, socket: u32, scan: Scan, qr: &str) {
        let fields: Vec<&str> = qr.split(',').collect();
        let [identity, secret] = [fields[2], fields[3]].map(|field| STANDARD.decode(field).unwrap());
        let details = message(&[(1, Value::Varint(77)), (2, Value::Varint(1_800_000_000)), (3, Value::Varint(5))]);
        let signer = if scan == Scan::WrongSignature { key(999) } else { self.phone.account.clone() };
        let signature = signer.sign(&[&[6, 0][..], &details, &identity].concat(), &[3; 64]);
        let mut signed = message(&[(1, Value::Bytes(&details)), (2, Value::Bytes(&self.phone.account.public)), (3, Value::Bytes(&signature))]);
        let mut mac = Hmac::<Sha256>::new_from_slice(&secret).unwrap();
        mac.update(&signed);
        let mut hmac = mac.finalize().into_bytes().to_vec();
        if scan == Scan::WrongHmac {
            hmac[0] ^= 1;
        }
        if scan == Scan::TooLong {
            signed.resize(480, 0);
        }
        let device_identity = message(&[(1, Value::Bytes(&signed)), (2, Value::Bytes(&hmac))]);
        let ad = |domain, (user, device): DeviceId| Attr::Jid(Jid::Ad { domain, device, user: user.to_string() });
        let mut device = vec![("lid", ad(Domain::Lid, self.phone.lid))];
        if scan != Scan::NoPhoneNumber {
            device.push(("jid", ad(Domain::WhatsApp, self.phone.number)));
        }
        let mut children = vec![
            element("device-identity", &[], Content::Bytes(device_identity)),
            element("device", &device, Content::None),
            element("platform", &[("name", text(PLATFORM_NAME))], Content::None),
            element("jurisdiction", &[("iso", text("PL")), ("cc", text("48"))], Content::None),
        ];
        if scan == Scan::NotMigrated {
            children.push(element("client-props", &[], Content::Bytes(message(&[(1, Value::Varint(0)), (2, Value::Varint(1))]))));
        } else {
            children.push(element("client-props", &[], Content::Bytes(message(&[(1, Value::Varint(1))]))));
        }
        let success = element("pair-success", &[], Content::Nodes(children));
        let attrs = [("from", server_jid()), ("xmlns", text("md")), ("id", text("pair-2")), ("type", text("set"))];
        self.push(socket, &element("iq", &attrs, Content::Nodes(vec![success])));
    }
}

impl Peer for Server {
    fn opened(&mut self, socket: u32) {
        self.wires.insert(socket, Wire { responder: None, transport: None, outbox: VecDeque::new(), closed: false });
    }

    fn sent(&mut self, socket: u32, data: &[u8]) {
        let first = self.wires[&socket].responder.is_none() && self.wires[&socket].transport.is_none();
        let data = if first {
            assert_eq!(data[..4], frame::HEADER);
            &data[4..]
        } else {
            data
        };
        // One frame in one WebSocket message.
        let len = usize::from(data[0]) << 16 | usize::from(data[1]) << 8 | usize::from(data[2]);
        assert_eq!(data.len(), 3 + len);
        let frame = &data[3..];
        if first {
            if self.mute > 0 {
                self.mute -= 1;
                return;
            }
            let chain = cert::tests::chain(&self.root, &self.static_key.public);
            let (responder, hello) = Responder::answer(frame, key(2000 + u64::from(socket)), &self.static_key, &chain);
            let wire = self.wires.get_mut(&socket).unwrap();
            wire.responder = Some(responder);
            wire.outbox.push_back(frame::encode(&hello).unwrap());
        } else if let Some(responder) = self.wires.get_mut(&socket).unwrap().responder.take() {
            let (client_static, payload, transport) = responder.finish(frame).unwrap();
            self.wires.get_mut(&socket).unwrap().transport = Some(transport);
            self.accepted(socket, client_static, &payload);
        } else {
            let plain = self.wires.get_mut(&socket).unwrap().transport.as_mut().unwrap().receive.decrypt(frame).unwrap();
            assert_eq!(plain[0], 0, "the module never compresses");
            self.stanza(socket, node::decode(&plain[1..]).unwrap());
        }
    }

    fn poll(&mut self, socket: u32, now: u64, qr: &[String]) -> Result<Option<Vec<u8>>, ()> {
        let pairing = self.seen.iter().any(|seen| seen.socket == socket && seen.kind == Kind::Registration);
        if pairing && self.drop_pairing_at.is_some_and(|at| now >= at) {
            self.drop_pairing_at = None;
            self.close(socket);
        }
        if let (Some(scan), false, Some(shown)) = (self.scan, self.scanned, qr.last())
            && qr.len() >= self.scan_at
            && shown.starts_with(&format!("ref-{socket}-"))
            && !self.wires[&socket].closed
        {
            self.scanned = true;
            self.pair_success(socket, scan, shown);
        }
        if self.flood == Some(socket) && self.wires[&socket].outbox.is_empty() && !self.wires[&socket].closed {
            self.chatter(socket);
        }
        let wire = self.wires.get_mut(&socket).unwrap();
        match wire.outbox.pop_front() {
            Some(message) => Ok(Some(message)),
            None if wire.closed => Err(()),
            None => Ok(None),
        }
    }
}

const ACCOUNT: &str = "100000000000001@lid";
const SECOND: &str = "100000000000002@lid";

struct World {
    host: Fake<Server>,
    module: Module,
}

fn world() -> World {
    let server = Server::new();
    let root = server.root.public;
    World { host: Fake::new(server), module: Module::new(root) }
}

impl World {
    /// `sign-in()`, as the host runs it; the phone scans the `nth` code of this call.
    fn sign_in_scanning(&mut self, nth: usize) -> Result<Account, Failure> {
        self.host.peer.scanned = false;
        self.host.peer.scan_at = self.host.qr.len() + nth;
        let module = &mut self.module;
        self.host.sign_in(|host| module.sign_in(host))
    }

    fn sign_in(&mut self) -> Result<Account, Failure> {
        self.sign_in_scanning(1)
    }

    /// A second later, with the timer firing when it is set.
    fn tick(&mut self) {
        self.host.clock += 1000;
        if std::mem::take(&mut self.host.timer) {
            self.module.timer(&mut self.host, TIMER);
        }
    }

    fn run(&mut self, seconds: usize) {
        for _ in 0..seconds {
            self.tick();
        }
    }

    /// The daemon restarts: a new module instance over the same stores.
    fn restart(&mut self) {
        self.host.restart();
        self.module = Module::new(self.host.peer.root.public);
    }

    fn restore(&mut self, account: &str) -> Result<(), Failure> {
        self.module.restore(&mut self.host, account)
    }

    fn registry(&mut self) -> Registry {
        Registry::load(&mut self.host)
    }

    /// The slot's generation and the owed generations.
    fn devices(&mut self) -> (Option<u64>, Vec<u64>) {
        let registry = self.registry();
        (registry.slot.map(|slot| slot.generation), registry.owed.iter().map(|owed| owed.generation).collect())
    }

    fn count(&self, wanted: impl Fn(&Event) -> bool) -> usize {
        self.host.events.iter().filter(|event| wanted(event)).count()
    }

    fn opens(&self) -> usize {
        self.count(|event| matches!(event, Event::Open(_)))
    }

    fn sessions(&self) -> Vec<SessionState> {
        let states = self.host.events.iter().filter_map(|event| match event {
            Event::Session(account, state) => Some((account.as_str(), *state)),
            _ => None,
        });
        states.map(|(account, state)| (assert_eq!(account, ACCOUNT), state).1).collect()
    }

    /// T13: no log line has a JID, a ref, a key, the QR text or anything the server sent.
    fn logs_are_clean(&self) {
        let phone = &self.host.peer.phone;
        let mut secret: Vec<String> = vec!["@".into(), "ref-".into(), PLATFORM_NAME.into(), LOCATION.into(), "Test Person".into(), "chatter".into()];
        secret.extend([phone.lid.0, phone.number.0].map(|user| user.to_string()));
        secret.extend(self.host.qr.iter().flat_map(|qr| qr.split(',').filter(|field| field.len() > 1).map(str::to_string)));
        secret.extend(self.host.secrets.values().cloned());
        for line in &self.host.logs {
            assert!(!secret.iter().any(|secret| line.contains(secret.as_str())), "{line}");
        }
    }
}

/// T13: whatever a test did, its log carries nothing of what the server or the phone sent.
impl Drop for World {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.logs_are_clean();
        }
    }
}

/// The socket of the first session after the first sign-in: its pairing was 1, its proof 2.
const SESSION: u32 = 3;

/// The first account linked and its session online.
fn linked() -> World {
    let mut world = self::world();
    world.sign_in().unwrap();
    world.run(3);
    assert_eq!(world.sessions(), [SessionState::Online]);
    world
}

fn platform(result: Result<impl std::fmt::Debug, Failure>) -> &'static str {
    match result {
        Err(Failure::Platform(text)) => text,
        other => panic!("{other:?}"),
    }
}

fn is_ping(node: &Node) -> bool {
    node.text("xmlns") == Some("w:p")
}

// T7: pairing.

#[test]
fn a_scanned_code_links_the_account() {
    let mut world = self::world();
    let account = world.sign_in().unwrap();
    // The id is the LID's user, the name the phone number.
    assert_eq!(account, Account { id: ACCOUNT.into(), display_name: "+48600000001".into() });
    // The QR text: the server's ref, the two public keys, the ADV secret, the platform digit.
    let qr: Vec<&str> = world.host.qr[0].split(',').collect();
    let registration = world.host.peer.seen[0].clone();
    assert_eq!((qr[0], qr[1], qr[4], qr.len()), ("ref-1-0", STANDARD.encode(registration.client_static).as_str(), "9", 5));
    assert_eq!(world.host.qr.len(), 1);
    // The device was fully staged before `pair-device-sign` left: the fourth message of the
    // pairing connection, after the two of the handshake and the answer to `pair-device`.
    let at = |wanted: &dyn Fn(&Event) -> bool, nth: usize| world.host.events.iter().enumerate().filter(|(_, e)| wanted(e)).nth(nth).unwrap().0;
    let staged = [
        at(&|e| *e == Event::StorageSet("registry".into()), 0),
        at(&|e| *e == Event::StorageSet("device/1".into()), 0),
        at(&|e| *e == Event::SecretSet(ACCOUNT.into(), "key-1".into()), 0),
        at(&|e| *e == Event::Send(1), 3),
    ];
    assert!(staged.is_sorted(), "{staged:?}");
    let sign = &world.host.peer.stanzas.iter().find(|(_, node)| node.child("pair-device-sign").is_some()).unwrap().1;
    assert_eq!(sign.child("pair-device-sign").unwrap().child("device-identity").unwrap().text("key-index"), Some("5"));
    // The proving login used the new keys and the client's first-login values.
    let login = world.host.peer.logins()[0].clone();
    assert_eq!(login.client_static, registration.client_static);
    assert_eq!(login.kind, Kind::Login { user: 100_000_000_000_001, device: 7, lid: true, counter: 0, attempts: 0, passive: 1, pull: 1 });
    // Promoted, with the timer set; the session connects on it.
    assert_eq!(world.devices(), (Some(1), vec![]));
    assert!(world.host.timer);
    world.run(3);
    assert_eq!(world.sessions(), [SessionState::Online]);
    let session = world.host.peer.logins()[1].clone();
    assert!(matches!(session.kind, Kind::Login { counter: 1, attempts: 0, lid: true, .. }), "{session:?}");
    world.logs_are_clean();
}

#[test]
fn refs_rotate_and_a_new_connection_brings_new_ones() {
    let mut world = self::world();
    world.host.peer.scan = None;
    let start = world.host.clock;
    // Nobody scans: the sign-in ends when the host's budget does.
    assert_eq!(platform(world.sign_in()), "sign-in cancelled");
    assert!(world.host.clock - start <= 630_100);
    let shown: Vec<u64> = world.host.qr_at.windows(2).map(|pair| pair[1] - pair[0]).collect();
    // The first ref for 60 s, the others for 20 s each, then a second connection at once.
    assert_eq!(shown[..6], [60_000, 20_000, 20_000, 20_000, 20_000, 20_000]);
    let fields = |n: usize| world.host.qr[n].split(',').map(str::to_string).collect::<Vec<_>>();
    assert_eq!((fields(0)[0].as_str(), fields(5)[0].as_str(), fields(6)[0].as_str()), ("ref-1-0", "ref-1-5", "ref-2-0"));
    // Only the ref changes within a connection; the next one has the same keys and a new secret.
    assert_eq!(fields(0)[1..], fields(5)[1..]);
    assert_eq!(fields(0)[1..3], fields(6)[1..3]);
    assert_ne!(fields(0)[3], fields(6)[3]);
    assert!(world.host.peer.registrations() >= 3);
    // The client ping went out while a code was shown.
    assert!(world.host.peer.stanzas.iter().any(|(socket, node)| *socket == 1 && is_ping(node)));
    assert_eq!(world.count(|event| matches!(event, Event::StorageSet(_) | Event::SecretSet(..))), 0);
    assert!(!world.host.timer);
    world.logs_are_clean();
}

#[test]
fn a_wrong_answer_from_the_phone_stores_nothing() {
    for scan in [Scan::WrongHmac, Scan::WrongSignature, Scan::NoPhoneNumber, Scan::NotMigrated, Scan::TooLong] {
        let mut world = self::world();
        world.host.peer.scan = Some(scan);
        platform(world.sign_in());
        // Only a wrong HMAC and a wrong account signature get the client's error answer.
        let errors: Vec<_> = world.host.peer.stanzas.iter().filter(|(_, node)| node.text("type") == Some("error")).collect();
        if matches!(scan, Scan::WrongHmac | Scan::WrongSignature) {
            let error = errors[0].1.child("error").unwrap();
            assert_eq!((errors.len(), error.text("text"), error.text("code")), (1, Some("not-authorized"), Some("401")));
        } else {
            assert!(errors.is_empty());
        }
        assert!(!world.host.peer.stanzas.iter().any(|(_, node)| node.child("pair-device-sign").is_some()));
        assert!(world.host.storage.is_empty() && world.host.secrets.is_empty());
        assert_eq!(world.host.peer.logins().len(), 0);
        world.logs_are_clean();
    }
}

/// Every socket operation fails from the first one after `nth` events of the kind `wanted`.
fn fail_after(world: &mut World, error: NetError, nth: usize, wanted: fn(&Event) -> bool) {
    world.host.net_error = error;
    world.host.net_fails_when = Some(Box::new(move |events| events.iter().filter(|event| wanted(event)).count() >= nth));
}

#[test]
fn a_cancel_before_the_scan_leaves_nothing() {
    let mut world = self::world();
    world.host.peer.scan = None;
    fail_after(&mut world, NetError::Blocked, 1, |event| *event == Event::Qr);
    assert_eq!(platform(world.sign_in()), "sign-in cancelled");
    // No further I/O after the refused operation, and nothing stored.
    let refused = world.host.events.iter().rposition(|event| *event == Event::Qr).unwrap();
    assert_eq!(world.host.events[refused + 1..], [Event::Receive(1)]);
    assert!(world.host.storage.is_empty() && !world.host.timer);
}

#[test]
fn a_cancel_between_staging_and_the_answer_sends_nothing() {
    let mut world = self::world();
    fail_after(&mut world, NetError::Blocked, 1, |event| matches!(event, Event::SecretSet(..)));
    assert_eq!(platform(world.sign_in()), "sign-in cancelled");
    assert!(!world.host.peer.stanzas.iter().any(|(_, node)| node.child("pair-device-sign").is_some()));
    // The staged record is gone: secret, blob and entry.
    assert!(world.host.secrets.is_empty() && !world.host.storage.contains_key("device/1"));
    assert_eq!(world.registry(), Registry { last_generation: 1, ..Registry::default() });
    assert!(!world.host.timer);
}

/// A sign-in that is cancelled right after `pair-device-sign` left.
fn cancelled_after_the_answer(world: &mut World) {
    let sends = world.count(|event| matches!(event, Event::Send(_)));
    world.host.net_error = NetError::Blocked;
    world.host.net_fails_when = Some(Box::new(move |events| {
        let staged = events.iter().rposition(|event| matches!(event, Event::SecretSet(..)));
        let sent = events.iter().filter(|event| matches!(event, Event::Send(_))).count();
        // The answer left, and the wait for the server's restart began.
        staged.is_some_and(|staged| {
            sent > sends && events[staged..].iter().any(|e| matches!(e, Event::Send(_))) && matches!(events.last(), Some(Event::Receive(_)))
        })
    }));
    assert_eq!(platform(world.sign_in()), "sign-in cancelled");
    world.host.net_fails_when = None;
}

#[test]
fn a_cancel_after_the_answer_leaves_the_device_owed_and_the_timer_removes_it() {
    let mut world = self::world();
    cancelled_after_the_answer(&mut world);
    assert!(world.host.peer.stanzas.iter().any(|(_, node)| node.child("pair-device-sign").is_some()));
    assert_eq!(world.devices(), (None, vec![1]));
    assert!(world.host.timer);
    // The timer logs in with that device's keys, removes it, and deletes entry, blob and secret.
    let opens = world.opens();
    world.run(3);
    let login = world.host.peer.logins()[0].clone();
    assert_eq!(login.client_static, world.host.peer.seen[0].client_static);
    assert_eq!(world.host.peer.removed, ["100000000000001:7@lid"]);
    assert_eq!(world.devices(), (None, vec![]));
    assert!(world.host.secrets.is_empty() && !world.host.storage.contains_key("device/1"));
    // Its login took more than one tick and kept its one connection across them.
    assert_eq!(world.opens(), opens + 1);
    // No session was ever reported for it, and the timer has nothing left to do.
    assert!(world.sessions().is_empty());
    world.run(2);
    assert!(!world.host.timer);
    world.logs_are_clean();
}

#[test]
fn only_a_login_proves_the_new_device() {
    for after in [Reply::Usual, Reply::Other, Reply::Silent] {
        let begin = |logins: &[Answer]| {
            let mut world = self::world();
            world.host.peer.after_sign = after;
            world.host.peer.logins = logins.iter().copied().collect();
            world
        };
        // `<success>`: the sign-in succeeds, after 515 and after a plain close alike.
        let mut world = begin(&[Answer::Success]);
        world.sign_in().unwrap();
        assert_eq!(world.devices(), (Some(1), vec![]));
        // The stages are logged, with what followed the answer: nothing, a stream error, the end.
        let logged = |world: &World, start: &str| world.host.logs.iter().filter(|line| line.starts_with(start)).count();
        assert_eq!(logged(&world, "handshake finished; server hello bytes: ["), 2);
        assert_eq!(logged(&world, "pair-device received; refs, ms: [6, "), 1);
        assert_eq!(logged(&world, "pair-success received"), 1);
        let how = match after {
            Reply::Usual => "[1, 515, ",
            Reply::Other => "[2, 0, ",
            Reply::Silent => "[0, 0, ",
        };
        assert_eq!(logged(&world, &format!("after pair-device-sign; how, code, ms: {how}")), 1);
        // Refused as Removed, by LID and then by phone number: the staged device is deleted.
        let mut world = begin(&[Answer::Failure(401), Answer::Failure(401)]);
        assert_eq!(platform(world.sign_in()), "the phone did not finish linking; try again");
        assert_eq!(world.host.logs.iter().filter(|line| *line == "the proving login was ended; code: [401]").count(), 1);
        let logins = world.host.peer.logins();
        assert!(matches!(logins[0].kind, Kind::Login { user: 100_000_000_000_001, lid: true, .. }));
        assert!(matches!(logins[1].kind, Kind::Login { user: 48_600_000_001, device: 7, lid: false, .. }));
        assert_eq!(world.devices(), (None, vec![]));
        assert!(world.host.secrets.is_empty() && !world.host.storage.contains_key("device/1") && !world.host.timer);
        // The retry by phone number can succeed.
        let mut world = begin(&[Answer::Failure(403), Answer::Success]);
        world.sign_in().unwrap();
        assert_eq!(world.devices(), (Some(1), vec![]));
        // No answer: unknown, the device stays owed.
        let mut world = begin(&[Answer::Silent]);
        let start = world.host.clock;
        assert_eq!(platform(world.sign_in()), "WhatsApp did not confirm the new device; try again");
        assert!(world.host.clock - start <= 10_000 + 20_100);
        assert_eq!(world.devices(), (None, vec![1]));
        assert!(world.host.timer);
        world.logs_are_clean();
    }
}

#[test]
fn a_stalled_server_ends_the_sign_in_before_the_first_code_within_18_s() {
    for stall in 0..3 {
        let mut world = self::world();
        // A staged device is left over from an abandoned sign-in.
        cancelled_after_the_answer(&mut world);
        let (logins, start) = (world.host.peer.logins().len(), world.host.clock);
        world.host.open_ms = 9_000;
        match stall {
            0 => world.host.peer.mute = 1,
            1 => world.host.peer.pairings = [Pairing::Silent].into(),
            _ => world.host.open_errors = [NetError::Failed].into(),
        }
        assert_eq!(platform(world.sign_in()), "WhatsApp did not answer in time; try again");
        assert!(world.host.clock - start <= 18_100, "{}", world.host.clock - start);
        // No removal, and no work for the owed device at all, during the sign-in.
        assert_eq!((world.host.peer.logins().len(), world.host.peer.removed.len(), world.host.qr.len()), (logins, 0, 1));
        assert_eq!(world.devices(), (None, vec![1]));
    }
}

#[test]
fn a_lost_pairing_connection_is_replaced_three_times_at_most() {
    // The replacement brings a code that works.
    let mut world = self::world();
    world.host.peer.drop_pairing_at = Some(world.host.clock + 5_000);
    world.sign_in_scanning(2).unwrap();
    assert_eq!((world.host.peer.registrations(), world.host.qr.len()), (2, 2));
    assert_eq!(world.host.qr_at[1] - world.host.qr_at[0], 6_000);

    // Three replacements that complete the handshake and bring no `pair-device` end the sign-in:
    // pauses of 1, 2 and 5 s and 15 s for each attempt.
    let mut world = self::world();
    world.host.peer.scan = None;
    let dropped = world.host.clock + 5_000;
    world.host.peer.drop_pairing_at = Some(dropped);
    world.host.peer.pairings = [Pairing::Refs, Pairing::Silent, Pairing::Silent, Pairing::Silent].into();
    assert_eq!(platform(world.sign_in()), "the connection to WhatsApp was lost; try again");
    assert_eq!(world.host.peer.registrations(), 4);
    let took = world.host.clock - dropped;
    assert!((53_000..53_500).contains(&took), "{took}");
    assert_eq!(world.host.opened_at[1..].iter().map(|at| (at - dropped) / 1000).collect::<Vec<_>>(), [1, 18, 38]);
    world.logs_are_clean();
}

#[test]
fn one_account_at_a_time() {
    let refused = "only one WhatsApp account can be connected for now; remove the current one first";
    let second = |world: &mut World| {
        world.host.peer.phone = phone(2);
        let (writes, stanzas) = (world.count(|event| matches!(event, Event::StorageSet(_) | Event::SecretSet(..))), world.host.peer.stanzas.len());
        let result = world.sign_in();
        if result.is_err() {
            // Nothing stored, and no stanza but the answer to `pair-device`.
            assert_eq!(world.count(|event| matches!(event, Event::StorageSet(_) | Event::SecretSet(..))), writes);
            assert_eq!(world.host.peer.stanzas.len(), stanzas + 1);
            assert_eq!(world.devices(), (Some(1), vec![]));
        }
        result
    };
    // This instance signed the first account in.
    let mut world = self::world();
    world.sign_in().unwrap();
    assert_eq!(platform(second(&mut world)), refused);
    // The core confirmed it, and a fresh instance never restored it: its secret is there.
    world.restart();
    world.restore(ACCOUNT).unwrap();
    assert!(world.registry().slot.unwrap().confirmed);
    world.restart();
    assert_eq!(platform(second(&mut world)), refused);
    // This instance restored it: it never gives way, whatever a secret read says.
    world.restart();
    world.restore(ACCOUNT).unwrap();
    world.host.secrets_unreadable = true;
    assert_eq!(platform(second(&mut world)), refused);
    world.host.secrets_unreadable = false;
    // Confirmed, not restored in this instance, and its secret is gone: the core removed the
    // account while the module was off. It gives way and its device is owed.
    world.restart();
    world.host.secrets.clear();
    assert_eq!(second(&mut world).unwrap().id, SECOND);
    assert_eq!(world.devices(), (Some(2), vec![1]));

    // Never confirmed: it gives way too.
    let mut world = self::world();
    world.sign_in().unwrap();
    world.restart();
    assert_eq!(second(&mut world).unwrap().id, SECOND);
    assert_eq!(world.devices(), (Some(2), vec![1]));
    world.logs_are_clean();
}

#[test]
fn linking_the_connected_account_again() {
    // A sign-in abandoned at any step before promotion keeps the old device current, and its
    // session reconnects afterwards.
    for step in 0..3 {
        let mut world = linked();
        let old = world.host.peer.seen[0].client_static;
        match step {
            0 => fail_after(&mut world, NetError::Blocked, 2, |event| *event == Event::Qr),
            1 => fail_after(&mut world, NetError::Blocked, 2, |event| matches!(event, Event::SecretSet(..))),
            _ => world.host.peer.logins = [Answer::Silent].into(),
        }
        if step == 0 {
            world.host.peer.scan = None;
        }
        platform(world.sign_in());
        world.host.net_fails_when = None;
        assert_eq!(world.registry().slot.unwrap().generation, 1);
        // The session's connection dropped meanwhile.
        world.host.peer.close(SESSION);
        world.run(5);
        assert_eq!(world.sessions(), [SessionState::Online, SessionState::Offline, SessionState::Online]);
        let last = world.host.peer.logins().into_iter().rfind(|login| matches!(login.kind, Kind::Login { counter: 2, .. })).unwrap().clone();
        assert_eq!(last.client_static, old);
        assert_eq!(world.host.peer.removed.len(), usize::from(step == 2));
    }
    // On success the old device is owed and the timer removes it, with its own keys.
    let mut world = linked();
    let old = world.host.peer.seen[0].client_static;
    world.sign_in().unwrap();
    assert_eq!(world.devices(), (Some(2), vec![1]));
    let before = world.host.events.len();
    world.tick();
    // The first tick closes the old session's socket.
    assert_eq!(world.host.events[before], Event::Close(SESSION));
    world.run(6);
    assert_eq!(world.devices(), (Some(2), vec![]));
    let remover = world.host.peer.stanzas.iter().find(|(_, node)| node.child("remove-companion-device").is_some()).unwrap().0;
    assert_eq!(world.host.peer.seen.iter().find(|seen| seen.socket == remover).unwrap().client_static, old);
    assert!(!world.host.storage.contains_key("device/1") && world.host.storage.contains_key("device/2"));
    assert_eq!(world.sessions().last(), Some(&SessionState::Online));
    world.logs_are_clean();
}

#[test]
fn a_removal_that_is_refused_or_unanswered_is_tried_three_times() {
    let mut world = linked();
    world.sign_in().unwrap();
    world.host.peer.removals = [Reply::Other, Reply::Silent, Reply::Other].into();
    let start = world.host.clock;
    world.run(10);
    assert_eq!((world.host.peer.removed.len(), world.registry().owed[0].attempts), (1, 1));
    world.run(60);
    assert_eq!((world.host.peer.removed.len(), world.registry().owed[0].attempts), (2, 2));
    world.run(65);
    // The third failure gives the device up: entry, blob and secret go, with the fixed line.
    assert_eq!((world.host.peer.removed.len(), world.devices()), (3, (Some(2), vec![])));
    assert!(!world.host.storage.contains_key("device/1") && !world.host.secrets.contains_key(&(ACCOUNT.to_string(), "key-1".to_string())));
    assert_eq!(world.host.logs.iter().filter(|line| line.contains("could not be removed")).count(), 1);
    // The attempts were a minute apart.
    let removals: Vec<u64> =
        world.host.peer.seen.iter().filter(|seen| seen.client_static == world.host.peer.seen[0].client_static).map(|s| s.socket.into()).collect();
    let at: Vec<u64> = removals[3..].iter().map(|socket| (world.host.opened_at[*socket as usize - 1] - start) / 1000).collect();
    assert_eq!(at.len(), 3);
    assert!(at[1] - at[0] >= 60 && at[2] - at[1] >= 60, "{at:?}");
    world.logs_are_clean();
}

#[test]
fn other_traffic_does_not_stretch_the_time_a_removal_has() {
    let mut world = linked();
    world.sign_in().unwrap();
    world.host.peer.removals = [Reply::Silent].into();
    world.host.peer.flood_after_removal = true;
    world.run(10);
    // The request went out once, no answer came in 3 s, and the stanzas that kept arriving did
    // not keep the attempt open.
    assert_eq!((world.host.peer.removed.len(), world.registry().owed[0].attempts), (1, 1));
}

#[test]
fn a_timeout_on_the_sessions_socket_ends_the_ticks_network_part() {
    let mut world = linked();
    // A second device: the first one is owed, and the new session is not connected yet.
    world.sign_in().unwrap();
    assert_eq!(world.devices(), (Some(2), vec![1]));
    let sends = world.count(|event| matches!(event, Event::Send(_)));
    world.host.net_error = NetError::Timeout;
    // The `ClientHello` still goes out; the `ClientFinish` meets the timeout.
    world.host.net_fails_when = Some(Box::new(move |events| events.iter().filter(|event| matches!(event, Event::Send(_))).count() > sends + 1));
    // The first tick opens the session's socket, the second one meets the timeout.
    world.tick();
    let opens = world.opens();
    world.tick();
    // The owed device was not tried in that call: no socket was opened for it and no attempt used.
    assert_eq!((world.opens(), world.registry().owed[0].attempts), (opens, 0));
}

#[test]
fn a_timeout_met_outside_a_tick_does_not_hold_the_next_tick_back() {
    let mut world = linked();
    world.sign_in().unwrap();
    let sends = world.count(|event| matches!(event, Event::Send(_)));
    world.host.net_error = NetError::Timeout;
    world.host.net_fails_when = Some(Box::new(move |events| events.iter().filter(|event| matches!(event, Event::Send(_))).count() > sends + 1));
    world.tick();
    // The timeout is met in a restore, not in a tick.
    let _ = world.restore(ACCOUNT);
    world.host.net_fails_when = None;
    let opens = world.opens();
    world.tick();
    // The owed device is tried: a socket is opened for it.
    assert_eq!(world.opens(), opens + 1);
}

#[test]
fn a_removal_that_could_not_be_stored_is_stored_on_a_later_tick() {
    let mut world = linked();
    let socket = world.host.peer.seen.last().unwrap().socket;
    world.host.storage_fails = true;
    world.host.peer.stream_error(socket, None, Some("device_removed"));
    world.tick();
    assert_eq!(world.sessions().last(), Some(&SessionState::AuthRequired));
    assert!(!state::load_device(&mut world.host, ACCOUNT, 1).unwrap().revoked);
    // The store works again: the next tick writes what the server said.
    world.host.storage_fails = false;
    world.tick();
    assert!(state::load_device(&mut world.host, ACCOUNT, 1).unwrap().revoked);
    let opens = world.opens();
    world.restart();
    assert!(matches!(world.restore(ACCOUNT), Err(Failure::AuthRequired(_))));
    assert_eq!(world.opens(), opens);
}

// T6: the state across crashes and the owed list.

#[test]
fn a_crash_at_any_write_leaves_one_device_current_and_the_other_owed() {
    let mut whole = linked();
    let writes =
        |world: &World| world.count(|e| matches!(e, Event::StorageSet(_) | Event::StorageDelete(_) | Event::SecretSet(..) | Event::SecretDelete(..)));
    let before = writes(&whole);
    whole.sign_in().unwrap();
    let total = writes(&whole) - before;
    assert!(total >= 5);
    for survive in 0..=total {
        let mut world = linked();
        world.host.writes_left = Some(survive);
        world.sign_in().ok();
        // The process died there; a new instance ticks.
        world.host.writes_left = None;
        world.restart();
        world.module.timer(&mut world.host, TIMER);
        let (slot, owed) = world.devices();
        match slot {
            Some(1) => assert!(owed.is_empty() && survive == 0 || owed == [2], "{survive}: {owed:?}"),
            Some(2) => assert_eq!(owed, [1], "{survive}"),
            other => panic!("{survive}: {other:?}"),
        }
        // Whichever device is current can be restored.
        world.restore(ACCOUNT).unwrap();
    }
}

#[test]
fn nothing_is_removed_from_an_unreadable_store() {
    // The registry reads as nothing: no removal, no socket, and `restore` deletes nothing.
    let mut world = linked();
    world.sign_in().unwrap();
    world.restart();
    world.host.storage_unreadable = true;
    let events = world.host.events.len();
    assert!(matches!(world.restore(ACCOUNT), Err(Failure::AuthRequired(_))));
    world.module.timer(&mut world.host, TIMER);
    world.run(5);
    assert_eq!(world.host.events.len(), events);
    // The secrets cannot be read: the current device is not usable now, and is not touched.
    world.host.storage_unreadable = false;
    world.host.secrets_unreadable = true;
    world.restart();
    assert!(matches!(world.restore(ACCOUNT), Err(Failure::AuthRequired(_))));
    world.run(200);
    // The owed device's three attempts failed on its unreadable secret; nothing was sent.
    assert_eq!((world.host.peer.removed.len(), world.devices()), (0, (Some(2), vec![])));
    assert!(world.host.storage.contains_key("device/2") && world.host.secrets.contains_key(&(ACCOUNT.to_string(), "key-2".to_string())));
    assert_eq!(world.count(|event| *event == Event::SecretDelete(ACCOUNT.into(), "key-2".into())), 0);
    world.host.secrets_unreadable = false;
    world.restart();
    world.restore(ACCOUNT).unwrap();
}

#[test]
fn an_owed_device_the_server_does_not_know_needs_no_removal() {
    let mut world = self::world();
    cancelled_after_the_answer(&mut world);
    // The LID login is refused, and the retry by phone number too, before the entry is judged.
    world.host.peer.logins = [Answer::Failure(401), Answer::Failure(401)].into();
    world.run(6);
    let logins = world.host.peer.logins();
    assert!(matches!(logins[0].kind, Kind::Login { lid: true, .. }) && matches!(logins[1].kind, Kind::Login { lid: false, .. }));
    assert_eq!((world.devices(), world.host.peer.removed.len()), ((None, vec![]), 0));
    assert!(world.host.secrets.is_empty() && world.host.logs.iter().all(|line| !line.contains("could not be removed")));

    // The retry can succeed, and then the device is removed.
    let mut world = self::world();
    cancelled_after_the_answer(&mut world);
    world.host.peer.logins = [Answer::Failure(403), Answer::Success].into();
    world.run(6);
    assert_eq!((world.devices(), world.host.peer.removed.len()), ((None, vec![]), 1));
}

#[test]
fn a_temporary_ban_does_not_use_up_an_owed_removal() {
    let mut world = self::world();
    cancelled_after_the_answer(&mut world);
    world.host.peer.logins = [Answer::Failure(402)].into();
    let start = world.host.clock;
    world.run(5);
    assert_eq!((world.host.peer.logins().len(), world.registry().owed[0].attempts), (1, 0));
    // The next attempt is 900 s later.
    world.run(890);
    assert_eq!(world.host.peer.logins().len(), 1);
    world.run(15);
    assert_eq!((world.devices(), world.host.peer.removed.len()), ((None, vec![]), 1));
    let again = (world.host.opened_at.last().unwrap() - start) / 1000;
    assert!((900..=903).contains(&again), "{again}");
}

// T8: the session.

#[test]
fn restore_answers_ok_only_after_success() {
    let mut world = self::world();
    world.sign_in().unwrap();
    world.restart();
    // Another account, or none at all: `auth-required`, and nothing is deleted.
    assert!(matches!(world.restore(SECOND), Err(Failure::AuthRequired(_))));
    let opens = world.opens();
    world.restore(ACCOUNT).unwrap();
    assert_eq!((world.opens(), world.sessions()), (opens + 1, vec![SessionState::Online]));
    assert!(world.registry().slot.unwrap().confirmed && world.host.timer);
    // The login payload: the LID identity, the counter of the device, the client's passive and pull.
    let login = world.host.peer.logins()[1].clone();
    assert_eq!(login.kind, Kind::Login { user: 100_000_000_000_001, device: 7, lid: true, counter: 1, attempts: 0, passive: 1, pull: 1 });
    // Online already: `Ok` at once.
    world.restore(ACCOUNT).unwrap();
    assert_eq!(world.opens(), opens + 1);
    // No reply to `<success>`, no `<active/>`, nothing but pings over half a minute.
    world.run(40);
    let sent: Vec<_> = world.host.peer.stanzas.iter().filter(|(socket, _)| *socket == login.socket).collect();
    assert!(!sent.is_empty() && sent.iter().all(|(_, node)| is_ping(node)), "{sent:?}");
    assert_eq!(world.count(|event| matches!(event, Event::StorageDelete(_) | Event::SecretDelete(..))), 0);
    world.logs_are_clean();
}

#[test]
fn a_removed_device_needs_a_new_code_also_after_a_restart() {
    let cases: [&[Answer]; 6] = [
        &[Answer::Failure(401), Answer::Failure(401)],
        &[Answer::Failure(403), Answer::Failure(403)],
        &[Answer::Failure(400), Answer::Failure(406)],
        &[Answer::Failure(406)],
        &[Answer::Conflict("device_removed")],
        &[Answer::Code(516)],
    ];
    for answers in cases {
        let mut world = self::world();
        world.sign_in().unwrap();
        world.restart();
        world.host.peer.logins = answers.iter().copied().collect();
        assert!(matches!(world.restore(ACCOUNT), Err(Failure::AuthRequired(_))), "{answers:?}");
        assert_eq!(world.sessions(), [SessionState::AuthRequired]);
        // The refused LID login was retried by phone number first, where the client does.
        let logins = world.host.peer.logins();
        assert_eq!(logins.len(), 1 + answers.len());
        assert!(matches!(logins.last().unwrap().kind, Kind::Login { lid, .. } if lid == (answers.len() == 1)));
        // No reconnect, in this instance and after a restart: the state says `revoked`.
        let opens = world.opens();
        world.run(30);
        assert!(matches!(world.restore(ACCOUNT), Err(Failure::AuthRequired(_))));
        world.restart();
        assert!(matches!(world.restore(ACCOUNT), Err(Failure::AuthRequired(_))));
        world.run(30);
        assert_eq!(world.opens(), opens);
        world.logs_are_clean();
    }
}

#[test]
fn a_refused_lid_login_is_retried_by_phone_number() {
    let mut world = self::world();
    world.sign_in().unwrap();
    world.restart();
    world.host.peer.logins = [Answer::Failure(401), Answer::Success].into();
    world.restore(ACCOUNT).unwrap();
    let logins = world.host.peer.logins();
    assert!(matches!(logins[2].kind, Kind::Login { user: 48_600_000_001, device: 7, lid: false, counter: 1, .. }));

    // With less than 12 s of the attempt left the retry is the next attempt's first step, at once.
    let mut world = self::world();
    world.sign_in().unwrap();
    world.restart();
    world.host.open_ms = 9_000;
    world.host.peer.logins = [Answer::Failure(401), Answer::Success].into();
    assert_eq!(platform(world.restore(ACCOUNT)), "WhatsApp cannot be reached now");
    assert_eq!(world.host.peer.logins().len(), 2);
    world.host.open_ms = 0;
    world.run(3);
    assert!(matches!(world.host.peer.logins()[2].kind, Kind::Login { lid: false, .. }));
    assert_eq!(world.sessions(), [SessionState::Online]);
}

#[test]
fn a_stopped_session_does_not_reconnect_and_does_not_ask_for_a_code() {
    for answer in [Answer::Failure(405), Answer::Failure(409), Answer::Conflict("replaced")] {
        let mut world = self::world();
        world.sign_in().unwrap();
        world.restart();
        world.host.peer.logins = [answer].into();
        let stopped = platform(world.restore(ACCOUNT));
        assert!(stopped.contains("restart open_mess"));
        let opens = world.opens();
        assert_eq!(platform(world.restore(ACCOUNT)), stopped);
        world.run(1000);
        assert_eq!((world.opens(), world.sessions()), (opens, vec![SessionState::Offline]));
        assert!(!state::load_device(&mut world.host, ACCOUNT, 1).unwrap().revoked);
        // Until the daemon restarts.
        world.restart();
        world.restore(ACCOUNT).unwrap();
    }
    // The same for a session that was online.
    let mut world = linked();
    world.host.peer.stream_error(SESSION, None, Some("replaced"));
    let opens = world.opens();
    world.run(1000);
    assert_eq!((world.opens(), world.sessions()), (opens, vec![SessionState::Online, SessionState::Offline]));
    world.logs_are_clean();
}

#[test]
fn reconnects_back_off() {
    let mut world = self::world();
    world.sign_in().unwrap();
    world.restart();
    world.host.peer.logins = [Answer::Close; 6].into();
    let opens = world.opens();
    assert_eq!(platform(world.restore(ACCOUNT)), "WhatsApp cannot be reached now");
    // While the backoff runs `restore` answers without touching the network.
    let events = world.host.events.len();
    assert_eq!(platform(world.restore(ACCOUNT)), "WhatsApp cannot be reached now");
    assert_eq!(world.host.events[events..], [Event::Timer(TIMER)]);
    world.run(40);
    assert_eq!(world.sessions(), [SessionState::Offline, SessionState::Online]);
    // Fibonacci steps with up to 10% on top, seen at the timer's one-second grain.
    let at = &world.host.opened_at[opens..];
    let gaps: Vec<u64> = at.windows(2).map(|pair| (pair[1] - pair[0]) / 1000).collect();
    for (gap, step) in gaps.iter().zip([1, 1, 2, 3, 5, 8]) {
        assert!((step..=step + 2).contains(gap), "{gaps:?}");
    }
    assert_eq!(gaps.len(), 6);

    // A temporary ban is asked about again 900 s later.
    let mut world = self::world();
    world.sign_in().unwrap();
    world.restart();
    world.host.peer.logins = [Answer::Failure(402)].into();
    assert_eq!(platform(world.restore(ACCOUNT)), "WhatsApp cannot be reached now");
    let opens = world.opens();
    world.run(899);
    assert_eq!(world.opens(), opens);
    world.run(3);
    assert_eq!((world.opens(), world.sessions()), (opens + 1, vec![SessionState::Offline, SessionState::Online]));
    world.logs_are_clean();
}

#[test]
fn the_client_ping_and_the_dead_socket_rule() {
    let mut world = linked();
    let start = world.host.clock;
    let pings = |world: &World| world.host.peer.stanzas.iter().filter(|(_, node)| is_ping(node)).count();
    world.run(13);
    assert_eq!(pings(&world), 0);
    // After 15 to 30 s of silence, and again that long after its answer.
    world.run(18);
    assert_eq!(pings(&world), 1);
    let ping = world.host.peer.stanzas.iter().find(|(_, node)| is_ping(node)).unwrap().1.clone();
    assert_eq!(ping.attrs.iter().map(|(key, _)| key.as_str()).collect::<Vec<_>>(), ["id", "type", "xmlns", "to"]);
    world.run(31);
    assert_eq!(pings(&world), 2);
    // A ping that gets no answer: the socket is closed as dead 20 s later, then reconnected.
    world.host.peer.deaf = true;
    while pings(&world) < 3 {
        world.tick();
    }
    world.run(19);
    assert_eq!((pings(&world), world.sessions()), (3, vec![SessionState::Online]));
    world.run(2);
    assert_eq!(world.sessions(), [SessionState::Online, SessionState::Offline]);
    assert_eq!(world.count(|event| *event == Event::Close(SESSION)), 1);
    world.host.peer.deaf = false;
    world.run(5);
    assert_eq!(world.sessions(), [SessionState::Online, SessionState::Offline, SessionState::Online]);
    assert!(world.host.clock - start < 130_000);
}

#[test]
fn a_server_ping_is_answered() {
    let mut world = linked();
    world.host.peer.ping(SESSION);
    world.tick();
    let pong = &world.host.peer.stanzas.last().unwrap().1;
    // `type` and `to`, no `id`.
    assert_eq!(pong.attrs, [("type".to_string(), text("result")), ("to".to_string(), server_jid())]);
    assert_eq!(pong.content, Content::None);
}

#[test]
fn a_silent_server_costs_no_more_than_the_limits() {
    let mut world = self::world();
    world.sign_in().unwrap();
    world.restart();
    world.host.open_ms = 10_000;
    world.host.peer.logins = [Answer::Silent, Answer::Silent].into();
    // `restore`: 20 s from just before the open.
    let start = world.host.clock;
    assert_eq!(platform(world.restore(ACCOUNT)), "WhatsApp cannot be reached now");
    assert!(world.host.clock - start <= 20_100, "{}", world.host.clock - start);
    // A tick: the one open and nothing more; the ticks after it only poll.
    let mut longest = 0;
    for _ in 0..40 {
        let before = world.host.clock;
        world.tick();
        longest = longest.max(world.host.clock - before - 1000);
    }
    assert_eq!(longest, 10_000);
    assert_eq!(world.host.peer.logins().len(), 4);
}

#[test]
fn a_timeout_ends_the_calls_network_part_at_once() {
    let mut world = self::world();
    world.sign_in().unwrap();
    world.restart();
    let sends = world.count(|event| matches!(event, Event::Send(_)));
    world.host.net_error = NetError::Timeout;
    world.host.net_fails_when = Some(Box::new(move |events| events.iter().filter(|event| matches!(event, Event::Send(_))).count() > sends));
    assert_eq!(platform(world.restore(ACCOUNT)), "WhatsApp cannot be reached now");
    // The send that timed out was the call's last socket operation; the socket is dropped.
    let open = world.host.events.iter().rposition(|event| matches!(event, Event::Open(_))).unwrap();
    assert_eq!(
        world.host.events[open..],
        [Event::Open(3), Event::Send(3), Event::Close(3), Event::Session(ACCOUNT.into(), SessionState::Offline), Event::Timer(TIMER)]
    );
}

#[test]
fn restore_takes_over_a_login_the_timer_began() {
    let mut world = self::world();
    world.sign_in().unwrap();
    world.restart();
    world.host.peer.logins = [Answer::Close].into();
    platform(world.restore(ACCOUNT));
    // The timer begins the next attempt: its open is the tick's whole step.
    let opens = world.opens();
    while world.opens() == opens {
        world.tick();
    }
    assert_eq!(world.sessions(), [SessionState::Offline]);
    // `restore` opens no second socket and answers by that login.
    world.restore(ACCOUNT).unwrap();
    assert_eq!((world.opens(), world.sessions()), (opens + 1, vec![SessionState::Offline, SessionState::Online]));
}

// T9: the outbound allow-list.

/// Whether a stanza the module sent is one of the table of spec 11, attribute for attribute.
fn allowed(node: &Node) -> bool {
    let keys: Vec<&str> = node.attrs.iter().map(|(key, _)| key.as_str()).collect();
    let to_server = node.attr("to") == Some(&server_jid());
    let child = node.children().first();
    let child_keys: Vec<&str> = child.iter().flat_map(|child| child.attrs.iter().map(|(key, _)| key.as_str())).collect();
    if node.tag != "iq" || node.children().len() > 1 {
        return false;
    }
    match (node.text("type"), keys.as_slice(), child.map(|child| child.tag.as_str())) {
        (Some("result"), ["id", "to", "type"], None) => to_server,
        (Some("result"), ["type", "to"], None) => to_server,
        (Some("result"), ["id", "to", "type"], Some("pair-device-sign")) => {
            let identity = child.unwrap().children();
            to_server && child_keys.is_empty() && identity.len() == 1 && identity[0].tag == "device-identity" && identity[0].bytes().is_some()
        }
        (Some("error"), ["id", "to", "type"], Some("error")) => {
            to_server && child_keys == ["text", "code"] && child.unwrap().text("code") == Some("401")
        }
        (Some("get"), ["id", "type", "xmlns", "to"], None) => to_server && is_ping(node),
        (Some("set"), ["to", "type", "id", "xmlns"], Some("remove-companion-device")) => {
            to_server
                && node.text("xmlns") == Some("md")
                && child_keys == ["jid", "reason"]
                && child.unwrap().text("reason") == Some("user_initiated")
        }
        _ => false,
    }
}

#[test]
fn nothing_outside_the_allow_list_is_ever_sent() {
    let mut world = self::world();
    world.host.peer.chatty = true;
    // Pairing, with a wrong answer first, then a good one.
    world.host.peer.scan = Some(Scan::WrongHmac);
    platform(world.sign_in());
    world.host.peer.scan = Some(Scan::Good);
    world.sign_in().unwrap();
    // After login, across a reconnect, with pings in both directions.
    world.run(40);
    let session = world.host.peer.logins().last().unwrap().socket;
    world.host.peer.close(session);
    world.run(40);
    // Linked again: an owed removal. Then sign-out.
    world.sign_in().unwrap();
    world.run(10);
    world.module.sign_out(&mut world.host, ACCOUNT);
    assert_eq!(world.host.peer.removed.len(), 2);
    // The second device's session reported for itself.
    assert_eq!(world.sessions(), [SessionState::Online, SessionState::Offline, SessionState::Online, SessionState::Online]);

    let sent = &world.host.peer.stanzas;
    for (_, node) in sent {
        assert!(allowed(node), "{node:?}");
        assert!(
            node.children()
                .iter()
                .all(|child| !["receipt", "presence", "chatstate", "message", "ack", "call", "active"].contains(&child.tag.as_str()))
        );
    }
    // Every shape of the table went out.
    let shapes = |wanted: &dyn Fn(&Node) -> bool| sent.iter().filter(|(_, node)| wanted(node)).count();
    assert!(shapes(&|node| node.children().is_empty() && node.text("type") == Some("result") && node.text("id").is_some()) >= 3);
    // A server ping is answered wherever the connection is still read: once on each of the three
    // pairing connections, the session, its reconnect, and the two logins that remove a device.
    // The two logins that only prove a pairing end at `<success>`, and the ping that follows a
    // removal's answer finds its connection closed.
    let pongs =
        |socket: u32| sent.iter().filter(|(from, node)| *from == socket && node.text("type") == Some("result") && node.text("id").is_none()).count();
    let answered: Vec<usize> = world.host.peer.seen.iter().map(|seen| pongs(seen.socket)).collect();
    assert_eq!(answered, [1, 1, 0, 1, 1, 1, 0, 1, 1]);
    assert_eq!(shapes(&|node| node.child("pair-device-sign").is_some()), 2);
    assert_eq!(shapes(&|node| node.text("type") == Some("error")), 1);
    assert!(shapes(&is_ping) >= 2);
    assert_eq!(shapes(&|node| node.child("remove-companion-device").is_some()), 2);
    // What was dropped was counted, by kind, in the log.
    assert!(world.host.logs.iter().any(|line| line.starts_with("connection closed; inbound stanzas dropped by kind: [1, 1, 1, 1, 1, 1, 1, 1, ")));
    world.logs_are_clean();
}

// T10: sign-out.

fn deletes(world: &World) -> Vec<&Event> {
    world.host.events.iter().filter(|event| matches!(event, Event::StorageDelete(_) | Event::SecretDelete(..))).collect()
}

#[test]
fn sign_out_online_removes_the_device_and_then_the_state() {
    let mut world = linked();
    let opens = world.opens();
    world.module.sign_out(&mut world.host, ACCOUNT);
    assert_eq!((world.host.peer.removed.clone(), world.opens()), (vec!["100000000000001:7@lid".to_string()], opens));
    let removal = &world.host.peer.stanzas.last().unwrap().1;
    assert_eq!(removal.attrs.iter().map(|(key, _)| key.as_str()).collect::<Vec<_>>(), ["to", "type", "id", "xmlns"]);
    // The secret before the blob, then the slot; the socket is closed.
    assert_eq!(deletes(&world), [&Event::SecretDelete(ACCOUNT.into(), "key-1".into()), &Event::StorageDelete("device/1".into())]);
    assert_eq!(world.registry(), Registry { last_generation: 1, ..Registry::default() });
    assert!(world.host.secrets.is_empty() && world.host.events.contains(&Event::Close(SESSION)));
    assert!(!world.host.logs.iter().any(|line| line.contains("signed out without")));
    // Nothing is left to do.
    world.run(5);
    assert!(!world.host.timer);
    assert!(matches!(world.restore(ACCOUNT), Err(Failure::AuthRequired(_))));
    world.logs_are_clean();
}

#[test]
fn sign_out_offline_deletes_the_state_and_says_so() {
    let mut world = self::world();
    world.sign_in().unwrap();
    world.restart();
    // The login does not succeed.
    world.host.peer.logins = [Answer::Close].into();
    world.module.sign_out(&mut world.host, ACCOUNT);
    assert!(world.host.peer.removed.is_empty());
    assert_eq!(world.devices(), (None, vec![]));
    assert!(world.host.secrets.is_empty() && !world.host.storage.contains_key("device/1"));
    assert_eq!(world.host.logs.iter().filter(|line| line.contains("signed out without removing the device")).count(), 1);

    // A session that is not online logs in for it.
    let mut world = self::world();
    world.sign_in().unwrap();
    world.restart();
    world.module.sign_out(&mut world.host, ACCOUNT);
    assert_eq!((world.host.peer.removed.len(), world.devices()), (1, (None, vec![])));
    world.logs_are_clean();
}

#[test]
fn sign_out_with_a_timeout_from_the_open_does_no_more_io() {
    for error in [NetError::Timeout, NetError::Blocked] {
        let mut world = linked();
        world.sign_in().unwrap();
        world.restart();
        world.host.open_errors = [error].into();
        let events = world.host.events.len();
        world.module.sign_out(&mut world.host, ACCOUNT);
        // One open, which timed out; then only the deletion, also of the owed device.
        let network = world.host.events[events..].iter().filter(|event| matches!(event, Event::Open(_) | Event::Send(_) | Event::Receive(_))).count();
        assert_eq!(network, 1);
        assert_eq!(world.devices(), (None, vec![]));
        assert!(world.host.secrets.is_empty() && !world.host.storage.keys().any(|key| key.starts_with("device/")));
    }
}

#[test]
fn sign_out_first_sends_the_removals_the_account_still_owes() {
    let mut world = linked();
    world.sign_in().unwrap();
    assert_eq!(world.devices(), (Some(2), vec![1]));
    let events = world.host.events.len();
    world.module.sign_out(&mut world.host, ACCOUNT);
    // Both devices were removed from the account, each over its own login.
    assert_eq!(world.host.peer.removed, ["100000000000001:7@lid", "100000000000001:7@lid"]);
    let removers: Vec<[u8; 32]> = world.host.peer.seen.iter().rev().take(2).map(|seen| seen.client_static).collect();
    assert_ne!(removers[0], removers[1]);
    // Nothing was deleted before the last removal was sent, and each secret went before its blob.
    let sent = world.host.events.iter().rposition(|event| matches!(event, Event::Send(_))).unwrap();
    let deleted = world.host.events[events..].iter().position(|event| matches!(event, Event::StorageDelete(_) | Event::SecretDelete(..))).unwrap();
    assert!(sent < events + deleted);
    let expected = [
        Event::SecretDelete(ACCOUNT.into(), "key-2".into()),
        Event::StorageDelete("device/2".into()),
        Event::SecretDelete(ACCOUNT.into(), "key-1".into()),
        Event::StorageDelete("device/1".into()),
    ];
    assert_eq!(deletes(&world), expected.iter().collect::<Vec<_>>());
    assert_eq!(world.devices(), (None, vec![]));
    assert!(world.host.logs.iter().all(|line| !line.contains("could not be removed")));
    world.logs_are_clean();
}

// Spec 13: the tools.

#[test]
fn every_tool_answers_not_supported() {
    assert_eq!(crate::session::not_supported(), Failure::NotSupported("WhatsApp messages are not supported yet"));
}
