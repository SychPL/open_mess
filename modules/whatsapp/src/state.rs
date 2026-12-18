//! The account's persisted state and its sealing (spec 9).
//!
//! A device is what one pairing produced. Its secret `key-<generation>` holds a random key, its
//! storage value `device/<generation>` the device sealed under that key, and the one storage
//! value `registry` says which device is the current one and which ones are owed a removal.
//! Writing the registry is the commit point of every change.

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::host::{self, Host, WARN};
use crate::proto::{Reader, Value, Writer};
use crate::xeddsa::KeyPair;

/// The most devices that wait for their removal; one more pushes out the oldest.
pub const MAX_OWED: usize = 4;
/// Failed removal attempts after which an owed device is given up.
pub const MAX_ATTEMPTS: u32 = 3;

const REGISTRY: &str = "registry";
const BLOB_VERSION: u8 = 1;
const AAD: &[u8] = b"open_mess/whatsapp/device/1";
const GIVEN_UP: &str = "a linked device could not be removed from the account; remove it on the phone";

/// A device of an account: its user's digits and its device number.
pub type DeviceId = (u64, u8);

/// What one pairing produced. No `Debug`: all of it is secret or identifying.
#[derive(Clone)]
pub struct Device {
    pub noise: KeyPair,
    pub identity: KeyPair,
    pub registration_id: u32,
    pub signed_pre_key: KeyPair,
    pub signed_pre_key_signature: [u8; 64],
    /// The signed device identity as it was sent in `pair-device-sign`.
    pub adv_identity: Vec<u8>,
    /// The primary device's account key.
    pub account_key: [u8; 32],
    pub lid: DeviceId,
    pub phone: Option<DeviceId>,
    /// The server removed the device: it never logs in again.
    pub revoked: bool,
    pub login_counter: u32,
}

impl Device {
    fn encode(&self) -> Vec<u8> {
        let mut out = Writer::new();
        out.bytes(1, &self.noise.private);
        out.bytes(2, &self.identity.private);
        out.varint(3, self.registration_id.into());
        out.bytes(4, &self.signed_pre_key.private);
        out.bytes(5, &self.signed_pre_key_signature);
        out.bytes(6, &self.adv_identity);
        out.bytes(7, &self.account_key);
        out.varint(8, self.lid.0);
        out.varint(9, self.lid.1.into());
        if let Some((user, device)) = self.phone {
            out.varint(10, user);
            out.varint(11, device.into());
        }
        out.varint(12, self.revoked.into());
        out.varint(13, self.login_counter.into());
        out.finish()
    }

    fn decode(bytes: &[u8]) -> Option<Device> {
        let (mut keys, mut numbers) = ([None; 8], [None; 14]);
        for field in Reader::new(bytes) {
            match field.ok()? {
                (number, Value::Bytes(value)) => *keys.get_mut(number as usize)? = Some(value),
                (number, Value::Varint(value)) => *numbers.get_mut(number as usize)? = Some(value),
            }
        }
        let [_, noise, identity, _, pre_key, signature, adv_identity, account_key] = keys;
        let key = |bytes: Option<&[u8]>| Some(KeyPair::new(bytes?.try_into().ok()?));
        let number = |at: usize| numbers.get(at).copied().flatten();
        let small = |at: usize| number(at).and_then(|value| u8::try_from(value).ok());
        Some(Device {
            noise: key(noise)?,
            identity: key(identity)?,
            registration_id: u32::try_from(number(3)?).ok()?,
            signed_pre_key: key(pre_key)?,
            signed_pre_key_signature: signature?.try_into().ok()?,
            adv_identity: adv_identity?.to_vec(),
            account_key: account_key?.try_into().ok()?,
            lid: (number(8)?, small(9)?),
            phone: match number(10) {
                Some(user) => Some((user, small(11)?)),
                None => None,
            },
            revoked: number(12)? != 0,
            login_counter: u32::try_from(number(13)?).ok()?,
        })
    }
}

fn cipher(key: &[u8; 32]) -> Aes256Gcm {
    Aes256Gcm::new(key.into())
}

fn aad(account: &str, generation: u64) -> Vec<u8> {
    // The generation has a fixed width, so the account's end is where it begins.
    [AAD, account.as_bytes(), &generation.to_be_bytes()].concat()
}

