//! The handshake, `Noise_XX_25519_AESGCM_SHA256` as the client runs it, and the transport cipher
//! that comes out of it (spec 5; docs, "Handshake" and "Wire constants", Handshake transcript).
//!
//! Nothing here does I/O: a step takes the bytes that were received and gives the bytes to send.
//! Every step consumes the state, so a failed handshake cannot go on: the connection ends.

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit};
use hkdf::Hkdf;
use sha2::{Digest, Sha256};

use crate::proto::{Reader, Value, Writer};
use crate::xeddsa::KeyPair;
use crate::{ProtoError, cert, frame};

/// The protocol name, padded to the hash length with NUL bytes. It is the first `h` as it stands.
const NAME: [u8; 32] = *b"Noise_XX_25519_AESGCM_SHA256\0\0\0\0";

/// AES-256-GCM under one key with a counter that only goes up. The IV is 8 zero bytes and the
/// counter, big-endian. It has no `Debug`: it holds a key.
pub struct Cipher {
    key: Aes256Gcm,
    counter: u32,
}

impl Cipher {
    fn new(key: &[u8; 32]) -> Self {
        Cipher { key: Aes256Gcm::new(key.into()), counter: 0 }
    }

    /// The IV of the next message. A counter at its limit is an error for good, never a wrap
    /// (spec 2): the connection ends.
    fn iv(&self) -> Result<[u8; 12], ProtoError> {
        if self.counter == u32::MAX {
            return Err(ProtoError::Refused("cipher counter at its limit"));
        }
        let mut iv = [0; 12];
        let (_, counter) = iv.split_at_mut(8);
        counter.copy_from_slice(&self.counter.to_be_bytes());
        Ok(iv)
    }

