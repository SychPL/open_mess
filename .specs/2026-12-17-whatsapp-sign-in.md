# WhatsApp module: link a device with a QR code and stay signed in

## Goal and scope

A new platform module, `modules/whatsapp` (package `open-mess-whatsapp`, module name
`whatsapp`), that:

1. links open_mess to a personal WhatsApp account as a linked device, with the QR code the
   phone scans under "Linked devices" (the flow WhatsApp Web uses),
2. logs in again after a daemon restart without a new QR,
3. keeps that session alive and reports its state (`online`, `offline`, `auth-required`),
4. signs out: removes the device from the account and its state from this machine.

Out of scope, each a later spec: reading or sending messages, the Signal layer (sessions,
pre-key upload, decryption), history and app-state sync, groups, media, calls, linking by
phone-number code, the IK resume handshake. Every tool call answers `not-supported`.

The owner decided on 2026-12-17 that the protocol code is written in this repository from
our own analysis of the official client, and that no third-party WhatsApp client library is a
dependency or a source of code. Cryptographic primitives come from established crates
("Dependencies"); only the protocol on top of them is ours.

## Context

- Protocol facts: `docs/protocols/whatsapp.md`, section "Web client linking and login,
  2026-12-17" (branch `docs/whatsapp-map`, merged into this branch). Every fact this spec
  uses is CONFIRMED there from the public signed-out web client, build `2.3000.1059559109`,
  or listed below under "Unconfirmed, measured in the live test". The doc is the reference
  for byte layouts; this spec does not repeat them.
- Host contract: `wit/module.wit` with the binary WebSocket imports of
  `.specs/2026-12-16-binary-websocket.md` (this branch is stacked on `feat/binary-websocket`).
  What matters here:
  - `sign-in()` runs synchronously with a 10 minute budget once a QR is shown
    (`SIGN_IN_BUDGET`); every other call has 30 s (`CALL_TIMEOUT`).
  - A binary socket is polled with `receive-binary` (at most 100 ms a call), never pushed.
    A socket opened during `sign-in()` is discarded when the call returns.
  - After a cancel or an expired code every binary operation of that sign-in answers
    `blocked` or `timeout`, and a success the module still returns is replaced by an error.
  - `storage`: 16 MiB per module, SQLite. `secrets`: at most 64 per module, values are
    text, and Windows Credential Manager refuses a value over 2560 bytes of UTF-16 (1280
    characters) (`windows-native-keyring-store`, `CRED_MAX_CREDENTIAL_BLOB_SIZE`).
  - At most 4 sockets and 32 timers per module instance, timer delay at least 100 ms.
- The protocol fits the discard rule: the official client also drops the pairing connection
  and logs in on a new one (doc, "After pair-success").
- `modules/teams` is the pattern for the crate layout (`cdylib` + `rlib`, `component.rs`
  with the `wit-bindgen` glue, native tests against the `rlib`), and `xtask` builds every
  `modules/<dir>` as `open-mess-<dir>` without a list to update.

## Design

### 1. Crate layout

`modules/whatsapp/src/`:

| File | Content |
| --- | --- |
| `lib.rs`, `component.rs`, `manifest.rs` | exports, `wit-bindgen` glue, manifest |
| `host.rs` | trait `Host`: sockets, storage, secrets, QR prompt, timers, clock, random, log, session state. One implementation over the WIT imports (`component.rs`), one fake in tests |
| `frame.rs` | connection header, 3-byte length frames, reassembly buffer |
| `node.rs`, `tokens.rs` | the binary node codec and its token tables |
| `proto.rs` | a minimal protobuf reader and writer, and the few messages used |
| `noise.rs` | Noise XX handshake and the transport cipher |
| `xeddsa.rs`, `cert.rs` | the signature scheme and the server certificate chain check |
| `identity.rs` | what the device says about itself: version, user agent, device properties |
| `pair.rs` | pairing: QR text, `pair-device`, `pair-success`, the device signature |
| `session.rs` | login, keepalive, inbound dispatch, the outbound allow-list, sign-out |
| `state.rs` | the account's persisted state and its sealing |