/// `01 || nonce || AES-256-GCM(key, device)`, bound to its account and generation.
fn seal(key: &[u8; 32], nonce: [u8; 12], account: &str, generation: u64, device: &Device) -> Option<Vec<u8>> {
    let sealed = cipher(key).encrypt(&nonce.into(), Payload { msg: &device.encode(), aad: &aad(account, generation) }).ok()?;
    Some([&[BLOB_VERSION][..], &nonce, &sealed].concat())
}

fn open(key: &[u8; 32], account: &str, generation: u64, blob: &[u8]) -> Option<Device> {
    let (&BLOB_VERSION, rest) = blob.split_first()? else {
        return None;
    };
    let (nonce, sealed) = rest.split_first_chunk::<12>()?;
    let device = cipher(key).decrypt(&(*nonce).into(), Payload { msg: sealed, aad: &aad(account, generation) }).ok()?;
    Device::decode(&device)
}

fn blob_name(generation: u64) -> String {
    format!("device/{generation}")
}

fn secret_name(generation: u64) -> String {
    format!("key-{generation}")
}

fn key(host: &mut impl Host, account: &str, generation: u64) -> Option<[u8; 32]> {
    STANDARD.decode(host.secret_get(account, &secret_name(generation))?).ok()?.try_into().ok()
}

/// Whether the device's secret is there. A read that failed answers false too (spec 9).
pub fn has_secret(host: &mut impl Host, account: &str, generation: u64) -> bool {
    host.secret_get(account, &secret_name(generation)).is_some()
}

/// The device, or `None` when its secret or blob is missing, unreadable or not authentic. That
/// only ever means "this device cannot be used now": nothing is deleted on that basis.
pub fn load_device(host: &mut impl Host, account: &str, generation: u64) -> Option<Device> {
    let key = key(host, account, generation)?;
    open(&key, account, generation, &host.storage_get(&blob_name(generation))?)
}

/// Seals a changed device again under its key, with a fresh nonce.
/// ponytail: the blob is rewritten in place, relying on SQLite's atomic write (spec 9).
pub fn save_device(host: &mut impl Host, account: &str, generation: u64, device: &Device) -> bool {
    let sealed = key(host, account, generation).zip(host::random(host)).and_then(|(key, nonce)| seal(&key, nonce, account, generation, device));
    sealed.is_some_and(|blob| host.storage_set(&blob_name(generation), &blob))
}

/// The secret first: it is what makes the blob readable, and `storage.delete` reports nothing.
fn delete_device(host: &mut impl Host, account: &str, generation: u64) {
    host.secret_delete(account, &secret_name(generation));
    host.storage_delete(&blob_name(generation));
}

/// The connected account and its current device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    pub account: String,
    pub generation: u64,
    /// The core has called `restore` for the account.
    pub confirmed: bool,
}

/// A device the phone may list that is not the current one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owed {
    pub account: String,
    pub generation: u64,
    /// Failed removal attempts so far.
    pub attempts: u32,
}

/// The one stored value everything is decided from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Registry {
    pub slot: Option<Slot>,
    pub owed: Vec<Owed>,
    pub last_generation: u64,
}

impl Registry {
    /// A value that is missing, unreadable or damaged reads as the empty registry (spec 9):
    /// nothing is removed or deleted on that basis.
    pub fn load(host: &mut impl Host) -> Registry {
        host.storage_get(REGISTRY).and_then(|bytes| Registry::decode(&bytes)).unwrap_or_default()
    }

    fn save(&self, host: &mut impl Host) -> bool {
        host.storage_set(REGISTRY, &self.encode())
    }

    fn encode(&self) -> Vec<u8> {
        let entry = |account: &str, generation: u64, number: u64| {
            let mut entry = Writer::new();
            entry.bytes(1, account.as_bytes());
            entry.varint(2, generation);
            entry.varint(3, number);
            entry.finish()
        };
        let mut out = Writer::new();
        if let Some(slot) = &self.slot {
            out.bytes(1, &entry(&slot.account, slot.generation, slot.confirmed.into()));
        }
        for owed in &self.owed {
            out.bytes(2, &entry(&owed.account, owed.generation, owed.attempts.into()));
        }
        out.varint(3, self.last_generation);
        out.finish()
    }

