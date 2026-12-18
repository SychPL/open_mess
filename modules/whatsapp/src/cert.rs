//! The server's certificate chain (spec 5; docs, "Handshake" and "Wire constants", Certificate
//! root): the handshake payload of the `ServerHello`, checked before anything of ours is sent.

use crate::ProtoError;
use crate::proto::{Reader, Value};
use crate::xeddsa;

/// The Curve25519 public key that signs intermediate certificates, as built into the client
/// build the token tables came from. Its serial is 0.
pub const ROOT: [u8; 32] = [
    0x14, 0x23, 0x75, 0x57, 0x4D, 0x0A, 0x58, 0x71, 0x66, 0xAA, 0xE7, 0x1E, 0xBE, 0x51, 0x64, 0x37, 0xC4, 0xA2, 0x8B, 0x73, 0xE3, 0x69, 0x5C, 0x6C,
    0xE1, 0xF7, 0xF9, 0x54, 0x5D, 0xA8, 0xEE, 0x6B,
];
const ROOT_SERIAL: u64 = 0;

/// What the checks read of a `CertChain.NoiseCertificate`. `notBefore` and `notAfter` are left
/// unread: the client parses them and compares them with nothing, and the module has no trusted
/// clock.
struct Certificate<'a> {
    /// The raw `details`, the bytes the signature is over.
    details: &'a [u8],
    signature: &'a [u8; 64],
    serial: u64,
    issuer_serial: u64,
    key: &'a [u8],
}

/// A certificate must carry `details` and a 64-byte `signature`, and in its details `serial`,
/// `issuerSerial` and `key`; a value of 0 counts as present, an absent field does not.
fn certificate<'a>(chain: &Reader<'a>, bytes: &'a [u8], what: &'static str) -> Result<Certificate<'a>, ProtoError> {
    let malformed = ProtoError::Malformed(what);
    let (mut details, mut signature) = (None, None);
    let reader = chain.nested(bytes)?;
    for field in reader.clone() {
        match field? {
            (1, Value::Bytes(bytes)) => details = Some(bytes),
            (2, Value::Bytes(bytes)) => signature = Some(bytes),
            _ => {}
        }
    }
    let details = details.ok_or(malformed)?;
    let signature = signature.and_then(|bytes| bytes.try_into().ok()).ok_or(malformed)?;
    let (mut serial, mut issuer_serial, mut key) = (None, None, None);
    for field in reader.nested(details)? {
        match field? {
            (1, Value::Varint(value)) => serial = Some(value),
            (2, Value::Varint(value)) => issuer_serial = Some(value),
            (3, Value::Bytes(bytes)) => key = Some(bytes),
            _ => {}
        }
    }
    Ok(Certificate {
        details,
        signature,
        serial: serial.ok_or(malformed)?,
        issuer_serial: issuer_serial.ok_or(malformed)?,
        key: key.ok_or(malformed)?,
    })
}

