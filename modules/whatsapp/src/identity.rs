//! What the device says about itself (spec 6; docs, "Wire constants", Registration fields and
//! Login identity): the client version, the two `ClientPayload`s and the QR text.
//!
//! Every value the server and the phone see of this device is in this file. Where a value is the
//! web client's it is the constant that client sends; where it is ours the comment says so. The
//! client's encoder writes every value it sets, defaults included, in ascending field order, and
//! so does this file.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use md5::{Digest, Md5};

use crate::proto::Writer;
use crate::xeddsa::KeyPair;

/// The revision of the client build the token tables and the certificate root came from.
const REVISION: u64 = 1_059_559_109;
/// The wire version of that build, `2.3000.<revision>`.
pub const VERSION: &str = "2.3000.1059559109";
/// The id of the one signed pre-key a device registers with; the client's first id.
pub const SIGNED_PRE_KEY_ID: u32 = 1;
/// The QR platform digit, `OTHER_WEB_CLIENT`: ours, the device is no named browser.
const QR_PLATFORM: char = '9';

/// A registration id from four random bytes: 1..=16380, as the client draws it.
pub fn registration_id(random: [u8; 4]) -> u32 {
    u32::from_be_bytes(random) % 16380 + 1
}

/// The signature of a signed pre-key (`eSkeySig`): by the identity key over `05` and the
/// pre-key's public key. `random` is 64 fresh random bytes.
pub fn sign_pre_key(identity: &KeyPair, pre_key: &[u8; 32], random: &[u8; 64]) -> [u8; 64] {
    identity.sign(&[&[5][..], pre_key].concat(), random)
}

/// `buildHash`: the 16 bytes of the MD5 of the version string.
fn build_hash() -> [u8; 16] {
    Md5::digest(VERSION).into()
}

/// `UserAgent`, the web client's constants. Ours: the language `en`, and no country (the web
/// client writes an empty one when its UI has no region).
fn user_agent() -> Vec<u8> {
    let mut version = Writer::new();
    version.varint(1, 2);
    version.varint(2, 3000);
    version.varint(3, REVISION);
    let mut agent = Writer::new();
    agent.varint(1, 14); // platform WEB
    agent.bytes(2, &version.finish());
    agent.bytes(3, b"000"); // mcc
    agent.bytes(4, b"000"); // mnc
    agent.bytes(5, b"0.1"); // osVersion
    agent.bytes(6, b""); // manufacturer
    agent.bytes(7, b"Desktop"); // device
    agent.bytes(8, b"0.1"); // osBuildNumber
    agent.varint(10, 0); // releaseChannel RELEASE
    agent.bytes(11, b"en"); // localeLanguageIso6391
    agent.bytes(12, b""); // localeCountryIso31661Alpha2
    agent.varint(15, 2); // deviceType DESKTOP
    agent.finish()
}

/// `WebInfo{webSubPlatform = WEB_BROWSER}`.
fn web_info() -> Vec<u8> {
    let mut info = Writer::new();
    info.varint(4, 0);
    info.finish()
}

/// `DeviceProps`, all ours: the name the phone lists the device under, a desktop, and the
/// smallest history request the fields can express, with no `support*` flag. No `version`: the
/// client leaves it out when it has none.
fn device_props() -> Vec<u8> {
    let mut history = Writer::new();
    history.varint(1, 0); // fullSyncDaysLimit
    history.varint(2, 0); // fullSyncSizeMbLimit
    history.varint(3, 0); // storageQuotaMb
    history.varint(4, 0); // inlineInitialPayloadInE2EeMsg = false
    history.varint(5, 0); // recentSyncDaysLimit
    let mut props = Writer::new();
    props.bytes(1, b"open_mess"); // os
    props.varint(3, 7); // platformType DESKTOP
    props.varint(4, 0); // requireFullSync = false
    props.bytes(5, &history.finish());
    props.finish()
}

/// The keys a new device registers with.
pub struct Registration<'a> {
    /// 1..=16380, `registration_id`.
    pub registration_id: u32,
    /// The identity public key.
    pub identity: &'a [u8; 32],
    /// The public key of the signed pre-key with the id `SIGNED_PRE_KEY_ID`.
    pub signed_pre_key: &'a [u8; 32],
    /// `sign_pre_key` of it.
    pub signed_pre_key_signature: &'a [u8; 64],
}

/// The `ClientPayload` of a pairing connection.
pub fn registration_payload(registration: &Registration) -> Vec<u8> {
    let mut pairing = Writer::new();
    pairing.bytes(1, &registration.registration_id.to_be_bytes()); // eRegid
    pairing.bytes(2, &[5]); // eKeytype
    pairing.bytes(3, registration.identity); // eIdent
    let [_, id @ ..] = SIGNED_PRE_KEY_ID.to_be_bytes();
    pairing.bytes(4, &id); // eSkeyId, 3 bytes
    pairing.bytes(5, registration.signed_pre_key); // eSkeyVal
    pairing.bytes(6, registration.signed_pre_key_signature); // eSkeySig
    pairing.bytes(7, &build_hash());
    pairing.bytes(8, &device_props());
    let mut payload = Writer::new();
    payload.varint(3, 0); // passive = false
    payload.bytes(5, &user_agent());
    payload.bytes(6, &web_info());
    payload.varint(12, 1); // connectType WIFI_UNKNOWN
    payload.varint(13, 1); // connectReason USER_ACTIVATED
    payload.bytes(19, &pairing.finish());
    payload.varint(33, 0); // pull = false
    payload.finish()
}