    fn decode(bytes: &[u8]) -> Option<Registry> {
        let reader = Reader::new(bytes);
        let entry = |bytes: &[u8]| {
            let (mut account, mut generation, mut number) = (None, None, None);
            for field in reader.nested(bytes).ok()? {
                match field.ok()? {
                    (1, Value::Bytes(value)) => account = Some(std::str::from_utf8(value).ok()?.to_string()),
                    (2, Value::Varint(value)) => generation = Some(value),
                    (3, Value::Varint(value)) => number = Some(value),
                    _ => {}
                }
            }
            Some((account?, generation?, number?))
        };
        let mut registry = Registry::default();
        for field in reader.clone() {
            match field.ok()? {
                (1, Value::Bytes(value)) => {
                    let (account, generation, confirmed) = entry(value)?;
                    registry.slot = Some(Slot { account, generation, confirmed: confirmed != 0 });
                }
                (2, Value::Bytes(value)) if registry.owed.len() < MAX_OWED => {
                    let (account, generation, attempts) = entry(value)?;
                    registry.owed.push(Owed { account, generation, attempts: u32::try_from(attempts).ok()? });
                }
                (3, Value::Varint(value)) => registry.last_generation = value,
                _ => {}
            }
        }
        Some(registry)
    }

    pub fn is_current(&self, account: &str, generation: u64) -> bool {
        self.slot.as_ref().is_some_and(|slot| slot.account == account && slot.generation == generation)
    }

    /// Step 7: the new device goes onto the owed list under the next generation, then its blob
    /// and its secret are written. Only after that may `pair-device-sign` leave. The slot and the
    /// current device are not touched.
    pub fn stage(&mut self, host: &mut impl Host, account: &str, device: &Device) -> Option<u64> {
        let (key, nonce) = host::random::<32>(host).zip(host::random(host))?;
        let mut next = self.clone();
        next.last_generation = next.last_generation.checked_add(1)?;
        let generation = next.last_generation;
        next.owed.push(Owed { account: account.to_string(), generation, attempts: 0 });
        let pushed_out = (next.owed.len() > MAX_OWED).then(|| next.owed.remove(0));
        if !next.save(host) {
            return None;
        }
        *self = next;
        if let Some(old) = pushed_out {
            delete_device(host, &old.account, old.generation);
            host::log(host, WARN, GIVEN_UP, &[]);
        }
        let blob = seal(&key, nonce, account, generation, device);
        let written = blob.is_some_and(|blob| host.storage_set(&blob_name(generation), &blob))
            && host.secret_set(account, &secret_name(generation), &STANDARD.encode(key));
        if !written {
            self.forget(host, account, generation);
            return None;
        }
        Some(generation)
    }

    /// Step 9, one write: the slot becomes the staged device, which leaves the owed list, and the
    /// slot's previous device joins it.
    pub fn promote(&mut self, host: &mut impl Host, account: &str, generation: u64) -> bool {
        let mut next = self.clone();
        next.owed.retain(|owed| !(owed.account == account && owed.generation == generation));
        if let Some(old) = next.slot.take() {
            next.owed.push(Owed { account: old.account, generation: old.generation, attempts: 0 });
        }
        next.slot = Some(Slot { account: account.to_string(), generation, confirmed: false });
        let saved = next.save(host);
        if saved {
            *self = next;
        }
        saved
    }

    /// `restore` was called for the slot's account.
    pub fn confirm(&mut self, host: &mut impl Host) {
        if let Some(slot) = self.slot.as_mut().filter(|slot| !slot.confirmed) {
            slot.confirmed = true;
            self.save(host);
        }
    }

    /// An owed device is done with: its secret and blob go, then its entry.
    pub fn forget(&mut self, host: &mut impl Host, account: &str, generation: u64) {
        delete_device(host, account, generation);
        self.owed.retain(|owed| !(owed.account == account && owed.generation == generation));
        self.save(host);
    }

    /// An owed entry that names the current device is dropped without any removal: the writes
    /// above never make one, this guards the current device against a bug.
    pub fn drop_entry(&mut self, host: &mut impl Host, account: &str, generation: u64) {
        self.owed.retain(|owed| !(owed.account == account && owed.generation == generation));
        self.save(host);
    }

