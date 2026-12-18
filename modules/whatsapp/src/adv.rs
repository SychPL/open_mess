//! The signed device identity of `pair-success` (spec 7; docs, "Pairing" and "Wire constants",
//! Signature scheme): what the phone sends after the scan is checked against the code that was
//! shown and the account's key, and countersigned with the device's identity key.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::ProtoError;
use crate::proto::{Reader, Value, Writer};
use crate::xeddsa::{self, KeyPair};

/// `ADVEncryptionType.HOSTED`, of an account or a device.
const HOSTED: u64 = 1;

const ACCOUNT_SIGNATURE: [u8; 2] = [6, 0];
const DEVICE_SIGNATURE: [u8; 2] = [6, 1];
/// Before the HMAC input of a hosted account, and in place of `ACCOUNT_SIGNATURE` for a hosted
/// device.
const HOSTED_ACCOUNT_SIGNATURE: [u8; 2] = [6, 5];

/// A device identity that passed its checks and carries our signature.
pub struct Signed {
    /// `ADVDeviceIdentity.keyIndex`: the `key-index` attribute of the answer.
    pub key_index: u32,
    /// The primary's account key (`accountSignatureKey`), which the answer leaves out and the
    /// device keeps.
    pub account_key: [u8; 32],
    /// The `ADVSignedDeviceIdentity` with the device signature and without the account key: the
    /// content of the answer's `device-identity`.
    pub identity: Vec<u8>,
}