/// Who logs in, and the two counters the client sends along.
pub struct Login {
    /// The digits of the device JID's user part.
    pub user: u64,
    /// The device id of that JID.
    pub device: u8,
    /// Whether the JID is the LID (`product = WHATSAPP_LID`) or the phone number (no `product`).
    pub lid: bool,
    /// Counts the logins of the device from 0; the client wraps it to 0 at 2^31 - 1.
    pub login_counter: u32,
    /// Counts the connections tried since the module started, from 0.
    pub connect_attempts: u32,
}

/// The `ClientPayload` of a login. `passive` and `pull` are both true, the values of the
/// client's own first login; the module then never becomes active and never pulls (spec 6). No
/// `pushName`: the module knows none.
pub fn login_payload(login: &Login) -> Vec<u8> {
    let mut payload = Writer::new();
    payload.varint(1, login.user); // username
    payload.varint(3, 1); // passive = true
    payload.bytes(5, &user_agent());
    payload.bytes(6, &web_info());
    payload.varint(12, 1); // connectType WIFI_UNKNOWN
    payload.varint(13, 1); // connectReason USER_ACTIVATED
    payload.varint(16, login.connect_attempts.into()); // connectAttemptCount
    payload.varint(18, login.device.into()); // device
    if login.lid {
        payload.varint(20, 4); // product WHATSAPP_LID
    }
    payload.varint(24, login.login_counter.into()); // lc
    payload.varint(33, 1); // pull = true
    payload.finish()
}