    /// A removal attempt failed: counted, and after the third the device is given up. Returns
    /// whether the entry is still owed.
    pub fn failed(&mut self, host: &mut impl Host, account: &str, generation: u64) -> bool {
        let Some(owed) = self.owed.iter_mut().find(|owed| owed.account == account && owed.generation == generation) else {
            return false;
        };
        owed.attempts += 1;
        if owed.attempts >= MAX_ATTEMPTS {
            self.give_up(host, account, generation);
            return false;
        }
        self.save(host);
        true
    }

    /// Deletes an owed device that was not removed from the account, with the fixed log line.
    pub fn give_up(&mut self, host: &mut impl Host, account: &str, generation: u64) {
        self.forget(host, account, generation);
        host::log(host, WARN, GIVEN_UP, &[]);
    }

    /// Sign-out: the current device's secret, its blob, then the slot.
    pub fn clear_slot(&mut self, host: &mut impl Host) {
        if let Some(slot) = self.slot.take() {
            delete_device(host, &slot.account, slot.generation);
            self.save(host);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::host::fake::{Event, Fake, Peer};
    use crate::xeddsa::tests::key;

    pub(crate) struct NoPeer;

    impl Peer for NoPeer {
        fn opened(&mut self, _socket: u32) {}
        fn sent(&mut self, _socket: u32, _data: &[u8]) {}
        fn poll(&mut self, _socket: u32, _now: u64, _qr: &[String]) -> Result<Option<Vec<u8>>, ()> {
            Err(())
        }
    }

    pub(crate) fn device(seed: u64) -> Device {
        Device {
            noise: key(seed),
            identity: key(seed + 1),
            registration_id: 4321,
            signed_pre_key: key(seed + 2),
            signed_pre_key_signature: [7; 64],
            adv_identity: vec![1, 2, 3],
            account_key: [9; 32],
            lid: (100_000_000_000_001, 7),
            phone: Some((48_000_000_001, 7)),
            revoked: false,
            login_counter: 3,
        }
    }

    const ACCOUNT: &str = "100000000000001@lid";

    #[test]
    fn a_device_survives_sealing() {
        let mut host = Fake::new(NoPeer);
        let mut registry = Registry::default();
        let generation = registry.stage(&mut host, ACCOUNT, &device(1)).unwrap();
        assert_eq!(generation, 1);
        let loaded = load_device(&mut host, ACCOUNT, 1).unwrap();
        assert_eq!(loaded.encode(), device(1).encode());
        assert_eq!((loaded.noise.public, loaded.lid, loaded.phone), (key(1).public, device(1).lid, device(1).phone));
        // Without a phone number, and changed: sealed again under the same key.
        let changed = Device { phone: None, revoked: true, login_counter: 4, ..device(1) };
        let before = host.storage["device/1"].clone();
        assert!(save_device(&mut host, ACCOUNT, 1, &changed));
        assert_ne!(host.storage["device/1"], before);
        let loaded = load_device(&mut host, ACCOUNT, 1).unwrap();
        assert!(loaded.phone.is_none() && loaded.revoked && loaded.login_counter == 4);
        // The blob is not the plain device, and its layout is the spec's.
        let blob = &host.storage["device/1"];
        assert_eq!((blob[0], blob.len()), (1, 1 + 12 + changed.encode().len() + 16));
        assert!(!blob.windows(32).any(|window| window == key(1).private));
    }

    #[test]
    fn staging_writes_the_registry_then_the_blob_then_the_secret() {
        let mut host = Fake::new(NoPeer);
        let mut registry = Registry::default();
        registry.stage(&mut host, ACCOUNT, &device(1)).unwrap();
        let expected = [Event::StorageSet("registry".into()), Event::StorageSet("device/1".into()), Event::SecretSet(ACCOUNT.into(), "key-1".into())];
        assert_eq!(host.events, expected);
        assert_eq!(Registry::load(&mut host), registry);
        assert_eq!((registry.slot.clone(), registry.owed.len(), registry.last_generation), (None, 1, 1));
        // Promotion is one write; the previous device joins the owed list.
        host.events.clear();
        assert!(registry.promote(&mut host, ACCOUNT, 1));
        assert_eq!(host.events, [Event::StorageSet("registry".into())]);
        assert!(registry.is_current(ACCOUNT, 1) && registry.owed.is_empty());
        registry.stage(&mut host, ACCOUNT, &device(5)).unwrap();
        assert!(registry.promote(&mut host, ACCOUNT, 2));
        assert_eq!(registry.owed, [Owed { account: ACCOUNT.into(), generation: 1, attempts: 0 }]);
        assert_eq!(Registry::load(&mut host), registry);
    }

    #[test]
    fn a_damaged_or_foreign_blob_does_not_open() {
        let mut host = Fake::new(NoPeer);
        let mut registry = Registry::default();
        registry.stage(&mut host, ACCOUNT, &device(1)).unwrap();
        registry.stage(&mut host, "200000000000002@lid", &device(1)).unwrap();
        let good = host.storage["device/1"].clone();
        // A flipped byte, anywhere.
        for at in 0..good.len() {
            let mut blob = good.clone();
            blob[at] ^= 1;
            host.storage.insert("device/1".into(), blob);
            assert!(load_device(&mut host, ACCOUNT, 1).is_none(), "byte {at}");
        }
        // Another generation's blob, and another account's.
        let other = host.storage["device/2"].clone();
        host.storage.insert("device/1".into(), other);
        assert!(load_device(&mut host, ACCOUNT, 1).is_none());
        host.storage.insert("device/1".into(), good.clone());
        host.secrets.insert(("200000000000002@lid".into(), "key-1".into()), host.secrets[&(ACCOUNT.to_string(), "key-1".to_string())].clone());
        assert!(load_device(&mut host, "200000000000002@lid", 1).is_none());
        // A key that does not parse, a missing blob, an unreadable store.
        assert!(load_device(&mut host, ACCOUNT, 1).is_some());
        host.secrets.insert((ACCOUNT.into(), "key-1".into()), "not base64!".into());
        assert!(load_device(&mut host, ACCOUNT, 1).is_none());
        host.secrets.insert((ACCOUNT.into(), "key-1".into()), STANDARD.encode([1; 31]));
        assert!(load_device(&mut host, ACCOUNT, 1).is_none());
        host.storage.remove("device/2");
        assert!(load_device(&mut host, "200000000000002@lid", 2).is_none());
        host.storage_unreadable = true;
        assert_eq!(Registry::load(&mut host), Registry::default());
        // Nothing was deleted by any of it.
        assert!(!host.events.iter().any(|event| matches!(event, Event::StorageDelete(_) | Event::SecretDelete(..))));
    }

    #[test]
    fn a_fifth_owed_device_pushes_out_the_oldest() {
        let mut host = Fake::new(NoPeer);
        let mut registry = Registry::default();
        for seed in 1..=5 {
            registry.stage(&mut host, ACCOUNT, &device(seed)).unwrap();
        }
        assert_eq!(registry.owed.iter().map(|owed| owed.generation).collect::<Vec<_>>(), [2, 3, 4, 5]);
        assert!(!host.storage.contains_key("device/1") && !host.secrets.contains_key(&(ACCOUNT.to_string(), "key-1".to_string())));
        assert_eq!(host.logs, [GIVEN_UP]);
        // Its secret went before its blob.
        let deletes: Vec<_> = host.events.iter().filter(|event| matches!(event, Event::StorageDelete(_) | Event::SecretDelete(..))).collect();
        assert_eq!(deletes, [&Event::SecretDelete(ACCOUNT.into(), "key-1".into()), &Event::StorageDelete("device/1".into())]);
    }

    #[test]
    fn a_staging_that_cannot_be_written_leaves_nothing() {
        for writes in 0..3 {
            let mut host = Fake::new(NoPeer);
            let mut registry = Registry::default();
            host.writes_left = Some(writes);
            assert!(registry.stage(&mut host, ACCOUNT, &device(1)).is_none());
            assert!(host.secrets.is_empty());
        }
    }

    #[test]
    fn damaged_registries_read_as_empty() {
        let mut host = Fake::new(NoPeer);
        let mut registry = Registry::default();
        registry.stage(&mut host, ACCOUNT, &device(1)).unwrap();
        registry.promote(&mut host, ACCOUNT, 1);
        let good = host.storage["registry"].clone();
        for cut in 0..good.len() {
            host.storage.insert("registry".into(), good[..cut].to_vec());
            Registry::load(&mut host);
        }
        host.storage.insert("registry".into(), vec![0xFF; 40]);
        assert_eq!(Registry::load(&mut host), Registry::default());
    }
}