Manifest: name `whatsapp`, platform `whatsapp`, `hosts = ["web.whatsapp.com"]`, no
`sign-in-hosts`, no `wam`, no `media`, no extra tools.

### 2. Transport and framing (`frame.rs`)

- One URL: `wss://web.whatsapp.com/ws/chat` with header `Origin: https://web.whatsapp.com`.
  The official client also races port 5222; we do not.
- The first WebSocket message carries the 4 header bytes and the first frame. Each send is
  one frame in one WebSocket message.
- Receive: every WebSocket message is appended to one buffer per connection, and complete
  frames are taken from its front. Caps: a frame over 1 MiB, or more than 2 MiB buffered,
  ends the connection (login traffic is a few KB; the caps are far under the host's 4 MiB).
- After the handshake each frame is AES-256-GCM with the per-direction counter. A counter
  never wraps: at 2^32 - 1 the connection ends.
- Decrypted frame: flag byte, then a node. Flag bit 2 means compressed: inflate with zlib
  or gzip detection, output capped at 1 MiB. We never compress outbound.

### 3. Node codec (`node.rs`, `tokens.rs`)

- Decoder and encoder for the format in the doc. `tokens.rs` holds the 235 single-byte
  tokens and the four 256-entry dictionaries as constant tables, with the client build and
  dictionary version they were read from in the file header. The connection header's 4th
  byte comes from the same constant.
- The decoder treats input as hostile: depth at most 32, at most 2048 children per node and
  16384 nodes per frame, every length checked against the remaining input, unknown tags are
  an error, no recursion deeper than the depth cap, no panics, no indexing.
- JIDs decode into `{user, device, server/domain type}`; the module only needs the plain
  pair form and the AD (device) form, the others decode to an opaque value that is never
  used as an address.
- The encoder packs short strings the way the client does (nibble and hex forms) so that
  our output is byte-identical to the official client's for the stanzas we send.

### 4. Protobuf (`proto.rs`)

Hand-written reader and writer for varint and length-delimited fields: about a dozen
messages with a handful of fields each do not justify a code generator and its build
dependency. Unknown fields are skipped, a field over 64 KiB or nesting deeper than 8 is an
error. Messages: `HandshakeMessage` (`ClientHello`, `ServerHello`, `ClientFinish`),
`CertChain` and its parts, `ClientPayload` with `UserAgent`, `WebInfo`, `DevicePairingData`,
`DeviceProps` with `HistorySyncConfig`, `ADVSignedDeviceIdentityHMAC`,
`ADVSignedDeviceIdentity`, `ADVDeviceIdentity`, `ClientPairingProps`.

### 5. Handshake (`noise.rs`, `cert.rs`, `xeddsa.rs`)

- Only `Noise_XX_25519_AESGCM_SHA256` is implemented, for pairing and for login. The four
  NUL bytes the client appends to the name are the Noise rule for names under 32 bytes, so
  the construction is standard Noise and is tested with public Noise test vectors.
- `noise.rs` is a small symmetric state (`h`, `ck`, key, counter) over `sha2`, `hkdf` and
  `aes-gcm`, plus the three XX messages wrapped in `HandshakeMessage`. The handshake has its
  own 30 s limit; any failure ends the connection.
- Certificate chain check exactly as the doc lists it (six checks), with the root key as a
  constant read from the same client build. A failed check ends the connection with
  `incompatible`; nothing is sent after it. Validity dates are not compared with the clock
  (the official client does not either, and the module has no trusted time).
- `xeddsa.rs`: verification converts the Montgomery public key to Edwards form, restores
  the sign bit from the signature and runs `ed25519-dalek`'s strict verification. Signing
  follows the scheme in the doc with 64 fresh random bytes per signature, over
  `curve25519-dalek` scalars and points. This is the only cryptographic construction
  assembled in this module, so it carries the strictest tests ("Tests", T5).
- Private keys are generated with `getrandom` (`wasi:random`). A random source that fails
  ends the sign-in; there is no fallback.

### 6. What the device says about itself (`identity.rs`)

One file holds every value the server and the phone see, so a change is one reviewed edit:

- version `2.3000.<client revision>` and its MD5 `buildHash`, the revision being the build
  the token tables came from,
- `UserAgent`: the web client's constants (platform `WEB`, release channel `RELEASE`,
  device `Desktop`, OS version `0.1`, `mcc` and `mnc` `000`), locale `en`, no country,
