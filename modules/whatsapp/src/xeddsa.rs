//! Curve25519 keys and the client's signature scheme (spec 5; docs, "Wire constants", Signature
//! scheme).
//!
//! A signature is made with an X25519 private key and checked with an X25519 public key. The
//! check is the client's own, which is laxer than a strict Ed25519 verifier: it does not require
//! `S < L` and takes small-order points. The server's certificates and the phone's account
//! signature are judged by exactly that rule, so nothing here calls a high-level verifier.

use curve25519_dalek::edwards::{CompressedEdwardsY, EdwardsPoint};
use curve25519_dalek::montgomery::MontgomeryPoint;
use curve25519_dalek::scalar::Scalar;
use sha2::{Digest, Sha512};

/// `u = -1`, the one coordinate `y = (u - 1) / (u + 1)` has no value for. The client's field
/// inversion gives 0 there, so its `y` is 0.
const MINUS_ONE: [u8; 32] = {
    let mut u = [0xFF; 32];
    u[0] = 0xEC;
    u[31] = 0x7F;
    u
};

/// An X25519 key pair. It has no `Debug` on purpose: a private key must never reach a log.
#[derive(Clone)]
pub struct KeyPair {
    pub(crate) private: [u8; 32],
    pub public: [u8; 32],
}

impl KeyPair {
    /// The key pair of 32 random bytes, clamped as the client clamps a new private key. A
    /// private key that was clamped before gives the same pair again.
    pub fn new(mut private: [u8; 32]) -> Self {
        private[0] &= 248;
        private[31] = 64 | (private[31] & 63);
        KeyPair { private, public: MontgomeryPoint::mul_base_clamped(private).to_bytes() }
    }

    /// The X25519 shared secret with another party's public key. As in the client, an all-zero
    /// result (a small-order public key) is not refused.
    pub fn agree(&self, public: &[u8; 32]) -> [u8; 32] {
        MontgomeryPoint(*public).mul_clamped(self.private).to_bytes()
    }

    /// Signs `message`. `random` must be 64 fresh random bytes for every signature.
    pub fn sign(&self, message: &[u8], random: &[u8; 64]) -> [u8; 64] {
        let k = Scalar::from_bytes_mod_order(self.private);
        // The Ed25519 public key of the scalar, its sign bit kept. `k` is never negated.
        let a = EdwardsPoint::mul_base(&k).compress().to_bytes();
        // The nonce hash takes the private key's bytes as they are, not reduced.
        let r =
            scalar(Sha512::new().chain_update([0xFE]).chain_update([0xFF; 31]).chain_update(self.private).chain_update(message).chain_update(random));
        let big_r = EdwardsPoint::mul_base(&r).compress().to_bytes();
        let h = scalar(Sha512::new().chain_update(big_r).chain_update(a).chain_update(message));
        let mut s = (r + h * k).to_bytes();
        // `S` is below 2^253, so bit 7 of the last byte is free for the sign bit of `A`.
        s[31] = (s[31] & 0x7F) | (a[31] & 0x80);
        let mut signature = [0; 64];
        let (first, second) = signature.split_at_mut(32);
        first.copy_from_slice(&big_r);
        second.copy_from_slice(&s);
        signature
    }
}

/// Whether `signature` is one of `message` under the X25519 public key `public` (32 raw bytes,
/// without the `05` type byte), by the client's rule.
pub fn verify(public: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
    let (Some(r), Some(&(mut s))) = (signature.first_chunk::<32>(), signature.last_chunk::<32>()) else {
        return false;
    };
    if s[31] & 0x60 != 0 {
        return false;
    }
    let sign = s[31] & 0x80;
    s[31] &= 0x7F;
    // The Edwards `y` of the Montgomery `u` (bit 255 of `u` is ignored), then the sign bit the
    // signature carries. A `u` on the twist has no point and is refused, as in the client.
    let mut u = *public;
    u[31] &= 0x7F;
    let y = if u == MINUS_ONE { Some([0; 32]) } else { MontgomeryPoint(u).to_edwards(0).map(|point| point.compress().to_bytes()) };
    let Some(mut a) = y else {
        return false;
    };
    a[31] |= sign;
    ed25519(&a, message, r, s)
}

/// The Ed25519 equation as the client's library checks it: `R' = S * B - h * A` with
/// `h = SHA-512(R || A || M) mod L`, and the packed `R'` compared with `R` byte for byte. `A` is
/// hashed as given. No `S < L`, no small-order test.
fn ed25519(a: &[u8; 32], message: &[u8], r: &[u8; 32], s: [u8; 32]) -> bool {
    let Some(point) = CompressedEdwardsY(*a).decompress() else {
        return false;
    };
    let h = scalar(Sha512::new().chain_update(r).chain_update(a).chain_update(message));
    // `B` has order `L`, so reducing `S` changes nothing of `S * B`.
    let s = Scalar::from_bytes_mod_order(s);
    EdwardsPoint::vartime_double_scalar_mul_basepoint(&h, &-point, &s).compress().to_bytes() == *r
}