/// Checks the `CertChain` the server sent against the key it used in the handshake, in the
/// client's order. `root` is `ROOT`; only tests pass another key.
pub fn verify(chain: &[u8], server_static: &[u8; 32], root: &[u8; 32]) -> Result<(), ProtoError> {
    // 1. Both certificates are there.
    let (mut leaf, mut intermediate) = (None, None);
    let reader = Reader::new(chain);
    for field in reader.clone() {
        match field? {
            (1, Value::Bytes(bytes)) => leaf = Some(bytes),
            (2, Value::Bytes(bytes)) => intermediate = Some(bytes),
            _ => {}
        }
    }
    let (Some(leaf), Some(intermediate)) = (leaf, intermediate) else {
        return Err(ProtoError::Malformed("certificate chain"));
    };
    // 2. The intermediate certificate is complete.
    let intermediate = certificate(&reader, intermediate, "intermediate certificate")?;
    // 3. The root issued it.
    if intermediate.issuer_serial != ROOT_SERIAL {
        return Err(ProtoError::Refused("intermediate certificate issuer"));
    }
    // 4. The root signed its raw details.
    if !xeddsa::verify(root, intermediate.details, intermediate.signature) {
        return Err(ProtoError::Refused("intermediate certificate signature"));
    }
    // 5. The leaf certificate is complete, and the intermediate issued it.
    let leaf = certificate(&reader, leaf, "leaf certificate")?;
    if leaf.issuer_serial != intermediate.serial {
        return Err(ProtoError::Refused("leaf certificate issuer"));
    }
    // 6. The intermediate's key, 32 bytes, signed the leaf's raw details.
    let key = intermediate.key.try_into().map_err(|_| ProtoError::Malformed("intermediate certificate key"))?;
    if !xeddsa::verify(key, leaf.details, leaf.signature) {
        return Err(ProtoError::Refused("leaf certificate signature"));
    }
    // 7. The leaf certifies the static key the server proved in the handshake.
    if leaf.key != server_static {
        return Err(ProtoError::Refused("leaf certificate key"));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::proto::Writer;
    use crate::xeddsa::KeyPair;
    use crate::xeddsa::tests::{hex, key, xorshift};

    /// The `(number, value)` fields of a `Details`, in the order given.
    type Fields<'a> = &'a [(u32, Value<'a>)];

    fn message(fields: Fields) -> Vec<u8> {
        let mut writer = Writer::new();
        for &(number, value) in fields {
            match value {
                Value::Varint(value) => writer.varint(number, value),
                Value::Bytes(bytes) => writer.bytes(number, bytes),
            }
        }
        writer.finish()
    }

    /// A certificate with these details, signed by `issuer`.
    fn signed(issuer: &KeyPair, details: Fields) -> Vec<u8> {
        let details = message(details);
        message(&[(1, Value::Bytes(&details)), (2, Value::Bytes(&issuer.sign(&details, &[9; 64])))])
    }

    fn chain_of(leaf: &[u8], intermediate: &[u8]) -> Vec<u8> {
        message(&[(1, Value::Bytes(leaf)), (2, Value::Bytes(intermediate))])
    }

    fn details<'a>(serial: u64, issuer_serial: u64, key: &'a [u8]) -> [(u32, Value<'a>); 5] {
        [
            (1, Value::Varint(serial)),
            (2, Value::Varint(issuer_serial)),
            (3, Value::Bytes(key)),
            (4, Value::Varint(1_700_000_000)),
            (5, Value::Varint(1_800_000_000)),
        ]
    }

    /// A valid chain under the test root `root` for a server whose static key is `server`.
    pub(crate) fn chain(root: &KeyPair, server: &[u8; 32]) -> Vec<u8> {
        let intermediate = key(0xCE27);
        chain_of(&signed(&intermediate, &details(77, 5, server)), &signed(root, &details(5, 0, &intermediate.public)))
    }

    #[test]
    fn the_pinned_root() {
        assert_eq!(ROOT, hex("142375574d0a587166aae71ebe516437c4a28b73e3695c6ce1f7f9545da8ee6b"));
    }

    #[test]
    fn a_valid_chain() {
        let (root, server) = (key(1), key(2));
        assert_eq!(verify(&chain(&root, &server.public), &server.public, &root.public), Ok(()));
        // The same chain is nothing under the pinned root.
        assert_eq!(verify(&chain(&root, &server.public), &server.public, &ROOT), Err(ProtoError::Refused("intermediate certificate signature")));
        // Unknown fields (the newer certificate format has some) and validity dates of any value,
        // or none, change nothing: the dates are not compared with a clock.
        let intermediate = key(3);
        let leaf_details =
            [(1, Value::Varint(9)), (2, Value::Varint(0)), (3, Value::Bytes(&server.public)), (6, Value::Bytes(b"extra")), (8, Value::Varint(1))];
        let mut leaf = signed(&intermediate, &leaf_details);
        leaf.extend(message(&[(3, Value::Bytes(b"signature extra"))]));
        let dated = [
            (1, Value::Varint(0)),
            (2, Value::Varint(0)),
            (3, Value::Bytes(&intermediate.public)),
            (4, Value::Varint(u64::MAX)),
            (5, Value::Varint(0)),
        ];
        let mut chain = chain_of(&leaf, &signed(&root, &dated));
        chain.extend(message(&[(9, Value::Varint(1))]));
        assert_eq!(verify(&chain, &server.public, &root.public), Ok(()));
    }

    #[test]
    fn each_check_fails_on_its_own() {
        let (root, intermediate, server, other) = (key(1), key(2), key(3), key(4));
        let good_intermediate = signed(&root, &details(5, 0, &intermediate.public));
        let good_leaf = signed(&intermediate, &details(77, 5, &server.public));
        let check = |leaf: &[u8], intermediate: &[u8]| verify(&chain_of(leaf, intermediate), &server.public, &root.public);
        assert_eq!(check(&good_leaf, &good_intermediate), Ok(()));

        // 1. A certificate is missing.
        let missing = Err(ProtoError::Malformed("certificate chain"));
        assert_eq!(verify(&[], &server.public, &root.public), missing);
        assert_eq!(verify(&message(&[(1, Value::Bytes(&good_leaf))]), &server.public, &root.public), missing);
        assert_eq!(verify(&message(&[(2, Value::Bytes(&good_intermediate))]), &server.public, &root.public), missing);
        assert_eq!(verify(&message(&[(1, Value::Varint(1)), (2, Value::Bytes(&good_intermediate))]), &server.public, &root.public), missing);

        // 2. The intermediate lacks a part. A present 0 is not a missing field.
        let incomplete = Err(ProtoError::Malformed("intermediate certificate"));
        let full = details(5, 0, &intermediate.public);
        for absent in 1..=3 {
            let partial: Vec<_> = full.iter().copied().filter(|(number, _)| *number != absent).collect();
            assert_eq!(check(&good_leaf, &signed(&root, &partial)), incomplete, "field {absent}");
        }
        let body = message(&full);
        let signature = root.sign(&body, &[9; 64]);
        assert_eq!(check(&good_leaf, &message(&[(1, Value::Bytes(&body))])), incomplete);
        assert_eq!(check(&good_leaf, &message(&[(2, Value::Bytes(&signature))])), incomplete);
        assert_eq!(check(&good_leaf, &message(&[(1, Value::Bytes(&body)), (2, Value::Bytes(&signature[..63]))])), incomplete);
        assert_eq!(check(&good_leaf, &message(&[(1, Value::Bytes(&body)), (2, Value::Bytes(&[&signature[..], &[0]].concat()))])), incomplete);
        assert_eq!(check(&good_leaf, &[0x0B]), Err(ProtoError::Malformed("protobuf wire type")));

        // 3. The intermediate names an issuer other than the root.
        let issuer = Err(ProtoError::Refused("intermediate certificate issuer"));
        assert_eq!(check(&good_leaf, &signed(&root, &details(5, 1, &intermediate.public))), issuer);

        // 4. The root did not sign the intermediate's details.
        let unsigned = Err(ProtoError::Refused("intermediate certificate signature"));
        assert_eq!(check(&good_leaf, &signed(&other, &details(5, 0, &intermediate.public))), unsigned);
        assert_eq!(verify(&chain_of(&good_leaf, &good_intermediate), &server.public, &other.public), unsigned);
        // The signature is over the raw bytes: the same fields in another order do not pass.
        let mut reordered = full;
        reordered.swap(0, 1);
        assert_eq!(check(&good_leaf, &message(&[(1, Value::Bytes(&message(&reordered))), (2, Value::Bytes(&signature))])), unsigned);

        // 5. The leaf lacks a part, or names another issuer than the intermediate.
        let incomplete = Err(ProtoError::Malformed("leaf certificate"));
        let full = details(77, 5, &server.public);
        for absent in 1..=3 {
            let partial: Vec<_> = full.iter().copied().filter(|(number, _)| *number != absent).collect();
            assert_eq!(check(&signed(&intermediate, &partial), &good_intermediate), incomplete, "field {absent}");
        }
        assert_eq!(check(&message(&[(1, Value::Bytes(&message(&full)))]), &good_intermediate), incomplete);
        let issuer = Err(ProtoError::Refused("leaf certificate issuer"));
        assert_eq!(check(&signed(&intermediate, &details(77, 0, &server.public)), &good_intermediate), issuer);
        assert_eq!(check(&signed(&intermediate, &details(77, 6, &server.public)), &good_intermediate), issuer);

        // 6. The intermediate's key did not sign the leaf's details, or is no key.
        let unsigned = Err(ProtoError::Refused("leaf certificate signature"));
        assert_eq!(check(&signed(&other, &details(77, 5, &server.public)), &good_intermediate), unsigned);
        assert_eq!(check(&signed(&root, &details(77, 5, &server.public)), &good_intermediate), unsigned);
        let short = signed(&root, &details(5, 0, &intermediate.public[..31]));
        assert_eq!(check(&good_leaf, &short), Err(ProtoError::Malformed("intermediate certificate key")));

        // 7. The leaf certifies another key than the server's.
        let key_mismatch = Err(ProtoError::Refused("leaf certificate key"));
        assert_eq!(check(&signed(&intermediate, &details(77, 5, &other.public)), &good_intermediate), key_mismatch);
        assert_eq!(check(&signed(&intermediate, &details(77, 5, &server.public[..31])), &good_intermediate), key_mismatch);
        assert_eq!(verify(&chain_of(&good_leaf, &good_intermediate), &other.public, &root.public), key_mismatch);
    }

    #[test]
    fn damaged_chains_are_refused() {
        let (root, server) = (key(1), key(2));
        let good = chain(&root, &server.public);
        // A flipped bit at any position breaks a length, a field, a signature or what was signed.
        for at in 0..good.len() {
            let mut damaged = good.clone();
            damaged[at] ^= 1 << (at % 8);
            assert!(verify(&damaged, &server.public, &root.public).is_err(), "byte {at}");
        }
        for cut in 0..good.len() {
            assert!(verify(&good[..cut], &server.public, &root.public).is_err(), "cut {cut}");
        }
        let mut random = xorshift(0xCE27);
        for round in 0..3000 {
            let mut input = if round % 2 == 0 { good.clone() } else { (0..random() % 200).map(|_| random() as u8).collect() };
            for _ in 0..1 + random() % 4 {
                let at = random() as usize % input.len().max(1);
                if let Some(byte) = input.get_mut(at) {
                    *byte = random() as u8;
                }
            }
            input.truncate(random() as usize % (input.len() + 1));
            if input != good {
                assert!(verify(&input, &server.public, &root.public).is_err());
            }
        }
    }
}