- `WebInfo`: `WEB_BROWSER`,
- `DeviceProps`: `os = "open_mess"`, so the phone lists the device under its own name,
  `platformType = DESKTOP`, `requireFullSync = false`, and a `historySyncConfig` that asks
  for the least the fields can express: `fullSyncDaysLimit`, `fullSyncSizeMbLimit`,
  `recentSyncDaysLimit` and `storageQuotaMb` all 0, `inlineInitialPayloadInE2EeMsg = false`,
  no `support*` flag set. No field declines history outright, and whatever the phone
  pushes arrives as encrypted messages this module never opens (M7),
- the QR platform digit `9` (`OTHER_WEB_CLIENT`).

open_mess presents itself as its own device, never as a named browser. Whether the server
accepts these values is unconfirmed (M3); the fallback, if the live test shows a refusal,
is the web client's own values, changed by a spec amendment and not silently.

### 7. Pairing (`pair.rs`, inside `sign-in()`)

1. Refuse when three accounts already exist (each holds a socket, the fourth socket is for
   the sign-in). Clean up a pairing left behind by a crash ("State", pending record).
2. Generate the Noise static key pair, the identity key pair, the registration id and one
   signed pre-key with its signature. They live in memory only until step 7.
3. Open the socket, do the XX handshake with the registration payload.
4. Wait for `pair-device` with exactly six refs; answer it with the `iq` result. Generate
   the ADV secret (32 random bytes).
5. Show the QR for the current ref with `show-qr`: `ref,b64(noise pub),b64(identity
   pub),b64(ADV secret),9`. Rotate as the client does: the first ref for 60 s, the others
   20 s each. When the six are used up, close the socket and go back to step 3 with the
   same keys (a new connection brings new refs and a new ADV secret). The sign-in ends
   with `platform("the QR code expired")` when the host's budget does, which the binary
   operations report.
6. While waiting, poll `receive-binary` with 100 ms waits, answer server pings, send the
   client ping on the keepalive schedule. Any `blocked` or `timeout` from a binary
   operation ends the sign-in at once with the matching fixed error and no further I/O.
7. On `pair-success`:
   - parse it with the caps of the client's parser (`device-identity` 1..500 bytes),
   - check the HMAC with the ADV secret, in constant time,
   - verify the account signature,
   - require the account's LID, and `isChatDbLidMigrated` as the client does,
   - on any failure answer the `iq` error `not-authorized` (the client's own answer), end
     the connection and fail the sign-in with `platform`; nothing was stored,
   - compute the device signature and the answer stanza,
   - **persist the state** ("State"), and only when that succeeded
   - poll once more with a zero wait; a `blocked` or `timeout` there means the user
     cancelled, so the state is deleted again and the sign-in fails without the answer
     being sent,
   - send `pair-device-sign`. **This send is the point of no return**: from here the phone
     may list the device.
8. Wait up to 10 s for `stream:error code=515` or the connection's end. Both count as
   success (M2 measures which one happens and when). A `blocked` or `timeout` in this wait
   means the sign-in was cancelled after the phone accepted it: delete the state and fail
   with `platform("sign-in was interrupted after the phone accepted it; remove the
   open_mess device under Linked devices on the phone")`. ponytail: no remote unlink here,
   because a cancelled sign-in can do no more network I/O; the keys are destroyed, so the
   leftover entry on the phone is inert. Upgrade path: an owed-unlink record, if the live
   test shows this happens in practice.
9. Set the session timer, and return `account-info { id, display-name }`: `id` is the user
   part of the account's LID followed by `@lid` (always present, stable across re-linking,
   not a phone number), `display-name` is `+<phone number>` when `pair-success` carries the
   phone-number JID and `WhatsApp` otherwise. The first login happens on the timer, on a
   new socket.