fn scalar(hash: Sha512) -> Scalar {
    Scalar::from_bytes_mod_order_wide(&hash.finalize().into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn hex<const N: usize>(text: &str) -> [u8; N] {
        let digits: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).map(|b| (b as char).to_digit(16).unwrap() as u8).collect();
        let bytes: Vec<u8> = digits.chunks(2).map(|pair| pair[0] << 4 | pair[1]).collect();
        bytes.try_into().unwrap()
    }

    pub(crate) fn xorshift(mut state: u64) -> impl FnMut() -> u64 {
        move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        }
    }

    pub(crate) fn random_bytes<const N: usize>(random: &mut impl FnMut() -> u64) -> [u8; N] {
        std::array::from_fn(|_| random() as u8)
    }

    /// A test key pair; the same seed gives the same pair.
    pub(crate) fn key(seed: u64) -> KeyPair {
        KeyPair::new(random_bytes(&mut xorshift(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)))
    }

    /// The group order `L`, little-endian (RFC 8032, 5.1).
    const L: [u8; 32] = [
        0xED, 0xD3, 0xF5, 0x5C, 0x1A, 0x63, 0x12, 0x58, 0xD6, 0x9C, 0xF7, 0xA2, 0xDE, 0xF9, 0xDE, 0x14, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0x10,
    ];

    /// `S + L`, the same scalar in a form a strict verifier refuses.
    fn plus_l(signature: &[u8; 64]) -> [u8; 64] {
        let mut out = *signature;
        let mut carry = 0u16;
        for (byte, l) in out[32..].iter_mut().zip(L) {
            let sum = u16::from(*byte) + u16::from(l) + carry;
            *byte = sum as u8;
            carry = sum >> 8;
        }
        assert_eq!(carry, 0);
        out
    }

    #[test]
    fn clamping_and_x25519_vectors() {
        // The client's clamp: `k[0] &= 248`, `k[31] = 64 | (k[31] & 63)`.
        assert_eq!(KeyPair::new([0xFF; 32]).private, hex("f8ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f"));
        assert_eq!(KeyPair::new([0; 32]).private, hex("0000000000000000000000000000000000000000000000000000000000000040"));
        let pair = key(1);
        assert_eq!(KeyPair::new(pair.private).private, pair.private);
        assert_eq!(KeyPair::new(pair.private).public, pair.public);

        // RFC 7748, 5.2: the two X25519 vectors (the second has bit 255 of `u` set).
        let vectors = [
            (
                "a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4",
                "e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c",
                "c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552",
            ),
            (
                "4b66e9d4d1b4673c5ad22691957d6af5c11b6421e0ea01d42ca4169e7918ba0d",
                "e5210f12786811d3f4b7959d0538ae2c31dbe7106fc03c3efc4cd549c715a493",
                "95cbde9476e8907d7aade45cb4b873f88b595a68799fa152e6f8f7647aac7957",
            ),
        ];
        for (scalar, u, out) in vectors {
            assert_eq!(KeyPair::new(hex(scalar)).agree(&hex(u)), hex::<32>(out));
        }
        // RFC 7748, 5.2: one iteration from k = u = 9.
        let nine = hex("0900000000000000000000000000000000000000000000000000000000000000");
        assert_eq!(KeyPair::new(nine).agree(&nine), hex::<32>("422c8e7a6227d7bca1350b3e2bb7279f7897b87bb6854b783c60e80311ae3079"));
        // RFC 7748, 6.1: Alice and Bob.
        let alice = KeyPair::new(hex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a"));
        let bob = KeyPair::new(hex("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb"));
        assert_eq!(alice.public, hex("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"));
        assert_eq!(bob.public, hex("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f"));
        let shared = hex::<32>("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");
        assert_eq!(alice.agree(&bob.public), shared);
        assert_eq!(bob.agree(&alice.public), shared);
    }

    #[test]
    fn known_answers() {
        // Made by a separate implementation of the doc's formulas in plain integer arithmetic
        // (no curve library): private key, X25519 public key, sign bit of `A`, signature. The
        // message and the 64 "random" bytes 00..3F are the same for both.
        let message = b"open_mess xeddsa known answer";
        let random: [u8; 64] = std::array::from_fn(|i| i as u8);
        let answers = [
            (
                "4014f3c00949347dd98c7f39a7b6f49c8826f263ba5156b37b56dac1e689e153",
                "eb91bb8832f6a85a2fc6c09cf5f5e9ceff0f83f95d33e2e68218cf4dc08cbf04",
                0x80,
                "dabd9403f56bad4f8591aa69a4827ce73756985f649809f4d411d94792499bf3
                 af3fdd18ba61b06a752680b7ab4bc9aea8ce6fba545d8ff6b999796af9b99a86",
            ),
            (
                "a083d903df98cd436e663e5e8363dbb75dd4540c019a84eaafe6694113cea76e",
                "8489e866a22091e1da41e36c97baa51e00c5c4ed274a70595436e127da83715c",
                0x00,
                "0eaa665d94619c159b0deab49560c7fa82e4b6f6cc11e2b1e4259255db4538e0
                 f69f72c1ad2e189051d3273023a71a91fec993a187c6744f5daf91389f4a5e05",
            ),
        ];
        for (private, public, sign, signature) in answers {
            let pair = KeyPair::new(hex(private));
            assert_eq!(pair.private, hex(private));
            assert_eq!(pair.public, hex(public));
            let signature = hex::<64>(signature);
            assert_eq!(signature[63] & 0x80, sign);
            assert_eq!(pair.sign(message, &random), signature);
            assert!(verify(&pair.public, message, &signature));
        }
    }

    #[test]
    fn rfc_8032_vectors() {
        // RFC 8032, 7.1, tests 1 to 3: public key, message, signature.
        let vectors: [(&str, &[u8], &str); 3] = [
            (
                "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
                &[],
                "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155
                 5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
            ),
            (
                "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
                &[0x72],
                "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da
                 085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
            ),
            (
                "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
                &[0xAF, 0x82],
                "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac
                 18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
            ),
        ];
        for (public, message, signature) in vectors {
            let a: [u8; 32] = hex(public);
            let signature: [u8; 64] = hex(signature);
            let (r, s) = (*signature.first_chunk::<32>().unwrap(), *signature.last_chunk::<32>().unwrap());
            // The equation itself.
            assert!(ed25519(&a, message, &r, s));
            assert!(!ed25519(&a, b"other", &r, s));
            // And through the Montgomery form of the same key, which is how the client is given
            // a key. All three keys have sign bit 0, so the signature needs no change, and with
            // the bit set it names the other point and fails.
            assert_eq!(a[31] & 0x80, 0);
            let u = CompressedEdwardsY(a).decompress().unwrap().to_montgomery().to_bytes();
            assert!(verify(&u, message, &signature));
            let mut flipped = signature;
            flipped[63] |= 0x80;
            assert!(!verify(&u, message, &flipped));
        }
    }

    #[test]
    fn sign_then_verify() {
        let mut random = xorshift(0x5EED);
        let mut signs = [0, 0];
        for seed in 0..50 {
            let pair = key(seed);
            let other = key(seed + 1000);
            let message: Vec<u8> = (0..random() % 300).map(|_| random() as u8).collect();
            let signature = pair.sign(&message, &random_bytes(&mut random));
            signs[usize::from(signature[63] >> 7)] += 1;
            assert_eq!(signature[63] & 0x60, 0);
            assert!(verify(&pair.public, &message, &signature), "seed {seed}");
            // Bit 255 of the public key is not read.
            let mut high = pair.public;
            high[31] |= 0x80;
            assert!(verify(&high, &message, &signature));

            // The wrong key, another message, and any one flipped bit are refused.
            assert!(!verify(&other.public, &message, &signature));
            assert!(!verify(&pair.public, &[&message[..], b"x"].concat(), &signature));
            let mut flipped = signature;
            let bit = random() as usize % 512;
            flipped[bit / 8] ^= 1 << (bit % 8);
            assert!(!verify(&pair.public, &message, &flipped), "seed {seed} bit {bit}");
            let mut wrong_sign = signature;
            wrong_sign[63] ^= 0x80;
            assert!(!verify(&pair.public, &message, &wrong_sign));

            // A fresh random value gives another signature of the same message, also good.
            let again = pair.sign(&message, &random_bytes(&mut random));
            assert_ne!(again, signature);
            assert!(verify(&pair.public, &message, &again));
        }
        // Both sign-bit cases occurred.
        assert!(signs[0] > 5 && signs[1] > 5, "{signs:?}");
    }

    #[test]
    fn the_nonce_and_the_equation_follow_the_doc() {
        // The parts of a signature, computed here step by step.
        let pair = key(7);
        let message = b"message";
        let random = [0x5A; 64];
        let signature = pair.sign(message, &random);
        let mut input = vec![0xFE];
        input.extend([0xFF; 31]);
        input.extend(pair.private);
        input.extend(message);
        input.extend(random);
        assert_eq!(input.len(), message.len() + 128);
        let r = Scalar::from_bytes_mod_order_wide(&Sha512::digest(&input).into());
        let big_r = EdwardsPoint::mul_base(&r).compress().to_bytes();
        assert_eq!(signature[..32], big_r);
        let k = Scalar::from_bytes_mod_order(pair.private);
        let a = EdwardsPoint::mul_base(&k).compress().to_bytes();
        // `A` maps to the X25519 public key, and its sign bit is the one in the signature.
        assert_eq!(CompressedEdwardsY(a).decompress().unwrap().to_montgomery().to_bytes(), pair.public);
        assert_eq!(signature[63] & 0x80, a[31] & 0x80);
        let h = Scalar::from_bytes_mod_order_wide(&Sha512::digest([&big_r[..], &a, message].concat()).into());
        let mut s = (r + h * k).to_bytes();
        s[31] |= a[31] & 0x80;
        assert_eq!(signature[32..], s);
    }

    #[test]
    fn forbidden_bits_are_refused() {
        let pair = key(3);
        let signature = pair.sign(b"m", &[1; 64]);
        assert!(verify(&pair.public, b"m", &signature));
        for bits in [0x20, 0x40, 0x60] {
            let mut marked = signature;
            marked[63] |= bits;
            assert!(!verify(&pair.public, b"m", &marked));
        }
        // A scalar that would verify but for those bits: `S + 2L` and `S + 3L` are the same
        // scalar and reach bit 253 or 254.
        let twice = plus_l(&plus_l(&signature));
        assert_ne!(twice[63] & 0x60, 0);
        assert!(!verify(&pair.public, b"m", &twice));
    }

    #[test]
    fn a_non_canonical_s_is_accepted_as_the_client_does() {
        for seed in 0..50 {
            let pair = key(seed);
            let signature = pair.sign(b"m", &[seed as u8; 64]);
            let mut bare = signature;
            bare[63] &= 0x7F;
            // `S + L` is not below `L`, which a strict verifier refuses; the client does not look.
            let mut longer = plus_l(&bare);
            assert_eq!(longer[63] & 0xE0, 0);
            assert!(Scalar::from_canonical_bytes(*longer.last_chunk::<32>().unwrap()).is_none().unwrap_u8() == 1);
            longer[63] |= signature[63] & 0x80;
            assert!(verify(&pair.public, b"m", &longer), "seed {seed}");
        }
    }

    #[test]
    fn small_order_keys_are_not_refused() {
        // `u = 0` is the point of order 2 and `u = -1` gives `y = 0`, a point of order 4. The
        // client's check has no small-order test, so a signature can be found for them: with
        // `R = S * B`, whenever `h * A` is the identity. A strict verifier refuses both keys.
        let mut zero_seen = [false, false];
        for (u, order) in [([0; 32], 2u64), (MINUS_ONE, 4)] {
            for sign in [0x00, 0x80] {
                let mut found = false;
                for attempt in 0..64u8 {
                    let s = Scalar::from_bytes_mod_order([attempt + 1; 32]);
                    let r = EdwardsPoint::mul_base(&s).compress().to_bytes();
                    let mut a = if u == MINUS_ONE { [0; 32] } else { MontgomeryPoint(u).to_edwards(0).unwrap().compress().to_bytes() };
                    a[31] |= sign;
                    assert!(CompressedEdwardsY(a).decompress().unwrap().is_small_order());
                    let h = Scalar::from_bytes_mod_order_wide(&Sha512::digest([&r[..], &a, b"m"].concat()).into());
                    let mut signature = [0; 64];
                    signature[..32].copy_from_slice(&r);
                    signature[32..].copy_from_slice(&s.to_bytes());
                    signature[63] |= sign;
                    let multiple = u64::from(h.to_bytes()[0]) % order == 0;
                    assert_eq!(verify(&u, b"m", &signature), multiple, "attempt {attempt}");
                    found |= multiple;
                }
                assert!(found);
                zero_seen[usize::from(sign >> 7)] = true;
            }
        }
        assert_eq!(zero_seen, [true, true]);
    }

    #[test]
    fn keys_without_a_point_are_refused() {
        // About half of all `u` are on the twist: no Edwards point, so no signature verifies.
        let mut random = xorshift(99);
        let mut twist = 0;
        for _ in 0..200 {
            let u: [u8; 32] = random_bytes(&mut random);
            let signature: [u8; 64] = random_bytes(&mut random);
            assert!(!verify(&u, b"m", &signature));
            let mut masked = u;
            masked[31] &= 0x7F;
            twist += usize::from(MontgomeryPoint(masked).to_edwards(0).is_none());
        }
        assert!(twist > 50 && twist < 150, "{twist}");
        assert!(!verify(&[0; 32], b"", &[0xFF; 64]));
    }
}