    fn seal(&mut self, associated: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, ProtoError> {
        let iv = self.iv()?;
        let sealed = self.key.encrypt(&iv.into(), Payload { msg: plaintext, aad: associated });
        self.counter += 1;
        sealed.map_err(|_| ProtoError::Refused("encryption"))
    }

    fn open(&mut self, associated: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, ProtoError> {
        let iv = self.iv()?;
        let opened = self.key.decrypt(&iv.into(), Payload { msg: ciphertext, aad: associated });
        // Only a message that was accepted uses up its counter value.
        let opened = opened.map_err(|_| ProtoError::Refused("decryption"))?;
        self.counter += 1;
        Ok(opened)
    }

    /// Encrypts the payload of one outbound transport frame: no associated data, the 16-byte tag
    /// at the end.
    pub fn encrypt(&mut self, frame: &[u8]) -> Result<Vec<u8>, ProtoError> {
        self.seal(&[], frame)
    }

    /// Decrypts the payload of one inbound transport frame. A frame that was damaged, repeated,
    /// left out or made with another key is refused, and the connection ends.
    pub fn decrypt(&mut self, frame: &[u8]) -> Result<Vec<u8>, ProtoError> {
        self.open(&[], frame)
    }
}

/// The two halves of `HKDF-SHA256(salt = ck, ikm, no info, 64 bytes)`.
fn derive(ck: &[u8; 32], ikm: &[u8]) -> Result<([u8; 32], [u8; 32]), ProtoError> {
    let mut out = [0; 64];
    Hkdf::<Sha256>::new(Some(ck), ikm).expand(&[], &mut out).map_err(|_| ProtoError::Refused("key derivation"))?;
    match (out.first_chunk(), out.last_chunk()) {
        (Some(first), Some(second)) => Ok((*first, *second)),
        _ => Err(ProtoError::Refused("key derivation")),
    }
}

/// The handshake hash `h` and the chaining key `ck`.
struct Symmetric {
    h: [u8; 32],
    ck: [u8; 32],
}

impl Symmetric {
    fn new(prologue: &[u8]) -> Self {
        let mut symmetric = Symmetric { h: NAME, ck: NAME };
        symmetric.mix_hash(prologue);
        symmetric
    }

    /// The client's `authenticate`.
    fn mix_hash(&mut self, data: &[u8]) {
        self.h = Sha256::new().chain_update(self.h).chain_update(data).finalize().into();
    }

    /// The client's `mixIntoKey`: a new chaining key and a new cipher, its counter at 0.
    fn mix_key(&mut self, shared: &[u8; 32]) -> Result<Cipher, ProtoError> {
        let (ck, key) = derive(&self.ck, shared)?;
        self.ck = ck;
        Ok(Cipher::new(&key))
    }

    /// Encrypts with `h` as the associated data, then mixes the ciphertext into `h`.
    fn encrypt(&mut self, cipher: &mut Cipher, plaintext: &[u8]) -> Result<Vec<u8>, ProtoError> {
        let ciphertext = cipher.seal(&self.h, plaintext)?;
        self.mix_hash(&ciphertext);
        Ok(ciphertext)
    }

    fn decrypt(&mut self, cipher: &mut Cipher, ciphertext: &[u8]) -> Result<Vec<u8>, ProtoError> {
        let plaintext = cipher.open(&self.h, ciphertext)?;
        self.mix_hash(ciphertext);
        Ok(plaintext)
    }

    /// The client's `finish`: the cipher of what the initiator sends, then of what it receives.
    fn split(&self) -> Result<(Cipher, Cipher), ProtoError> {
        let (first, second) = derive(&self.ck, &[])?;
        Ok((Cipher::new(&first), Cipher::new(&second)))
    }
}

/// A handshake that has sent its `ClientHello` and waits for the `ServerHello`.
pub struct Handshake {
    symmetric: Symmetric,
    ephemeral: KeyPair,
}

impl Handshake {
    /// Begins a handshake with a fresh ephemeral key pair. The bytes are the `ClientHello`, the
    /// payload of the connection's first frame (`frame::encode_first`).
    pub fn start(ephemeral: KeyPair) -> (Self, Vec<u8>) {
        let mut symmetric = Symmetric::new(&frame::HEADER);
        // Unlike a generic Noise library, the client mixes no empty payload in after the key.
        symmetric.mix_hash(&ephemeral.public);
        let mut hello = Writer::new();
        hello.bytes(1, &ephemeral.public);
        let mut message = Writer::new();
        message.bytes(2, &hello.finish());
        (Handshake { symmetric, ephemeral }, message.finish())
    }

    /// Takes the server's answer: its ephemeral key, its static key and its certificate chain,
    /// which is checked here, against `root` (`cert::ROOT`; only tests pass another key), so that
    /// no `ClientFinish` can be made for a server that failed the check.
    pub fn server_hello(mut self, message: &[u8], root: &[u8; 32]) -> Result<Verified, ProtoError> {
        let mut hello = None;
        let reader = Reader::new(message);
        for field in reader.clone() {
            if let (3, Value::Bytes(bytes)) = field? {
                hello = Some(bytes);
            }
        }
        let (mut ephemeral, mut server_static, mut payload) = (None, None, None);
        for field in reader.nested(hello.ok_or(ProtoError::Malformed("server hello"))?)? {
            match field? {
                (1, Value::Bytes(bytes)) => ephemeral = Some(bytes),
                (2, Value::Bytes(bytes)) => server_static = Some(bytes),
                (3, Value::Bytes(bytes)) => payload = Some(bytes),
                _ => {}
            }
        }
        let (Some(ephemeral), Some(server_static), Some(payload)) = (ephemeral, server_static, payload) else {
            return Err(ProtoError::Malformed("server hello"));
        };
        let server_ephemeral: [u8; 32] = ephemeral.try_into().map_err(|_| ProtoError::Malformed("server ephemeral key"))?;

        self.symmetric.mix_hash(&server_ephemeral);
        let mut cipher = self.symmetric.mix_key(&self.ephemeral.agree(&server_ephemeral))?;
        let server_static = self.symmetric.decrypt(&mut cipher, server_static)?;
        let server_static: [u8; 32] = server_static.try_into().map_err(|_| ProtoError::Malformed("server static key"))?;
        let mut cipher = self.symmetric.mix_key(&self.ephemeral.agree(&server_static))?;
        let chain = self.symmetric.decrypt(&mut cipher, payload)?;
        cert::verify(&chain, &server_static, root)?;
        Ok(Verified { symmetric: self.symmetric, cipher, server_ephemeral })
    }
}

/// A handshake whose server proved a key that the certificate root vouches for.
pub struct Verified {
    symmetric: Symmetric,
    /// The cipher of the server's payload; the client's static key goes out under it too.
    cipher: Cipher,
    server_ephemeral: [u8; 32],
}

impl Verified {
    /// Ends the handshake with the device's Noise static key pair and the `ClientPayload`. The
    /// bytes are the `ClientFinish`, the payload of the next frame; the ciphers are the
    /// connection's from then on.
    pub fn finish(mut self, static_key: &KeyPair, payload: &[u8]) -> Result<(Vec<u8>, Transport), ProtoError> {
        let encrypted_static = self.symmetric.encrypt(&mut self.cipher, &static_key.public)?;
        let mut cipher = self.symmetric.mix_key(&static_key.agree(&self.server_ephemeral))?;
        let encrypted_payload = self.symmetric.encrypt(&mut cipher, payload)?;
        let mut finish = Writer::new();
        finish.bytes(1, &encrypted_static);
        finish.bytes(2, &encrypted_payload);
        let mut message = Writer::new();
        message.bytes(4, &finish.finish());
        let (send, receive) = self.symmetric.split()?;
        Ok((message.finish(), Transport { send, receive }))
    }
}

/// The ciphers of an open connection, one per direction, each with its own counter from 0.
pub struct Transport {
    pub send: Cipher,
    pub receive: Cipher,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::xeddsa::tests::{hex, key, xorshift};

    fn hex_vec(text: &str) -> Vec<u8> {
        let digits: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).map(|b| (b as char).to_digit(16).unwrap() as u8).collect();
        digits.chunks(2).map(|pair| pair[0] << 4 | pair[1]).collect()
    }

    /// The fields of a message that are bytes, by number.
    fn bytes_fields(message: &[u8]) -> Vec<(u32, &[u8])> {
        let fields = Reader::new(message).map(|field| match field.unwrap() {
            (number, Value::Bytes(bytes)) => (number, bytes),
            other => panic!("{other:?}"),
        });
        fields.collect()
    }

    /// The server's side of a handshake, on the same primitives with the roles turned round.
    pub(crate) struct Responder {
        symmetric: Symmetric,
        cipher: Cipher,
        ephemeral: KeyPair,
    }

    impl Responder {
        /// Reads a `ClientHello` and gives the `ServerHello` with `chain` as its payload.
        pub(crate) fn answer(client_hello: &[u8], ephemeral: KeyPair, static_key: &KeyPair, chain: &[u8]) -> (Self, Vec<u8>) {
            let [(2, hello)] = bytes_fields(client_hello)[..] else { panic!("client hello") };
            let [(1, client_ephemeral)] = bytes_fields(hello)[..] else { panic!("client hello fields") };
            let client_ephemeral: [u8; 32] = client_ephemeral.try_into().unwrap();
            let mut symmetric = Symmetric::new(&frame::HEADER);
            symmetric.mix_hash(&client_ephemeral);
            symmetric.mix_hash(&ephemeral.public);
            let mut cipher = symmetric.mix_key(&ephemeral.agree(&client_ephemeral)).unwrap();
            let encrypted_static = symmetric.encrypt(&mut cipher, &static_key.public).unwrap();
            let mut cipher = symmetric.mix_key(&static_key.agree(&client_ephemeral)).unwrap();
            let encrypted_chain = symmetric.encrypt(&mut cipher, chain).unwrap();
            let mut hello = Writer::new();
            hello.bytes(1, &ephemeral.public);
            hello.bytes(2, &encrypted_static);
            hello.bytes(3, &encrypted_chain);
            let mut message = Writer::new();
            message.bytes(3, &hello.finish());
            (Responder { symmetric, cipher, ephemeral }, message.finish())
        }

        /// Reads a `ClientFinish`: the client's static key, its payload, and the server's ciphers.
        pub(crate) fn finish(mut self, client_finish: &[u8]) -> Result<([u8; 32], Vec<u8>, Transport), ProtoError> {
            let [(4, finish)] = bytes_fields(client_finish)[..] else { panic!("client finish") };
            let [(1, encrypted_static), (2, encrypted_payload)] = bytes_fields(finish)[..] else { panic!("client finish fields") };
            let client_static: [u8; 32] = self.symmetric.decrypt(&mut self.cipher, encrypted_static)?.try_into().unwrap();
            let mut cipher = self.symmetric.mix_key(&self.ephemeral.agree(&client_static))?;
            let payload = self.symmetric.decrypt(&mut cipher, encrypted_payload)?;
            let (receive, send) = self.symmetric.split()?;
            Ok((client_static, payload, Transport { send, receive }))
        }
    }

    /// A server with a certificate chain under a test root: `(root, static key, chain)`.
    fn server() -> (KeyPair, KeyPair, Vec<u8>) {
        let (root, static_key) = (key(100), key(101));
        let chain = cert::tests::chain(&root, &static_key.public);
        (root, static_key, chain)
    }

    #[test]
    fn the_first_hash_is_the_name_itself() {
        assert_eq!(NAME.len(), 32);
        assert_eq!(NAME[..28], *b"Noise_XX_25519_AESGCM_SHA256");
        assert_eq!(NAME[28..], [0, 0, 0, 0]);
        // `ck` keeps the first `h`; `h` goes on to `SHA256(h || 57 41 06 03)`.
        let symmetric = Symmetric::new(&frame::HEADER);
        assert_eq!(symmetric.ck, NAME);
        let mut input = b"Noise_XX_25519_AESGCM_SHA256\0\0\0\0".to_vec();
        input.extend([0x57, 0x41, 0x06, 0x03]);
        assert_eq!(symmetric.h, <[u8; 32]>::from(Sha256::digest(&input)));
        // The same value from another SHA-256 (Python's hashlib).
        assert_eq!(symmetric.h, hex("ffff0c9267310966f1311170c04b38c79504285bf5edf763e5c946492a50a755"));
        // A handshake starts there and mixes its ephemeral key in, nothing else.
        let ephemeral = key(1);
        let (handshake, _) = Handshake::start(ephemeral.clone());
        assert_eq!(handshake.symmetric.ck, NAME);
        assert_eq!(handshake.symmetric.h, <[u8; 32]>::from(Sha256::digest([&symmetric.h[..], &ephemeral.public].concat())));
    }

    #[test]
    fn published_vector() {
        // The `Noise_XX_25519_AESGCM_SHA256` entry of the cacophony test vectors,
        // https://raw.githubusercontent.com/centromere/cacophony/master/vectors/cacophony.txt
        // (the same file is in snow: mcginty/snow, tests/vectors/cacophony.txt), fetched
        // 2026-12-18. A generic Noise handshake differs from the client's in two things, both
        // outside the symmetric state: the prologue is the vector's own, and the first message
        // carries a payload that is mixed into `h`. So the state is driven by hand here.
        let prologue = hex_vec("4a6f686e2047616c74");
        let init_static = KeyPair::new(hex("e61ef9919cde45dd5f82166404bd08e38bceb5dfdfded0a34c8df7ed542214d1"));
        let init_ephemeral = KeyPair::new(hex("893e28b9dc6ca8d611ab664754b8ceb7bac5117349a4439a6b0569da977c464a"));
        let resp_static = KeyPair::new(hex("4a3acbfdb163dec651dfa3194dece676d437029c62a408b4c5ea9114246e4893"));
        let resp_ephemeral = KeyPair::new(hex("bbdb4cdbd309f1a1f2e1456967fe288cadd6f712d65dc7b7793d5e63da6b375b"));
        let handshake_hash: [u8; 32] = hex("1b7aefb1125762aa21a252890d00af54519638b76437444538f9a52f21e2e0dc");
        let messages = [
            ("4c756477696720766f6e204d69736573", "ca35def5ae56cec33dc2036731ab14896bc4c75dbb07a61f879f8e3afa4c79444c756477696720766f6e204d69736573"),
            (
                "4d757272617920526f746862617264",
                "95ebc60d2b1fa672c1f46a8aa265ef51bfe38e7ccb39ec5be34069f144808843757117acceb05bd7a45733bc22015c97a9d0cbaf41b80446d5988ff5127235d7
                 6b79eade70f473d6a4ef521fdcbeda5340d01e028ba793fc059f2724a83af05f12dda0448a7621a926b379a92477fd",
            ),
            (
                "462e20412e20486179656b",
                "c90f1cf77eba4e50edb038991565e36c9758943a989229b6051244dc4fbecb6946744b401af2ee1a5881b65fbb87fd07cb6a328ececc9ce6ce84c399dc332d4f
                 d521fa4bb7f467ce909395",
            ),
            ("4361726c204d656e676572", "bc3fa77f6aca3e8466d7dc6bea10013e88a6a29add5132b461806c"),
            ("4a65616e2d426170746973746520536179", "250b01074cdfe0df2ecf8ccbf1737b15a2ddb5b52fd9a396604e9c793cee3b3bb9"),
            ("457567656e2042f6686d20766f6e2042617765726b", "449d4d433b3cdc3d02bf6fc881774b9df54366ebcffb9689bb13f14709822cd7ef42bcdb4d"),
        ];
        let [first, second, third, fourth, fifth, sixth] = messages.map(|(payload, ciphertext)| (hex_vec(payload), hex_vec(ciphertext)));

        // The initiator writes and the responder reads with the same calls, so one state serves.
        let mut symmetric = Symmetric::new(&prologue);
        assert_eq!(symmetric.ck, NAME);
        // -> e, payload in the clear.
        symmetric.mix_hash(&init_ephemeral.public);
        symmetric.mix_hash(&first.0);
        assert_eq!([&init_ephemeral.public[..], &first.0].concat(), first.1);
        // <- e, ee, s, es, payload.
        symmetric.mix_hash(&resp_ephemeral.public);
        let mut cipher = symmetric.mix_key(&init_ephemeral.agree(&resp_ephemeral.public)).unwrap();
        let encrypted_static = symmetric.encrypt(&mut cipher, &resp_static.public).unwrap();
        let mut cipher = symmetric.mix_key(&init_ephemeral.agree(&resp_static.public)).unwrap();
        assert_eq!(init_ephemeral.agree(&resp_static.public), resp_static.agree(&init_ephemeral.public));
        let encrypted_payload = symmetric.encrypt(&mut cipher, &second.0).unwrap();
        assert_eq!([&resp_ephemeral.public[..], &encrypted_static, &encrypted_payload].concat(), second.1);
        // -> s, se, payload. The static key goes under the key of the payload before it, counter 1.
        let encrypted_static = symmetric.encrypt(&mut cipher, &init_static.public).unwrap();
        assert_eq!(cipher.counter, 2);
        let mut cipher = symmetric.mix_key(&init_static.agree(&resp_ephemeral.public)).unwrap();
        let encrypted_payload = symmetric.encrypt(&mut cipher, &third.0).unwrap();
        assert_eq!([&encrypted_static[..], &encrypted_payload].concat(), third.1);
        assert_eq!(symmetric.h, handshake_hash);

        // Transport: the first cipher is the initiator's, no associated data, counters from 0.
        let (mut initiator, mut responder) = symmetric.split().unwrap();
        assert_eq!(responder.encrypt(&fourth.0).unwrap(), fourth.1);
        assert_eq!(initiator.encrypt(&fifth.0).unwrap(), fifth.1);
        assert_eq!(responder.encrypt(&sixth.0).unwrap(), sixth.1);
        let (mut initiator, mut responder) = symmetric.split().unwrap();
        assert_eq!(responder.decrypt(&fourth.1).unwrap(), fourth.0);
        assert_eq!(initiator.decrypt(&fifth.1).unwrap(), fifth.0);
        assert_eq!(responder.decrypt(&sixth.1).unwrap(), sixth.0);
    }

    #[test]
    fn a_full_handshake() {
        let (root, server_static, chain) = server();
        let (ephemeral, static_key) = (key(1), key(2));
        let (handshake, client_hello) = Handshake::start(ephemeral.clone());
        // `HandshakeMessage{clientHello = 2 {ephemeral = 1}}`, nothing else.
        assert_eq!(client_hello, [&[0x12, 0x22, 0x0A, 0x20][..], &ephemeral.public].concat());

        let (responder, server_hello) = Responder::answer(&client_hello, key(3), &server_static, &chain);
        let verified = handshake.server_hello(&server_hello, &root.public).unwrap();
        let payload = b"the client payload".repeat(20);
        let (client_finish, mut client) = verified.finish(&static_key, &payload).unwrap();
        // `HandshakeMessage{clientFinish = 4 {static = 1, payload = 2}}`: 48 and len + 16 bytes.
        let [(4, finish)] = bytes_fields(&client_finish)[..] else { panic!() };
        let [(1, encrypted_static), (2, encrypted_payload)] = bytes_fields(finish)[..] else { panic!() };
        assert_eq!((encrypted_static.len(), encrypted_payload.len()), (48, payload.len() + 16));

        let (seen_static, seen_payload, mut server) = responder.finish(&client_finish).unwrap();
        assert_eq!(seen_static, static_key.public);
        assert_eq!(seen_payload, payload);

        // Both directions, several frames each, the counters apart.
        for round in 0..5u8 {
            let frame = vec![round; usize::from(round) * 100];
            let sealed = client.send.encrypt(&frame).unwrap();
            assert_eq!(sealed.len(), frame.len() + 16);
            assert_eq!(server.receive.decrypt(&sealed).unwrap(), frame);
            if round % 2 == 0 {
                let sealed = server.send.encrypt(&frame).unwrap();
                assert_eq!(client.receive.decrypt(&sealed).unwrap(), frame);
            }
        }
        assert_eq!((client.send.counter, client.receive.counter), (5, 3));
        // The directions have different keys.
        let sealed = client.send.encrypt(b"x").unwrap();
        assert_eq!(client.receive.decrypt(&sealed), Err(ProtoError::Refused("decryption")));

        // The same inputs give the same bytes: the handshake takes no randomness of its own.
        let (again, hello_again) = Handshake::start(ephemeral);
        assert_eq!(hello_again, client_hello);
        let (finish_again, _) = again.server_hello(&server_hello, &root.public).unwrap().finish(&static_key, &payload).unwrap();
        assert_eq!(finish_again, client_finish);
    }

    #[test]
    fn a_damaged_or_foreign_server_hello_is_refused() {
        let (root, server_static, chain) = server();
        let client_hello = Handshake::start(key(1)).1;
        let (_, server_hello) = Responder::answer(&client_hello, key(3), &server_static, &chain);
        let ephemeral = key(1);
        let attempt = |message: &[u8], root: &[u8; 32]| Handshake::start(ephemeral.clone()).0.server_hello(message, root).map(|_| ());
        assert_eq!(attempt(&server_hello, &root.public), Ok(()));

        // A flipped bit at any position: the ephemeral key, either ciphertext, a tag, a length.
        for at in 0..server_hello.len() {
            let mut damaged = server_hello.clone();
            damaged[at] ^= 1 << (at % 8);
            assert!(attempt(&damaged, &root.public).is_err(), "byte {at}");
        }
        for cut in 0..server_hello.len() {
            assert!(attempt(&server_hello[..cut], &root.public).is_err(), "cut {cut}");
        }
        // Meant for another client: the keys do not agree.
        assert_eq!(Handshake::start(key(2)).0.server_hello(&server_hello, &root.public).err(), Some(ProtoError::Refused("decryption")));
        // A server without a certificate from the root: the handshake stops before `finish`.
        assert_eq!(attempt(&server_hello, &cert::ROOT), Err(ProtoError::Refused("intermediate certificate signature")));
        let (_, stolen_chain) = Responder::answer(&client_hello, key(3), &key(9), &chain);
        assert_eq!(attempt(&stolen_chain, &root.public), Err(ProtoError::Refused("leaf certificate key")));
        let (_, no_chain) = Responder::answer(&client_hello, key(3), &server_static, &[]);
        assert_eq!(attempt(&no_chain, &root.public), Err(ProtoError::Malformed("certificate chain")));

        // Missing parts and wrong sizes.
        let [(3, hello)] = bytes_fields(&server_hello)[..] else { panic!() };
        let fields = bytes_fields(hello);
        let rebuilt = |fields: &[(u32, &[u8])], outer: u32| {
            let mut hello = Writer::new();
            for (number, bytes) in fields {
                hello.bytes(*number, bytes);
            }
            let mut message = Writer::new();
            message.bytes(outer, &hello.finish());
            message.finish()
        };
        assert_eq!(rebuilt(&fields, 3), server_hello);
        for outer in [2, 4] {
            assert_eq!(attempt(&rebuilt(&fields, outer), &root.public), Err(ProtoError::Malformed("server hello")));
        }
        for absent in 0..3 {
            let mut partial = fields.clone();
            partial.remove(absent);
            assert_eq!(attempt(&rebuilt(&partial, 3), &root.public), Err(ProtoError::Malformed("server hello")));
        }
        assert_eq!(attempt(&[], &root.public), Err(ProtoError::Malformed("server hello")));
        let mut short = fields.clone();
        short[0].1 = &fields[0].1[..31];
        assert_eq!(attempt(&rebuilt(&short, 3), &root.public), Err(ProtoError::Malformed("server ephemeral key")));
        // A static key of another length, validly encrypted, is still no key.
        let mut symmetric = Symmetric::new(&frame::HEADER);
        symmetric.mix_hash(&key(1).public);
        symmetric.mix_hash(&key(3).public);
        let mut cipher = symmetric.mix_key(&key(3).agree(&key(1).public)).unwrap();
        let long_static = symmetric.encrypt(&mut cipher, &[7; 33]).unwrap();
        let long = [(1, &key(3).public[..]), (2, &long_static[..]), (3, &[0; 16][..])];
        assert_eq!(attempt(&rebuilt(&long, 3), &root.public), Err(ProtoError::Malformed("server static key")));
    }

    #[test]
    fn a_damaged_client_finish_is_refused_by_the_server() {
        // The other direction of the same property: what the client sends is bound to the
        // transcript, so the responder refuses any change to it.
        let (root, server_static, chain) = server();
        let (handshake, client_hello) = Handshake::start(key(1));
        let (_, server_hello) = Responder::answer(&client_hello, key(3), &server_static, &chain);
        let (client_finish, _) = handshake.server_hello(&server_hello, &root.public).unwrap().finish(&key(2), b"payload").unwrap();
        let [(4, finish)] = bytes_fields(&client_finish)[..] else { panic!() };
        let [(1, encrypted_static), (2, encrypted_payload)] = bytes_fields(finish)[..] else { panic!() };
        for at in 0..encrypted_static.len() + encrypted_payload.len() {
            let (mut encrypted_static, mut encrypted_payload) = (encrypted_static.to_vec(), encrypted_payload.to_vec());
            match at.checked_sub(encrypted_static.len()) {
                None => encrypted_static[at] ^= 0x10,
                Some(at) => encrypted_payload[at] ^= 0x10,
            }
            let mut finish = Writer::new();
            finish.bytes(1, &encrypted_static);
            finish.bytes(2, &encrypted_payload);
            let mut damaged = Writer::new();
            damaged.bytes(4, &finish.finish());
            let (responder, _) = Responder::answer(&client_hello, key(3), &server_static, &chain);
            assert_eq!(responder.finish(&damaged.finish()).err(), Some(ProtoError::Refused("decryption")), "byte {at}");
        }
        let (responder, _) = Responder::answer(&client_hello, key(3), &server_static, &chain);
        assert!(responder.finish(&client_finish).is_ok());
    }

    #[test]
    fn transport_frames() {
        let ciphers = || (Cipher::new(&[7; 32]), Cipher::new(&[7; 32]));
        let (mut send, mut receive) = ciphers();
        let frames: Vec<Vec<u8>> = (0..4u8).map(|i| send.encrypt(&[i; 40]).unwrap()).collect();
        // The same plaintext never gives the same bytes twice.
        assert_ne!(send.encrypt(&[0; 40]).unwrap(), frames[0]);

        // In order they open; a repeated frame does not.
        assert_eq!(receive.decrypt(&frames[0]).unwrap(), [0; 40]);
        assert_eq!(receive.decrypt(&frames[0]), Err(ProtoError::Refused("decryption")));
        // A refused frame uses up nothing, though the connection ends there anyway.
        assert_eq!(receive.decrypt(&frames[1]).unwrap(), [1; 40]);
        // A frame that was left out, or comes early, is refused.
        assert_eq!(receive.decrypt(&frames[3]), Err(ProtoError::Refused("decryption")));
        assert_eq!(receive.decrypt(&frames[2]).unwrap(), [2; 40]);

        // Any one flipped bit, a cut frame and a longer one are refused.
        let (mut send, _) = ciphers();
        let sealed = send.encrypt(b"a frame").unwrap();
        for bit in 0..sealed.len() * 8 {
            let mut damaged = sealed.clone();
            damaged[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(ciphers().1.decrypt(&damaged), Err(ProtoError::Refused("decryption")), "bit {bit}");
        }
        for cut in 0..sealed.len() {
            assert_eq!(ciphers().1.decrypt(&sealed[..cut]), Err(ProtoError::Refused("decryption")), "cut {cut}");
        }
        assert_eq!(ciphers().1.decrypt(&[&sealed[..], &[0]].concat()), Err(ProtoError::Refused("decryption")));
        assert_eq!(ciphers().1.decrypt(&sealed).unwrap(), b"a frame");
        // Another key.
        assert_eq!(Cipher::new(&[8; 32]).decrypt(&sealed), Err(ProtoError::Refused("decryption")));
        // A transport frame has no associated data, a handshake one has.
        assert_eq!(ciphers().1.open(&[1], &sealed), Err(ProtoError::Refused("decryption")));
        // An empty frame is a tag alone.
        assert_eq!(ciphers().0.encrypt(&[]).unwrap().len(), 16);
    }

    #[test]
    fn the_iv_is_eight_zero_bytes_and_the_counter() {
        let mut cipher = Cipher::new(&[7; 32]);
        assert_eq!(cipher.iv().unwrap(), [0; 12]);
        cipher.counter = 0x0102_0304;
        assert_eq!(cipher.iv().unwrap(), [0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4]);
        let sealed = cipher.encrypt(b"frame").unwrap();
        assert_eq!(cipher.counter, 0x0102_0305);
        // The same bytes from the AEAD itself with that IV and no associated data.
        let direct = Aes256Gcm::new((&[7; 32]).into()).encrypt((&[0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4]).into(), &b"frame"[..]).unwrap();
        assert_eq!(sealed, direct);
    }

    #[test]
    fn a_counter_at_its_limit_is_an_error_not_a_wrap() {
        let limit = Err(ProtoError::Refused("cipher counter at its limit"));
        let (mut send, mut receive) = (Cipher::new(&[7; 32]), Cipher::new(&[7; 32]));
        send.counter = u32::MAX - 1;
        receive.counter = u32::MAX - 1;
        // The last value that is used.
        let sealed = send.encrypt(b"last").unwrap();
        assert_eq!(receive.decrypt(&sealed).unwrap(), b"last");
        assert_eq!((send.counter, receive.counter), (u32::MAX, u32::MAX));
        // From there on nothing, however often it is asked.
        for _ in 0..3 {
            assert_eq!(send.encrypt(b"more"), limit);
            assert_eq!(receive.decrypt(&sealed), limit);
            assert_eq!(send.seal(&[1], b"more"), limit);
            assert_eq!((send.counter, receive.counter), (u32::MAX, u32::MAX));
        }
        // Counter 0 was not reused: what a wrapped counter would have made is not what came out.
        assert_ne!(Cipher::new(&[7; 32]).encrypt(b"last").unwrap(), sealed);
    }

    #[test]
    fn random_server_hellos_are_decided() {
        let (root, server_static, chain) = server();
        let client_hello = Handshake::start(key(1)).1;
        let (_, good) = Responder::answer(&client_hello, key(3), &server_static, &chain);
        let ephemeral = key(1);
        let mut random = xorshift(0x4E01);
        for round in 0..3000 {
            let mut input = if round % 2 == 0 { good.clone() } else { (0..random() % 300).map(|_| random() as u8).collect() };
            for _ in 0..1 + random() % 4 {
                let at = random() as usize % input.len().max(1);
                if let Some(byte) = input.get_mut(at) {
                    *byte = random() as u8;
                }
            }
            input.truncate(random() as usize % (input.len() + 1));
            let result = Handshake::start(ephemeral.clone()).0.server_hello(&input, &root.public);
            assert_eq!(result.is_ok(), input == good, "round {round}");
        }
    }
}