A sign-in for an account that already exists replaces its state (new keys, new device) and
drops its old session, after the new state is persisted.

### 8. Host change: a discarded success is signed out

`.specs/2026-12-16-binary-websocket.md` (points 6 to 8) replaces a guest success with an
error when the attempt was cancelled or expired at the final check. The host then knows the
account id the guest returned but tells nobody, so `accounts.rs` cannot run its usual
clean-up (`sign_out` and `delete_account_secrets` for an account that was not added), and
the module is left holding a linked device open_mess has no account for.

Change, in `crates/open-mess-host` where that replacement happens: before answering the
replaced result, call the guest's `sign-out(id)` with the ordinary call limit and delete
the secrets recorded for that id, exactly what `accounts.rs` does for a refused account.
A trap or timeout in that `sign-out` is handled like any other. The error returned to the
caller is unchanged. Test with `test-echo`: a guest that returns success after a cancel
gets `sign-out` with its id, and its secret is gone.

### 9. State (`state.rs`)

Per account, all of it secret or identifying:

- Noise static key pair, identity key pair, registration id, signed pre-key (id, pair,
  signature),
- the signed device identity (ADV) and the primary's account key,
- own device JID in LID form and, when known, in phone-number form,
- flags: `revoked` (the server removed the device), and the login counter.

About 1 KB, written at pairing and on rare changes (revoked, counter). It does not fit one
Windows credential as base64, and the messaging spec will add far larger state, so:

- secret `key` of the account: 32 random bytes, base64 (44 characters),
- storage `state/<account>`: `01 || nonce (12 random bytes) || AES-256-GCM(key, state,
  AAD = "open_mess/whatsapp/state/1" || account)`,
- storage `accounts`: the list of account ids, at most 3,
- storage `pending`: the account id of a pairing between "persist" and its return.

Write order at pairing: `pending`, then the blob, then the secret, then `accounts`; then
`pending` is deleted once `sign-in()` is about to return success. Rules:

- A blob without its key, a key without a blob, or a blob that fails authentication is
  never read as "no account": `restore` answers `auth-required`, the session state becomes
  `auth-required`, and nothing is deleted.
- At the start of every `sign-in()` and `restore`, a `pending` id that is not in `accounts`
  has its blob and secret deleted (a crash mid-pairing; the phone may list an inert device,
  the same case as step 8).
- `sign-out` and a replaced pairing delete blob, secret and the `accounts` entry; a failed
  delete is logged by kind and retried at the next `sign-in()` or `restore`.
- No message text, QR text or ADV secret is ever stored. The ADV secret lives in memory for
  one connection.
- ponytail: one blob rewritten in place, relying on SQLite's atomic write. The messaging
  spec needs rotation and measured write rates; this one writes a blob a handful of times.

### 10. Session (`session.rs`, on timers)

`restore(account)` loads the state (`auth-required` when it is missing, unreadable or
`revoked`) and sets the session timer; it does no network I/O itself. One timer drives all
accounts, every second while any session exists:

- **Connect** when there is no socket and the backoff allows: XX handshake with the login
  payload (`username`, `device`, login counter, `passive = true`, `pull = true`, and
  `product = WHATSAPP_LID` semantics exactly as the doc gives them for the identity we
  hold). At most one connect per timer call, so a tick stays far under the call limit.
- **Receive**: drain up to 32 WebSocket messages or 200 ms a tick.
- `<success>`: `host.session(account, online)`, backoff reset, login counter stored. No
  reply is sent (the client sends none).
- **Removed** - `<failure>` 401, 403 or 406, `stream:error` with a `conflict` other than
  `replaced`, or code 516: set `revoked`, close, `host.session(account, auth-required)`, no
  reconnect, also after a restart. Before that, a failure 400, 401 or 403 on a LID login is
  retried once with the phone-number identity when the state holds one, as the client does.