/// Checks the content of `<device-identity>` and signs it.
///
/// `adv_secret` is the secret of the QR code that was shown on this connection, `identity` the
/// device's identity key pair, `random` 64 fresh random bytes for the signature.
/// `business_primary` says that the phone runs the business app, the only case in which the
/// client takes the HMAC of a hosted account with a prefix.
///
/// `ProtoError::Refused` means the HMAC or the account signature is wrong: the two failures the
/// client answers with the `not-authorized` error. Every other error ends the pairing with no
/// answer.
pub fn sign(
    device_identity: &[u8],
    adv_secret: &[u8; 32],
    business_primary: bool,
    identity: &KeyPair,
    random: &[u8; 64],
) -> Result<Signed, ProtoError> {
    // `ADVSignedDeviceIdentityHMAC`.
    let (mut signed, mut hmac, mut account_type) = (None, None, 0);
    let reader = Reader::new(device_identity);
    for field in reader.clone() {
        match field? {
            (1, Value::Bytes(bytes)) => signed = Some(bytes),
            (2, Value::Bytes(bytes)) => hmac = Some(bytes),
            (3, Value::Varint(value)) => account_type = value,
            _ => {}
        }
    }
    let (Some(signed), Some(hmac)) = (signed, hmac) else {
        return Err(ProtoError::Malformed("device identity"));
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(adv_secret).map_err(|_| ProtoError::Refused("pairing code"))?;
    if account_type == HOSTED && business_primary {
        mac.update(&HOSTED_ACCOUNT_SIGNATURE);
    }
    mac.update(signed);
    // Compared in constant time; a tag of another length is wrong too.
    mac.verify_slice(hmac).map_err(|_| ProtoError::Refused("pairing code"))?;

    // `ADVSignedDeviceIdentity`. A device signature the phone sent along is not read.
    let (mut details, mut account_key, mut account_signature) = (None, None, None);
    let reader = reader.nested(signed)?;
    for field in reader.clone() {
        match field? {
            (1, Value::Bytes(bytes)) => details = Some(bytes),
            (2, Value::Bytes(bytes)) => account_key = Some(bytes),
            (3, Value::Bytes(bytes)) => account_signature = Some(bytes),
            _ => {}
        }
    }
    let malformed = ProtoError::Malformed("signed device identity");
    let details = details.ok_or(malformed)?;
    let account_key: [u8; 32] = account_key.and_then(|bytes| bytes.try_into().ok()).ok_or(malformed)?;
    let account_signature: &[u8; 64] = account_signature.and_then(|bytes| bytes.try_into().ok()).ok_or(malformed)?;

    // `ADVDeviceIdentity`.
    let (mut key_index, mut device_type) = (None, 0);
    for field in reader.nested(details)? {
        match field? {
            (3, Value::Varint(value)) => key_index = Some(value),
            (5, Value::Varint(value)) => device_type = value,
            _ => {}
        }
    }

    let prefix = if device_type == HOSTED { HOSTED_ACCOUNT_SIGNATURE } else { ACCOUNT_SIGNATURE };
    if !xeddsa::verify(&account_key, &[&prefix[..], details, &identity.public].concat(), account_signature) {
        return Err(ProtoError::Refused("account signature"));
    }
    let device_signature = identity.sign(&[&DEVICE_SIGNATURE[..], details, &identity.public, &account_key].concat(), random);
    let key_index = key_index.and_then(|index| u32::try_from(index).ok()).ok_or(ProtoError::Malformed("device identity key index"))?;

    let mut answer = Writer::new();
    answer.bytes(1, details);
    answer.bytes(3, account_signature);
    answer.bytes(4, &device_signature);
    Ok(Signed { key_index, account_key, identity: answer.finish() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xeddsa::tests::{key, xorshift};

    const SECRET: [u8; 32] = [0x5E; 32];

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

    fn without(fields: &[(u32, Value)], absent: u32) -> Vec<u8> {
        message(&fields.iter().copied().filter(|field| field.0 != absent).collect::<Vec<_>>())
    }

    fn hmac_of(secret: &[u8], parts: &[&[u8]]) -> Vec<u8> {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        parts.iter().for_each(|part| mac.update(part));
        mac.finalize().into_bytes().to_vec()
    }

    /// What a phone makes for a device with the identity key `identity`.
    struct Phone {
        account: KeyPair,
        /// The fields of the `ADVDeviceIdentity`.
        details: Vec<u8>,
        account_signature_prefix: [u8; 2],
        account_type: Option<u64>,
        hmac_prefix: &'static [u8],
    }

    impl Phone {
        fn new() -> Self {
            let details = message(&[(1, Value::Varint(0x1234_5678)), (2, Value::Varint(1_700_000_000)), (3, Value::Varint(42))]);
            Phone { account: key(50), details, account_signature_prefix: [6, 0], account_type: None, hmac_prefix: &[] }
        }

        fn signed(&self, identity: &[u8; 32]) -> [(u32, Vec<u8>); 3] {
            let signature = self.account.sign(&[&self.account_signature_prefix[..], &self.details, identity].concat(), &[4; 64]);
            [(1, self.details.clone()), (2, self.account.public.to_vec()), (3, signature.to_vec())]
        }

        /// The `ADVSignedDeviceIdentityHMAC` around `signed`.
        fn wrap(&self, signed: &[u8]) -> Vec<u8> {
            let hmac = hmac_of(&SECRET, &[self.hmac_prefix, signed]);
            let mut fields = vec![(1, Value::Bytes(signed)), (2, Value::Bytes(&hmac))];
            fields.extend(self.account_type.map(|account_type| (3, Value::Varint(account_type))));
            message(&fields)
        }

        fn device_identity(&self, identity: &[u8; 32]) -> Vec<u8> {
            let signed = self.signed(identity);
            self.wrap(&message(&signed.each_ref().map(|(number, bytes)| (*number, Value::Bytes(bytes)))))
        }
    }

    fn check(device_identity: &[u8], business_primary: bool) -> Result<Signed, ProtoError> {
        sign(device_identity, &SECRET, business_primary, &key(1), &[8; 64])
    }

    fn error(device_identity: &[u8]) -> Option<ProtoError> {
        check(device_identity, false).err()
    }

    const WRONG_CODE: Option<ProtoError> = Some(ProtoError::Refused("pairing code"));
    const WRONG_ACCOUNT: Option<ProtoError> = Some(ProtoError::Refused("account signature"));

    #[test]
    fn a_good_identity_is_signed() {
        let (phone, identity) = (Phone::new(), key(1));
        let signed = check(&phone.device_identity(&identity.public), false).ok().unwrap();
        assert_eq!(signed.key_index, 42);
        assert_eq!(signed.account_key, phone.account.public);

        // The answer: `details` 1, `accountSignature` 3, `deviceSignature` 4, and no account key.
        let fields: Vec<_> = Reader::new(&signed.identity).map(Result::unwrap).collect();
        let [(1, Value::Bytes(details)), (3, Value::Bytes(account_signature)), (4, Value::Bytes(device_signature))] = fields[..] else {
            panic!("{fields:?}");
        };
        assert_eq!(details, phone.details);
        assert_eq!(account_signature, phone.signed(&identity.public)[2].1);
        // The device signature: by the identity key, over `06 01`, the details, the identity
        // public key and the account key.
        let signature: &[u8; 64] = device_signature.try_into().unwrap();
        let signed_bytes = [&[6, 1][..], &phone.details, &identity.public, &phone.account.public].concat();
        assert!(xeddsa::verify(&identity.public, &signed_bytes, signature));
        assert_eq!(*signature, identity.sign(&signed_bytes, &[8; 64]));

        // A device signature the phone sent, unknown fields and explicit E2EE types change nothing.
        let mut inner = phone.signed(&identity.public).to_vec();
        inner.push((4, vec![0xAA; 64]));
        inner.push((9, vec![1, 2, 3]));
        let inner = message(&inner.iter().map(|(number, bytes)| (*number, Value::Bytes(bytes))).collect::<Vec<_>>());
        let explicit = Phone { account_type: Some(0), ..Phone::new() };
        let again = check(&explicit.wrap(&inner), false).ok().unwrap();
        assert_eq!(again.identity, signed.identity);
    }

    #[test]
    fn a_wrong_hmac_is_refused() {
        let (phone, identity) = (Phone::new(), key(1));
        let good = phone.device_identity(&identity.public);
        // Another secret: the answer to another QR code.
        assert_eq!(sign(&good, &[0x5F; 32], false, &identity, &[8; 64]).err(), WRONG_CODE);
        // Any change to the HMAC, a shorter one, a longer one, an empty one.
        let fields: Vec<_> = Reader::new(&good).map(Result::unwrap).collect();
        let [(1, signed), (2, Value::Bytes(hmac))] = fields[..] else { panic!() };
        for bit in 0..hmac.len() * 8 {
            let mut wrong = hmac.to_vec();
            wrong[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(sign(&message(&[(1, signed), (2, Value::Bytes(&wrong))]), &SECRET, false, &identity, &[8; 64]).err(), WRONG_CODE);
        }
        for wrong in [&hmac[..31], &[hmac, &[0]].concat(), &[]] {
            assert_eq!(error(&message(&[(1, signed), (2, Value::Bytes(wrong))])), WRONG_CODE);
        }
        // What was signed is not what the HMAC covers.
        let other = Phone { account: key(51), ..Phone::new() }.device_identity(&identity.public);
        let [(1, other_signed), _] = Reader::new(&other).map(Result::unwrap).collect::<Vec<_>>()[..] else { panic!() };
        assert_eq!(error(&message(&[(1, other_signed), (2, Value::Bytes(hmac))])), WRONG_CODE);
        // The HMAC is checked first: a good one over rubbish gets past it and no further.
        assert_eq!(error(&phone.wrap(&[0x0B])), Some(ProtoError::Malformed("protobuf wire type")));
    }

    #[test]
    fn a_wrong_account_signature_is_refused() {
        let (phone, identity) = (Phone::new(), key(1));
        let fields = phone.signed(&identity.public);
        let rewrap = |fields: &[(u32, Vec<u8>)]| {
            phone.wrap(&message(&fields.iter().map(|(number, bytes)| (*number, Value::Bytes(bytes))).collect::<Vec<_>>()))
        };
        assert!(check(&rewrap(&fields), false).is_ok());

        // Signed for another device's identity key.
        assert_eq!(error(&phone.device_identity(&key(2).public)), WRONG_ACCOUNT);
        // Another account key than the one that signed.
        let mut other_key = fields.clone();
        other_key[1].1 = key(51).public.to_vec();
        assert_eq!(error(&rewrap(&other_key)), WRONG_ACCOUNT);
        // Changed details, a changed signature, the forbidden bits.
        let mut other_details = fields.clone();
        other_details[0].1 = message(&[(1, Value::Varint(0x1234_5678)), (2, Value::Varint(1_700_000_000)), (3, Value::Varint(43))]);
        assert_eq!(error(&rewrap(&other_details)), WRONG_ACCOUNT);
        for (at, mask) in [(0, 1), (40, 0x80), (63, 0x80), (63, 0x20)] {
            let mut damaged = fields.clone();
            damaged[2].1[at] ^= mask;
            assert_eq!(error(&rewrap(&damaged)), WRONG_ACCOUNT);
        }
        // The device-signature prefix is not the account-signature prefix.
        let confused = Phone { account_signature_prefix: [6, 1], ..Phone::new() };
        assert_eq!(error(&confused.device_identity(&identity.public)), WRONG_ACCOUNT);
    }

    #[test]
    fn hosted_prefixes() {
        let identity = key(1).public;
        let hosted_details =
            message(&[(1, Value::Varint(1)), (2, Value::Varint(2)), (3, Value::Varint(3)), (4, Value::Varint(1)), (5, Value::Varint(1))]);

        // The HMAC of a hosted account has the prefix `06 05` only when the phone runs the
        // business app; the prefix is then required, and otherwise wrong.
        for account_type in [None, Some(0), Some(1), Some(2)] {
            for prefixed in [false, true] {
                for business_primary in [false, true] {
                    let phone = Phone { account_type, hmac_prefix: if prefixed { &[6, 5] } else { &[] }, ..Phone::new() };
                    let expected = account_type == Some(1) && business_primary;
                    let result = check(&phone.device_identity(&identity), business_primary);
                    assert_eq!(result.is_ok(), prefixed == expected, "{account_type:?} {prefixed} {business_primary}");
                    assert!(result.is_ok() || result.err() == WRONG_CODE);
                }
            }
        }

        // The account signature of a hosted device (the inner `deviceType`, whatever the outer
        // account type) is over `06 05`, of any other device over `06 00`.
        for device_type in [None, Some(0), Some(1), Some(2)] {
            for prefix in [[6, 0], [6, 5], [6, 6]] {
                let mut fields = vec![(1, Value::Varint(1)), (3, Value::Varint(3)), (4, Value::Varint(1))];
                fields.extend(device_type.map(|device_type| (5, Value::Varint(device_type))));
                let phone = Phone { details: message(&fields), account_signature_prefix: prefix, ..Phone::new() };
                let expected = if device_type == Some(1) { [6, 5] } else { [6, 0] };
                let result = check(&phone.device_identity(&identity), false);
                assert_eq!(result.is_ok(), prefix == expected, "{device_type:?} {prefix:?}");
                assert!(result.is_ok() || result.err() == WRONG_ACCOUNT);
            }
        }

        // The device signature is over `06 01` for a hosted device too.
        let phone =
            Phone { details: hosted_details.clone(), account_signature_prefix: [6, 5], account_type: Some(1), hmac_prefix: &[6, 5], ..Phone::new() };
        let signed = check(&phone.device_identity(&identity), true).ok().unwrap();
        let [.., (4, Value::Bytes(signature))] = Reader::new(&signed.identity).map(Result::unwrap).collect::<Vec<_>>()[..] else { panic!() };
        let signed_bytes = [&[6, 1][..], &hosted_details, &identity, &phone.account.public].concat();
        assert!(xeddsa::verify(&identity, &signed_bytes, signature.try_into().unwrap()));
    }

    #[test]
    fn missing_fields_end_the_pairing_without_an_answer() {
        let (phone, identity) = (Phone::new(), key(1));
        let signed = phone.signed(&identity.public);
        let signed: Vec<_> = signed.iter().map(|(number, bytes)| (*number, Value::Bytes(bytes))).collect();

        // The outer message: `details` and `hmac`.
        let good = phone.device_identity(&identity.public);
        let outer: Vec<_> = Reader::new(&good).map(Result::unwrap).collect();
        let malformed = Some(ProtoError::Malformed("device identity"));
        assert_eq!(error(&[]), malformed);
        assert_eq!(error(&without(&outer, 1)), malformed);
        assert_eq!(error(&without(&outer, 2)), malformed);
        assert_eq!(error(&message(&[(1, Value::Varint(1)), outer[1]])), malformed);

        // The signed identity: `details`, a 32-byte account key and a 64-byte signature.
        let malformed = Some(ProtoError::Malformed("signed device identity"));
        for absent in 1..=3 {
            assert_eq!(error(&phone.wrap(&without(&signed, absent))), malformed, "field {absent}");
        }
        assert_eq!(error(&phone.wrap(&[])), malformed);
        let lengths: [(usize, &[u8]); 4] = [(1, &[0; 31]), (1, &[0; 33]), (2, &[0; 63]), (2, &[0; 65])];
        for (at, bytes) in lengths {
            let mut wrong = signed.clone();
            wrong[at].1 = Value::Bytes(bytes);
            assert_eq!(error(&phone.wrap(&message(&wrong))), malformed);
        }

        // The device identity: a `keyIndex` that fits 32 bits. The account signature is judged
        // first, as in the client.
        let malformed = Some(ProtoError::Malformed("device identity key index"));
        let no_index = Phone { details: message(&[(1, Value::Varint(1)), (2, Value::Varint(2))]), ..Phone::new() };
        assert_eq!(error(&no_index.device_identity(&identity.public)), malformed);
        assert_eq!(error(&no_index.device_identity(&key(2).public)), WRONG_ACCOUNT);
        assert_eq!(error(&Phone { details: Vec::new(), ..Phone::new() }.device_identity(&identity.public)), malformed);
        let wide = Phone { details: message(&[(3, Value::Varint(1 << 32))]), ..Phone::new() };
        assert_eq!(error(&wide.device_identity(&identity.public)), malformed);
        let zero = Phone { details: message(&[(3, Value::Varint(0))]), ..Phone::new() };
        assert_eq!(check(&zero.device_identity(&identity.public), false).ok().unwrap().key_index, 0);
        let largest = Phone { details: message(&[(3, Value::Varint(u64::from(u32::MAX)))]), ..Phone::new() };
        assert_eq!(check(&largest.device_identity(&identity.public), false).ok().unwrap().key_index, u32::MAX);
        let rubbish = Phone { details: vec![0x0B], ..Phone::new() };
        assert_eq!(error(&rubbish.device_identity(&identity.public)), Some(ProtoError::Malformed("protobuf wire type")));
    }

    #[test]
    fn random_identities_are_decided() {
        let (phone, identity) = (Phone::new(), key(1));
        let good = phone.device_identity(&identity.public);
        let mut random = xorshift(0xAD5);
        for round in 0..3000 {
            let mut input = if round % 2 == 0 { good.clone() } else { (0..random() % 200).map(|_| random() as u8).collect() };
            for _ in 0..1 + random() % 4 {
                let at = random() as usize % input.len().max(1);
                if let Some(byte) = input.get_mut(at) {
                    *byte = random() as u8;
                }
            }
            input.truncate(random() as usize % (input.len() + 1));
            assert_eq!(sign(&input, &SECRET, false, &identity, &[8; 64]).is_ok(), input == good, "round {round}");
        }
        // With a good HMAC over them, damaged inner messages get past the first check and are
        // decided by the rest.
        let signed = phone.signed(&identity.public);
        let inner = message(&signed.each_ref().map(|(number, bytes)| (*number, Value::Bytes(bytes))));
        for at in 0..inner.len() {
            let mut damaged = inner.clone();
            damaged[at] ^= 1 << (at % 7);
            assert!(check(&phone.wrap(&damaged), false).is_err(), "byte {at}");
        }
        // One bit is not read, by the client either: bit 255 of the account key. The device keeps
        // and signs the key as it was sent.
        let mut high = inner.clone();
        high[inner.len() - 2 - 64 - 1] ^= 0x80;
        let signed = check(&phone.wrap(&high), false).ok().unwrap();
        assert_eq!(signed.account_key[..31], phone.account.public[..31]);
        assert_eq!(signed.account_key[31], phone.account.public[31] | 0x80);
        for cut in 0..inner.len() {
            assert!(check(&phone.wrap(&inner[..cut]), false).is_err(), "cut {cut}");
        }
    }
}