/// The text of the QR code for one `ref` of `pair-device`: the ref, the Noise static public key,
/// the identity public key, the ADV secret (each in standard base64 with padding) and the
/// platform digit. It carries the ADV secret: show it, never log or store it.
pub fn qr_text(reference: &str, noise_public: &[u8; 32], identity_public: &[u8; 32], adv_secret: &[u8; 32]) -> String {
    let [noise, identity, secret] = [noise_public, identity_public, adv_secret].map(|bytes| STANDARD.encode(bytes));
    format!("{reference},{noise},{identity},{secret},{QR_PLATFORM}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Reader, Value};
    use crate::xeddsa::tests::{hex, key};
    use crate::xeddsa::verify;

    use Value::{Bytes as B, Varint as V};

    fn fields(message: &[u8]) -> Vec<(u32, Value<'_>)> {
        let fields: Vec<_> = Reader::new(message).map(Result::unwrap).collect();
        // The client writes fields in ascending order, each once.
        assert!(fields.windows(2).all(|pair| pair[0].0 < pair[1].0));
        fields
    }

    fn nested<'a>(fields: &[(u32, Value<'a>)], number: u32) -> &'a [u8] {
        match fields.iter().find(|field| field.0 == number) {
            Some(&(_, B(bytes))) => bytes,
            other => panic!("field {number}: {other:?}"),
        }
    }

    /// The `userAgent` and `webInfo` every payload carries.
    fn check_common(payload: &[(u32, Value)]) {
        let agent = fields(nested(payload, 5));
        let version = [0x08, 0x02, 0x10, 0xB8, 0x17, 0x18, 0xC5, 0xAD, 0x9E, 0xF9, 0x03];
        let expected = [
            (1, V(14)),
            (2, B(&version)),
            (3, B(b"000")),
            (4, B(b"000")),
            (5, B(b"0.1")),
            (6, B(b"")),
            (7, B(b"Desktop")),
            (8, B(b"0.1")),
            (10, V(0)),
            (11, B(b"en")),
            (12, B(b"")),
            (15, V(2)),
        ];
        assert_eq!(agent, expected);
        assert_eq!(fields(nested(&agent, 2)), [(1, V(2)), (2, V(3000)), (3, V(1_059_559_109))]);
        assert_eq!(fields(nested(payload, 6)), [(4, V(0))]);
        assert_eq!(nested(payload, 6), [0x20, 0x00]);
    }

    #[test]
    fn version_and_build_hash() {
        assert_eq!(VERSION, format!("2.3000.{REVISION}"));
        // MD5 of "2.3000.1059559109", from Python's hashlib.
        assert_eq!(build_hash(), hex("40511237378f6d33c533be8d6837647c"));
    }

    #[test]
    fn registration_ids() {
        assert_eq!(registration_id([0, 0, 0, 0]), 1);
        assert_eq!(registration_id(16379u32.to_be_bytes()), 16380);
        assert_eq!(registration_id(16380u32.to_be_bytes()), 1);
        let mut seen = [false; 16381];
        for i in 0..200_000u32 {
            let id = registration_id(i.wrapping_mul(0x9E37_79B1).to_be_bytes());
            assert!((1..=16380).contains(&id));
            seen[id as usize] = true;
        }
        assert!(!seen[0] && seen[1..].iter().all(|seen| *seen));
    }

    #[test]
    fn the_registration_payload_field_by_field() {
        let (identity, pre_key) = (key(1), key(2));
        let signature = sign_pre_key(&identity, &pre_key.public, &[3; 64]);
        // `eSkeySig` is over `05 || public key`, by the identity key.
        assert!(verify(&identity.public, &[&[5][..], &pre_key.public].concat(), &signature));
        assert!(!verify(&identity.public, &pre_key.public, &signature));

        let registration = Registration {
            registration_id: 0x1234,
            identity: &identity.public,
            signed_pre_key: &pre_key.public,
            signed_pre_key_signature: &signature,
        };
        let bytes = registration_payload(&registration);
        let payload = fields(&bytes);
        // `passive` and `pull` are false and written all the same; no `username`, `device`, `lc`.
        assert_eq!(payload.iter().map(|field| field.0).collect::<Vec<_>>(), [3, 5, 6, 12, 13, 19, 33]);
        assert_eq!((payload[0], payload[3], payload[4], payload[6]), ((3, V(0)), (12, V(1)), (13, V(1)), (33, V(0))));
        assert_eq!(bytes[..2], [0x18, 0x00]);
        assert_eq!(bytes[bytes.len() - 3..], [0x88, 0x02, 0x00]);
        check_common(&payload);

        let pairing = fields(nested(&payload, 19));
        let props = nested(&pairing, 8);
        let expected = [
            (1, B(&[0, 0, 0x12, 0x34])),
            (2, B(&[5])),
            (3, B(&identity.public)),
            (4, B(&[0, 0, 1])),
            (5, B(&pre_key.public)),
            (6, B(&signature)),
            (7, B(&hex::<16>("40511237378f6d33c533be8d6837647c"))),
            (8, B(props)),
        ];
        assert_eq!(pairing, expected);

        // `DeviceProps`: our name, DESKTOP, no full sync, every limit 0 and written, no `version`,
        // no `support*` flag.
        let props = fields(props);
        let history = [0x08, 0x00, 0x10, 0x00, 0x18, 0x00, 0x20, 0x00, 0x28, 0x00];
        assert_eq!(props, [(1, B(b"open_mess")), (3, V(7)), (4, V(0)), (5, B(&history))]);
        assert_eq!(fields(nested(&props, 5)), [(1, V(0)), (2, V(0)), (3, V(0)), (4, V(0)), (5, V(0))]);
    }

    #[test]
    fn the_login_payload_field_by_field() {
        let login = Login { user: 123_456_789_012_345, device: 7, lid: true, login_counter: 0, connect_attempts: 0 };
        let bytes = login_payload(&login);
        let payload = fields(&bytes);
        let agent = nested(&payload, 5);
        let info = nested(&payload, 6);
        // `passive` and `pull` are true; the counters are written at 0; no `pushName` (7), no
        // `devicePairingData` (19), no `lidDbMigrated` (41).
        let expected = [
            (1, V(123_456_789_012_345)),
            (3, V(1)),
            (5, B(agent)),
            (6, B(info)),
            (12, V(1)),
            (13, V(1)),
            (16, V(0)),
            (18, V(7)),
            (20, V(4)),
            (24, V(0)),
            (33, V(1)),
        ];
        assert_eq!(payload, expected);
        assert_eq!(bytes[bytes.len() - 3..], [0x88, 0x02, 0x01]);
        check_common(&payload);

        // A phone-number login has no `product`; device 0 and the counters are still written.
        let login = Login { user: 48_123_456_789, device: 0, lid: false, login_counter: 41, connect_attempts: 3 };
        let bytes = login_payload(&login);
        let payload = fields(&bytes);
        let expected =
            [(1, V(48_123_456_789)), (3, V(1)), (5, B(agent)), (6, B(info)), (12, V(1)), (13, V(1)), (16, V(3)), (18, V(0)), (24, V(41)), (33, V(1))];
        assert_eq!(payload, expected);
    }

    #[test]
    fn the_qr_text() {
        let noise: [u8; 32] = std::array::from_fn(|i| i as u8);
        let text = qr_text("2@abcDEF", &noise, &[0xFF; 32], &[0; 32]);
        // Standard alphabet (`+` and `/`), padded: 44 characters for 32 bytes.
        let expected = "2@abcDEF,AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=,//////////////////////////////////////////8=,AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=,9";
        assert_eq!(text, expected);
        assert_eq!(text.len(), "2@abcDEF".len() + 137);
        // The second standard-alphabet character that base64url lacks.
        assert!(qr_text("r", &[0xFB; 32], &noise, &noise).contains("+/v7"));
    }
}