- **Stopped** - `<failure>` 402 (temporary ban), 405 or 409 (client update required), and
  `conflict type="replaced"`: `offline`, no reconnect until the daemon restarts, one fixed
  log line naming the case. A new QR would not help, so this is not `auth-required`. For
  405 and 409 the fix is a module release with a newer build (M5 measures how often).
- **Temporary** - any other failure or stream error, and any connection loss: `offline`,
  then reconnect with the client's backoff (Fibonacci from 1 s to 900 s, 10% jitter).
- **Keepalive**: the client ping after `15 s * (1 + random[0,1))` of silence; a socket
  with a request outstanding and nothing received for 20 s is closed as dead.
- **Server ping**: answered with the `iq` result.
- **Everything else inbound** is counted by tag and dropped: `message`, `receipt`,
  `notification`, `call`, `presence`, `chatstate`, `ib`, unknown `iq`s. No ack is sent for
  any of them in this milestone. What that makes the server do is M4.

The session never sends `<active/>`, never pulls the offline backlog (`offline_batch`),
uploads no pre-keys, requests no sync, and publishes no presence. A linked device that only logs in and pings is the smallest footprint the
protocol allows; whether the server tolerates it for long is M4.

### 11. The outbound allow-list

Every stanza leaves through one function in `session.rs` that checks it against this list
and refuses anything else with an internal error (which closes the connection):

| Stanza | When |
| --- | --- |
| `iq type="result"` with no child | answer to `pair-device` and to a server ping |
| `iq type="result"` with `pair-device-sign` | answer to `pair-success` |
| `iq type="error"` with `error code="401"` | answer to a `pair-success` that fails a check |
| `iq type="get" xmlns="w:p"` | the client ping |
| `iq type="set" xmlns="md"` with `remove-companion-device` | sign-out |

Nothing with the tags `receipt`, `presence`, `chatstate`, `message`, `ack` or `call` can be
built at all: the module has no constructor for them. This is the module-side form of the
"never disturb the official clients" rule; the host cannot enforce it, it does not read a
module's traffic.

### 12. Sign-out

`sign-out(account)`: if the session is online, or a login within 10 s succeeds, send
`remove-companion-device` with the device's own JID (LID form) and `reason="user_initiated"`,
and wait up to 3 s for its answer, as the client does. Then, whatever happened: close the socket, delete the state, forget the
account. When the remote removal did not happen, log one fixed line; the WIT call has no
result to carry it, so the README section for WhatsApp says to check "Linked devices" on
the phone after removing the account while offline. `end-sessions(account)` does nothing:
this module shows other people nothing.

### 13. Tools

`call`, `get-attachment` and `describe-target` answer `not-supported("WhatsApp messages
are not supported yet")` for every tool, whatever the agent permissions are.

## Unconfirmed, measured in the live test

Static analysis of the client cannot show what the server does. Each item has the default
the offline implementation uses and is measured, with the owner present, in the acceptance
below. Results (codes, counts, timings; never ids or content) go into the doc before any
change that depends on them.

| | Question | Default until measured |
| --- | --- | --- |
| M1 | Does the upgrade need `Origin` or a browser `User-Agent`? | `Origin` only |
| M2 | Does `stream:error 515` always follow `pair-device-sign`, and when? | either 515 or a close within 10 s is success |
| M3 | Are our `UserAgent`, `DeviceProps` and QR platform digit accepted, and how does the phone list the device? | values of "What the device says about itself" |
| M4 | What does the server do with a device that stays passive, uploads no pre-keys and acks nothing, over 30 minutes and over a reconnect? | such a session |
| M5 | Is an older client revision refused, and with which failure? | one build constant |
| M6 | Which compressed format do inbound frames use? | zlib and gzip accepted |
| M7 | Does the phone show anything unusual (sync progress, warnings) for this device? | none expected |

A result that needs different behaviour (for example acks, or `<active/>`) is a spec
amendment with its own review round, not a quiet code change.

## Threat model

- **Trusted:** the user at the configuration window and at their phone, the core, the
  host imports.
- **Untrusted:** everything the server sends, at every layer (WebSocket messages, frames,
  compressed data, nodes, protobuf, certificates, `pair-success`). A compromised or
  impersonating server must not be able to crash the module, make it allocate without
  bound, make it accept an account whose signatures do not verify, or make it send a
  stanza outside the allow-list. TLS is the host's; the Noise certificate chain is ours and
  is checked before the client payload is sent, so identity keys go only to a server that
  holds a key signed by the pinned root.
- **The QR** carries public keys and the ADV secret. Whoever scans it with a phone links
  that phone's account to this open_mess. It is shown only through `show-qr`, never logged
  or stored; the HMAC over the phone's answer binds the pairing to the code that was shown.
- **Secrets at rest:** the wrapping key is in Windows Credential Manager, the sealed state
  in the module's storage. Someone with the user's Windows session can read both; that is
  the existing trust boundary of open_mess (design spec 8.4). The sealing keeps the state
  out of plain SQLite and binds a blob to its account.
- **Logs:** fixed texts, states, stanza tags from the token tables, error codes, counts.
  Never a JID, a ref, a key, a QR text, an attribute value from the server or a parser
  error that quotes input.
- **Other modules and accounts:** a failure of this module stays in it (host rule). Inside
  the module, state is keyed by account and sealed with the account id as associated data,
  so one account's blob does not open as another's.
- **The user's account:** this is an unofficial client of a service whose terms do not
  provide for one. The owner accepted that risk for his own account on 2026-12-17. The
  design keeps the footprint small and never impersonates a named official client.
- **Hardening depth:** input caps and no-panic decoding everywhere; signature and HMAC
  checks constant-time through the crates; no defence against a local attacker with the
  user's session, and none against traffic analysis.

## Dependencies

All in `modules/whatsapp` only, exact versions and licences recorded in the pull request
when they are added (`cargo info`), each pure Rust and building for `wasm32-wasip2`:

| Crate | Use |
| --- | --- |
| `sha2`, `hmac`, `hkdf` | Noise hash and key derivation, ADV HMAC, XEdDSA (already in the lock file) |
| `aes-gcm` | Noise cipher, state sealing |
| `x25519-dalek` | key agreement |
| `curve25519-dalek`, `ed25519-dalek` | XEdDSA signing and verification |
| `md-5` | the `buildHash` of the version string (not a security use) |
| `flate2` | inflating compressed frames (already used by `modules/teams`) |
| `getrandom` | keys and nonces (already used by `modules/teams`) |
| `base64` | QR fields, the wrapping key |
| `wit-bindgen` | component glue, wasm32 only, as in `modules/teams` |

Not used: any WhatsApp client crate, `prost` (section 4), `snow` (the handshake is about a
hundred lines over the primitives, and a generic Noise crate would hide exactly the bytes
this spec must control).

## Steps

Each step is one commit with its tests, `cargo xtask ci` green, reviewed.

1. Docs: the linking and login section of `docs/protocols/whatsapp.md` (on
   `docs/whatsapp-map`), merged into this branch.
2. Host: the discarded success is signed out (section 8).
3. Crate skeleton: manifest, `Host` trait and fake, `not-supported` tools; the component
   builds for `wasm32-wasip2` and loads in the host's module tests. `AGENTS.md` lists the
   new `wit-bindgen` glue under the unsafe exceptions.
4. `frame.rs`, `proto.rs`, `node.rs`, `tokens.rs`.
5. `noise.rs`, `xeddsa.rs`, `cert.rs`.
6. `state.rs`.
7. `pair.rs` and `sign-in()`.
8. `session.rs`: login, keepalive, dispatch, allow-list, `restore`, `sign-out`.
9. README: the WhatsApp section (what works, the risk, removing the device).
10. Live acceptance with the owner, then the measurements into the doc.

## Touched files

- new: `modules/whatsapp/**`, `.specs/2026-12-17-whatsapp-sign-in.md`
- `crates/open-mess-host/src/{actor,sign_in,runtime}.rs` and its tests,
  `modules/test-echo/src/lib.rs` (section 8)
- `docs/protocols/whatsapp.md`, `AGENTS.md` (unsafe list), `README.md`, `Cargo.lock`

## Tests

All offline. The fake `Host` records every outbound WebSocket message, every storage and
secret write in order, every prompt and every log line. A test-only server side (Noise
responder, node encoder, a primary-device key set) lives under `modules/whatsapp/tests/`.

- **T1 framing:** frames split across and merged within WebSocket messages, byte by byte;
  the caps; a counter at its limit.
- **T2 nodes:** round trips for every value form; hand-assembled byte vectors for each tag;
  the encoder's packing; hostile input (truncated at every byte, depth, counts, lengths
  past the end, unknown tags) returns an error, never panics. A deterministic pseudo-random
  mutation loop over valid stanzas runs in CI.
- **T3 protobuf:** known encodings, unknown fields skipped, caps.
- **T4 Noise:** a published `Noise_XX_25519_AESGCM_SHA256` test vector (source cited in the
  test) through the symmetric state; a full handshake against the test responder; a tampered
  message at each position fails.
- **T5 XEdDSA:** a known-answer verification vector from a public independent
  implementation (source cited); sign-then-verify over random keys and messages; signatures
  with the forbidden bits, a flipped bit, the wrong key, and a non-canonical point are
  refused. `cert.rs`: a valid test chain, and each of the six checks failing on its own.
- **T6 state:** seal and open; a flipped byte, another account's blob, a missing key and a
  missing blob all give `auth-required` and delete nothing; the pending clean-up after a
  simulated crash at each write.
- **T7 pairing:** the QR text for known keys; six refs rotated on the client's schedule and
  a second connection after them, with the same keys and a new ADV secret; a wrong HMAC and
  a wrong account signature answer `not-authorized` and store nothing; the state is fully
  written before `pair-device-sign` leaves (order of the recorded writes); cancel before the
  scan, between persist and send (nothing sent, state gone), and after the send (state
  gone, the fixed error); 515 and a plain close both succeed; the budget's end; a fourth
  account is refused; pairing an existing account again replaces its state.
- **T8 session:** the login payload's fields; `<success>` gives `online`; each terminal
  failure gives `auth-required`, sets `revoked` and stops reconnecting, also after a
  restart; a refused version stops reconnecting without `auth-required`; backoff times;
  the ping schedule and the dead-socket rule; a server ping is answered.
- **T9 allow-list:** the fake server sends one stanza of every inbound kind, including
  `message`, `receipt`, `presence`, `chatstate`, `call` and `notification`, during pairing,
  after login, across a reconnect and around sign-out. Every recorded outbound stanza is
  decoded and must match the table of section 11; the test fails on any other tag.
- **T10 sign-out:** online (the stanza, then state gone), offline (state gone, the fixed
  log line), and two accounts where the other one is untouched.
- **T11 host:** section 8, with `test-echo`.
- **T12 integration:** the built component loads in the host; its tools answer
  `not-supported` over MCP and the CLI alike; Teams tools and aggregation are unchanged
  with the module loaded; a trap injected into the WhatsApp module leaves Teams running.
- **T13 logs:** after T7 to T10 no recorded log line contains a JID, a ref, a key, the QR
  text or any attribute value the fake server sent.

## Acceptance

Offline: `cargo xtask ci` green with T1 to T13; the earlier Teams component still loads.

Live, with the owner present and only after the offline part is merged into this branch:

1. The owner scans the QR in the configuration window with his phone. Recorded: M1, M2, M3.
2. The account shows `online`; after 30 minutes it still does, or the recorded reason says
   why not (M4, M6, M7). Reading the phone before and after: no chat changed its unread
   state, and no contact saw the user come online because of open_mess.
3. The daemon restarts and the account comes back `online` without a QR.
4. Closing the configuration window while a QR is shown ends the sign-in, on a real
   desktop (the native close was only tested with mocks so far).
5. Removing the account in open_mess removes the device from "Linked devices".
6. The device is linked once more and removed on the phone instead: the account goes to
   `auth-required` and stays there after a restart.

Only states, codes, counts and timings are written down.

## Rebuttal register

No rejected findings.

## Round changelog

R1: initial design.
