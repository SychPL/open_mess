# WhatsApp module: link a device with a QR code and stay signed in

## Goal and scope

A new platform module, `modules/whatsapp` (package `open-mess-whatsapp`, module name
`whatsapp`), that:

1. links open_mess to one personal WhatsApp account as a linked device, with the QR code the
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
- Decrypted frame: flag byte, then a node. Flag bit 2 means compressed: inflate as the
  client's decompressor does, which takes zlib, gzip and raw deflate (zlib and gzip by
  their headers, anything else as raw deflate), output capped at 1 MiB. We never compress outbound.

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

- Only `Noise_XX_25519_AESGCM_SHA256` is implemented, for pairing and for login. The doc
  is binding for the bytes: the initial `h` is the 28-byte name followed by four NUL bytes,
  not a hash of the name. That is also what the Noise specification prescribes
  (`InitializeSymmetric`: a name of at most `HASHLEN` bytes is padded with zero bytes, a
  longer one is hashed), so public Noise test vectors apply; T4 pins the initial `h`
  itself, so the vectors are not the only witness.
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
- the QR platform digit `9` (`OTHER_WEB_CLIENT`),
- the login payload of every login (the proving login, the session, an owed removal):
  `passive = true` and `pull = true`, the values of the client's own first login, the
  login counter from the device state starting at 0, and the connect attempt count. The
  module then never sends `<active/>` and never pulls, so it stays passive (M4).

open_mess presents itself as its own device, never as a named browser. Whether the server
accepts these values is unconfirmed (M3); the fallback, if the live test shows a refusal,
is the web client's own values, changed by a spec amendment and not silently.

### 7. Pairing (`pair.rs`, inside `sign-in()`)

This milestone connects **one WhatsApp account** per open_mess. It keeps every rule about
sockets, state and timers simple, and the first live test is one account anyway; more
accounts are a later spec.

While `sign-in()` runs the host serves nothing else of this module: no timer tick fires,
and a socket opened before the sign-in cannot be read, written or closed
(`.specs/2026-12-16-binary-websocket.md`, point 5). So a sign-in does no work for the
existing session or for owed removals, and uses only sockets it opens itself.

Before the first QR a sign-in has the ordinary 30 s call limit, and what is left of it when
the first QR appears is frozen and becomes the budget of every later binary operation of
that sign-in (`sign_in.rs`, `binary_io`: the paused call clock stands still). A later socket
open needs the host's full 10 s. So steps 1 to 4 may take 18 s at most by the module's own
clock, counted from the start of the call and including the first open: that leaves 12 s,
more than an open's 10 s plus the host's margin. A sign-in that has no `pair-device` by
then ends with `platform("WhatsApp did not answer in time; try again")`. Steps 1 to 4 do
no other network I/O.

1. Read the registry ("State"). No network.
2. Generate the Noise static key pair, the identity key pair, the registration id and one
   signed pre-key with its signature. They live in memory only until step 7.
3. Open the socket, do the XX handshake with the registration payload.
4. Wait for `pair-device` with exactly six refs; answer it with the `iq` result. Generate
   the ADV secret (32 random bytes).
5. Show the QR for the current ref with `show-qr`: `ref,b64(noise pub),b64(identity
   pub),b64(ADV secret),9`. Rotate as the client does: the first ref for 60 s, the others
   20 s each. When the six are used up, close the socket and go back to step 3 with the
   same keys (a new connection brings new refs and a new ADV secret). The sign-in ends when
   the host's budget does, which the binary operations report.
6. While waiting, poll `receive-binary` with 100 ms waits, answer server pings, send the
   client ping on the keepalive schedule. Any `blocked` or `timeout` from a binary
   operation ends the sign-in at once with no further I/O (the host puts its own fixed
   error in place of whatever the module returns then). A connection that ends before
   `pair-success` for any other reason (a network error, a close, a `stream:error`) is
   replaced like used-up refs: back to step 3 with the same keys, three attempts, 1 s, 2 s
   and 5 s apart. An attempt, here and after used-up refs, has 15 s by the module's clock
   from just before its open to its `pair-device`, and fails when that runs out, whatever
   the connection did meanwhile. The module cannot take a QR off the screen, so until a
   new connection shows the next one the old QR stays visible and cannot be scanned
   successfully: under a minute at worst (8 s of pauses and three attempts of 15 s). When the third attempt fails the sign-in ends with `platform("the
   connection to WhatsApp was lost; try again")`, which removes the prompt.
7. On `pair-success`:
   - parse it with the caps of the client's parser (`device-identity` 1..500 bytes),
   - check the HMAC with the ADV secret, in constant time,
   - verify the account signature,
   - require the account's LID, and `isChatDbLidMigrated` as the client does,
   - the one-account rule: when the slot holds a different account, this is a failed check
     with the text `only one WhatsApp account can be connected for now; remove the current
     one first`. The slot's account gives way only when the core evidently does not have
     it: it was never confirmed ("State"), or the core has not restored it in this
     instance's life and its device's secret is gone (the core removed the account while
     the module was off). Its device then goes onto the owed list at promotion. An account
     this instance restored or signed in never gives way, whatever a secret read says,
   - on any failed check answer the `iq` error `not-authorized` (the client's own answer),
     end the connection and fail the sign-in with `platform`; nothing was stored,
   - compute the device signature and the answer stanza,
   - **stage the new device** ("State"); the slot and the current device are not touched,
   - poll once more with a zero wait; a `blocked` or `timeout` there means the user
     cancelled before anything was sent, so the staged device is deleted and the sign-in
     fails without the answer leaving,
   - send `pair-device-sign`. **This send is the point of no return**: from here the phone
     may list the new device, and the owed list says so.
8. Wait up to 10 s for `stream:error code=515` or the connection's end (M2 measures which
   and when). Neither proves the server registered the device, so the sign-in then **proves
   it by logging in**: a new socket, the handshake with the login payload of the new keys,
   and a wait for the answer, 20 s at most.
   - `<success>`: the device exists. Go on.
   - a failure of the Removed class ("Session"): the server does not know the device.
     Before that verdict a 400, 401 or 403 is retried once with the phone-number identity
     when `pair-success` gave one, as in a session, but here always: the retry is a second
     login with 20 s of its own, which the sign-in's budget covers, and its answer is read
     by these same three rules. Only then delete the staged device and fail with `platform("the phone did not finish linking;
     try again")`.
   - anything else - no answer, a lost connection, a `blocked` or `timeout` (the sign-in
     was cancelled or ran out after the phone accepted it): unknown. Fail the sign-in and
     leave the staged device on the owed list; the session timer removes it from the
     account if it exists.
9. Promote the staged device ("State"). **Promotion is where the sign-in completes**: a
   cancel that the host notices after it cannot undo it, and is handled by section 8. A device the slot held before goes onto the owed
   list, so the timer removes it from the account: the phone would otherwise list two
   open_mess devices. Its socket, which this call cannot touch, is closed by the first
   timer tick.
10. Set the session timer (on every way out of `sign-in()` when a session or an owed
    removal exists), and return `account-info { id, display-name }`: `id` is the user part
    of the account's LID followed by `@lid` (always present, stable across re-linking, not
    a phone number), `display-name` is `+<phone number>` when `pair-success` carries the
    phone-number JID and `WhatsApp` otherwise. The socket of step 8 is discarded with the
    call; the session connects on the timer.

Signing a connected account in again therefore leaves it unserved for as long as the QR is
on screen (up to 10 minutes): its connection will usually drop and the timer reconnects it
afterwards, with the old device if the sign-in was abandoned before its promotion and with
the new one after it. Calls to the module wait as well, as they do during any module's sign-in.

### 8. Host change: a discarded success reaches the account clean-up

`.specs/2026-12-16-binary-websocket.md` (points 6 to 8) replaces a guest success with an
error when the attempt was cancelled or expired at the final check
(`crates/open-mess-host/src/sign_in.rs`). The account the guest returned is dropped there,
so `Accounts::sign_in_attempt` cannot run the clean-up it already has for a sign-in that
ends without an account (`accounts.rs`, the branch after `refusal`): the module keeps a
session and secrets for an account open_mess may not have.

Change: the replaced result carries the account the guest returned (a new field on the
host's sign-in error for this case, not shown to the user), and `sign_in_attempt` runs that
same existing branch for it before returning the unchanged error text:

- an account open_mess has (signed in again) keeps its row and is marked signed in again
  with `renew`, which the existing branch does only for its "another account" case, so this
  case is added to it; the module's new session is its session, nothing is signed out,
- an account open_mess does not have gets `sign_out` and `delete_account_secrets`.

For the first case the user must not be told the account was left as it was: the error
text gets the addition the branch already uses for its "another account" case, `(signed in
account <id> again)`.

The decision stays in the daemon, which knows the accounts table; the host only stops
hiding the id. A guest error that is replaced carries no account, and nothing changes for
it. Tests with `test-echo`, through `Accounts`: success after a cancel for a new account
(the module gets `sign-out`, its secret is gone, no account added) and for an existing one
(no `sign-out`, the row stays).

### 9. State (`state.rs`)

A **device** is what one pairing produced, all of it secret or identifying:

- Noise static key pair, identity key pair, registration id, signed pre-key (id, pair,
  signature),
- the signed device identity (ADV) and the primary's account key,
- own device JID in LID form and, when known, in phone-number form,
- the `revoked` flag (the server removed the device), and the login counter.

About 1 KB, written at pairing and on rare changes. It does not fit one Windows credential
as base64, and the messaging spec will add far larger state, so a secret holds a key and
the storage holds a sealed blob. Devices are numbered by a generation that counts up.

- secret `key-<generation>` of the account: base64 of 32 random bytes.
- storage `device/<generation>`: `01 || nonce (12 random bytes) || AES-256-GCM(key,
  device, AAD = "open_mess/whatsapp/device/1" || account || generation)`. A change (the
  login counter, `revoked`) seals it again under the same key with a fresh nonce.
- storage `registry`, **one value**: the slot (the connected account, its current device's
  generation, and whether the core has confirmed the account), the owed list (at most 4
  entries of account, generation and attempts: devices the phone may list that are not the
  current one), and the last generation given out. **Writing it is the commit point.**

Everything decided below is decided from that one value, read once: it cannot happen that
the owed list is seen without the slot, so a failed read never makes a committed device
look abandoned. A secret that cannot be read (the host reports that like a missing one)
only ever means "this device cannot be used now". The slot's account is **confirmed** once
the core has called `restore` for it (written to the registry at the start of that call),
or, in memory, once a sign-in for it returned success in this instance.

**Staging**, step 7: write the registry with the next generation and the new device on the
owed list, write the device's blob, write its secret. Only then may `pair-device-sign`
leave.

**Promotion**, step 9, one registry write (the commit): the slot becomes the new device,
the new device leaves the owed list, and the slot's previous device, if any, joins it.

**The owed list** is worked on the session timer only, one entry at a time, never during
`sign-in()`:

- an entry equal to the slot's current device is dropped without any removal (the writes
  above never produce one; the check guards the current device against a bug),
- any other entry is an **owed removal**: log in with that device's keys, send
  `remove-companion-device`, wait up to 3 s for the answer, and on an `iq result` delete the
  entry, its blob and its secret. An `iq error`, or no answer in the 3 s, is a failed
  attempt. A login the server refuses as Removed means there is nothing to remove.
  A secret or blob that cannot be read is a failed attempt like any other, because the
  host reports a read error and a missing value alike. After three failed attempts (1
  minute apart) the entry, its blob and its secret are deleted anyway and one fixed line
  is logged. A login answered with `<failure>` 402 (a temporary ban) is not one of the
  three: the device can still be removed when the ban ends, so the next attempt is 900 s
  later, as for a session, and the entry is given up only after 96 such answers in a row
  (a day; the count is kept in memory),
- a fifth entry pushes out the oldest, which is deleted with the same log line.

Every crash point between staging and promotion leaves exactly one of: the old device
current and the new one owed, or the new device current and the old one owed.

Rules:

- `restore` for an account that is not the slot's, whose blob or secret is missing, or
  whose blob fails authentication answers `auth-required` and deletes nothing: none of
  these is ever read as "no account". Signing the account in again replaces it.
- `sign-out` deletes the device's secret first, then the blob and the slot. The secret is
  what makes the blob readable, and the core checks and reports secret deletion itself
  (`delete_account_secrets`). `storage.delete` reports nothing, so a blob that survives is
  tolerated: it is sealed data whose key is gone.
- The core deletes every secret of an account right after `sign-out` returns, the keys of
  that account's owed devices included. So `sign-out` works the account's owed entries
  itself, one attempt each while its 20 s last, and deletes what is left with the fixed log
  line; a device that could not be removed then stays on the phone (README).
- When the core removes the account while the module is turned off, no `sign-out` runs: the
  secrets go, unreadable blobs of about 1 KB each stay until an account is linked again,
  and the slot keeps naming the account. That does not lock the module: such an account
  gives way to the next one that is linked (step 7).
- The registry cannot tell "never written" from "could not be read" (`storage.get` reports
  both as nothing). A registry read as nothing is treated as empty: no removal is ever sent
  on that basis, and `restore` answers `auth-required` without deleting.
- No message text, QR text or ADV secret is ever stored. The ADV secret lives in memory for
  one connection.
- **Known limit:** the owed list is worked only while the module runs a timer, and a timer
  starts only from a call (`restore`, `sign-in`). A sign-in abandoned after the phone
  accepted it, followed by a daemon restart with no WhatsApp account, leaves its device on
  the phone until the next sign-in or until the user removes it there. The README says so.
- ponytail: blobs are rewritten in place, relying on SQLite's atomic write. The messaging
  spec needs rotation and measured write rates; this one writes a blob a handful of times.

### 10. Session (`session.rs`)

A connection is a small state machine (`connecting`, `handshake`, `waiting for success`,
`online`) that advances by polling, so that it can be driven both from inside a call and
from timer ticks. The module's own clock bounds it: 20 s from just before the open to
`<success>`, the open itself being capped at 10 s by the host.
A `timeout` from any binary operation (the call's budget nearly spent, or an open that
took the host's 10 s) ends the network part of that call: the module does no more socket
I/O in it and drops that socket. What the call owes locally is still done: `sign-out`
deletes its state ("Sign-out"), every other call returns at once.

**`restore(account)`** means "the session is up", which is how the core reads its answer
(`Ok` shows the account online, an error offline, and offline accounts are restored again
on the core's own schedule). It loads the state, then connects and logs in within the
call:

- `Ok` after `<success>`,
- `auth-required` when the state is missing, unreadable or `revoked`, or the login ends in
  the **Removed** class,
- `platform` with a fixed text otherwise. While an account is **Stopped**, or its backoff
  has not run out, `restore` answers that error without touching the network.

A device has one connection at most. When the session timer has already begun a login for
the account, `restore` opens nothing: it takes that connection's state machine over and
polls it to its end within what is left of its 20 s, and answers by its outcome. When the
session is already online, `restore` answers `Ok` at once.

**The session timer** fires every second while a session or an owed removal exists, and
never during `sign-in()` (section 7). A tick does at most one socket open (the only step
that can block for seconds) and otherwise only polls. It first closes any socket that
belongs to a device that is no longer the current one (the connection of the owed removal
in progress is that removal's own and is not one of these), then serves the session, then, when
the session is not in the middle of connecting, one owed removal ("State"):

- **Receive**: up to 32 WebSocket messages or 200 ms a tick.
- **Reconnect** a lost session when its backoff allows, advancing the state machine over
  the following ticks.
- `<success>`: `host.session(account, online)`, backoff reset, login counter stored. No
  reply is sent (the client sends none).
- **Removed** - `<failure>` 401, 403 or 406, `stream:error` with a `conflict` other than
  `replaced`, or code 516: set `revoked`, close, `host.session(account, auth-required)`, no
  reconnect, also after a restart. Before that, a failure 400, 401 or 403 on a LID login is
  retried once with the phone-number identity when the state holds one, as the client does,
  The retry needs a new connection, whose open the host may hold for 10 s and the module
  cannot shorten: it is made in the same attempt only when at least 12 s of the 20 s are
  left, and otherwise is the first step of the next attempt, which then starts without
  backoff. So an attempt never passes its 20 s. A login for an owed removal follows the
  same rule, the "next attempt" being the entry's next one, due at once and not counted
  as a failed attempt.
- **Stopped** - `<failure>` 405 or 409 (client update required) and `conflict
  type="replaced"`: `offline`, no reconnect until the daemon restarts, one fixed log line
  naming the case. A new QR would not help, so this is not `auth-required`. For 405 and 409
  the fix is a module release with a newer build (M5 measures how often).
- **Temporary** - any other failure or stream error, and any connection loss: `offline`,
  then reconnect with the client's backoff (Fibonacci from 1 s to 900 s, 10% jitter).
  `<failure>` 402 (a temporary ban) starts at the longest step, 900 s, so a banned account
  is asked about four times an hour and comes back by itself when the ban ends.
- **Keepalive**: the client ping after `15 s * (1 + random[0,1))` of silence; a socket
  with a request outstanding and nothing received for 20 s is closed as dead.
- **Server ping**: answered with the `iq` result.
- **Everything else inbound** is counted by tag and dropped: `message`, `receipt`,
  `notification`, `call`, `presence`, `chatstate`, `ib`, unknown `iq`s. No ack is sent for
  any of them in this milestone. What that makes the server do is M4.

The session never sends `<active/>`, never pulls the offline backlog (`offline_batch`),
uploads no pre-keys, requests no sync, and publishes no presence. A linked device that only
logs in and pings is the smallest footprint the protocol allows; whether the server
tolerates it for long is M4.

### 11. The outbound allow-list

Every stanza leaves through one function in `session.rs` that checks it against this list
and refuses anything else with an internal error (which closes the connection):

| Stanza | When |
| --- | --- |
| `iq type="result"` with no child | answer to `pair-device` and to a server ping |
| `iq type="result"` with `pair-device-sign` | answer to `pair-success` |
| `iq type="error"` with `error code="401"` | answer to a `pair-success` that fails a check |
| `iq type="get" xmlns="w:p"` | the client ping |
| `iq type="set" xmlns="md"` with `remove-companion-device` | sign-out, an owed removal, the old device of an account linked again |

Nothing with the tags `receipt`, `presence`, `chatstate`, `message`, `ack` or `call` can be
built at all: the module has no constructor for them. This is the module-side form of the
"never disturb the official clients" rule; the host cannot enforce it, it does not read a
module's traffic.

### 12. Sign-out

`sign-out(account)`: if the session is online, or a login succeeds, send
`remove-companion-device` with the device's own JID (LID form) and `reason="user_initiated"`,
and wait up to 3 s for its answer, as the client does. The whole call is bounded at 20 s by
the module's clock. Then, whatever happened, a `timeout` from a binary operation included:
close the socket, delete the state ("State":
the secret first), forget the account. When the remote removal did not happen, log one fixed line; the WIT call has no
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
| M6 | Which compressed format do inbound frames use? | zlib, gzip and raw deflate accepted |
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
- **Other modules and devices:** a failure of this module stays in it (host rule). Inside
  the module, a device blob is sealed with its account id and generation as associated
  data, so one device's blob does not open as another's.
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
9. README: the WhatsApp section (what works, one account, the risk, removing the device,
   and when a device has to be removed on the phone by hand).
10. Live acceptance with the owner, then the measurements into the doc.

## Touched files

- new: `modules/whatsapp/**`, `.specs/2026-12-17-whatsapp-sign-in.md`
- `crates/open-mess-host/src/{actor,sign_in,runtime}.rs`, `crates/open-mess/src/accounts.rs`
  and their tests, `modules/test-echo/src/lib.rs` (section 8)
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
- **T4 Noise:** the initial `h` equals the name with four NUL bytes, byte for byte, and
  the `h` after the prologue is a constant computed in the test from the doc's formula; a
  published `Noise_XX_25519_AESGCM_SHA256` test vector (source cited in the test) through
  the symmetric state; a full handshake against the test responder; a tampered
  message at each position fails.
- **T5 XEdDSA:** a known-answer verification vector from a public independent
  implementation (source cited); sign-then-verify over random keys and messages; signatures
  with the forbidden bits, a flipped bit, the wrong key, and a non-canonical point are
  refused. `cert.rs`: a valid test chain, and each of the six checks failing on its own.
- **T6 state:** seal and open; a flipped byte, another account's or another generation's
  blob, a `key` that does not parse and a missing blob all give `auth-required` and delete
  nothing; a simulated crash after each single write of staging and of promotion, followed
  by a timer tick, ends in exactly one of: the old device current and the new one owed, or
  the new one current and the old one owed; with the storage unreadable, or the current
  device's secret unreadable, no removal is sent for it; an owed removal logs in with that
  device's keys, sends the removal and deletes entry, blob and secret, gives up after three
  failed attempts, and treats a Removed failure as nothing to remove; a removal whose
  login takes several ticks keeps its connection across them; a 402 on that login uses up
  none of the three attempts and puts the next one 900 s later; a refused LID login is
  retried with the phone number before the entry is judged; a fifth entry pushes
  out the oldest; sign-out deletes the secret before the blob, and first sends the removals
  the account still owes; a registry that reads as nothing sends no removal.
- **T7 pairing:** the QR text for known keys; six refs rotated on the client's schedule and
  a second connection after them, with the same keys and a new ADV secret; a wrong HMAC and
  a wrong account signature answer `not-authorized` and store nothing; the state is fully
  staged before `pair-device-sign` leaves (order of the recorded writes); cancel before the
  scan, between staging and send (nothing sent, staged record gone), and after the send
  (device left owed, then removed remotely on the timer); after 515 and after a plain
  close alike the sign-in succeeds only when the proving login gets `<success>`, fails and
  deletes the staged device when that login is refused as Removed (a refused LID login
  being first retried with the phone number, which can succeed), and fails leaving it
  owed when the login gets no answer; the budget's end; with a staged device left over and
  a server that stalls, everything before the first QR still ends within 18 s and does no
  removal; three failed reconnects while a QR is shown end the sign-in, a reconnect that
  completes the handshake and then gets no `pair-device` counting as failed after 15 s; a second account is refused at `pair-success` with nothing stored while the
  first is confirmed, in a fresh instance that never restored it too, and when this
  instance restored the first even though its secret reads as missing; it is accepted when
  the first was never confirmed, or was not restored in this instance and has no secret; a
  pairing connection that drops while the QR is shown is replaced and the next QR works; linking the connected account again keeps its device current until promotion,
  survives a cancel at every step before promotion with the old session reconnecting afterwards, and on
  success puts the old device on the owed list, whose removal the timer sends; a removal
  answered with an error, or not answered, is tried three times before the entry goes.
- **T8 session:** the login payload's fields; `restore` answers `Ok` only after
  `<success>`, `auth-required` for each Removed case (which also sets `revoked` and stops
  reconnecting, also after a restart), and `platform` without network I/O while Stopped or
  backing off; the phone-number retry after a refused LID login; 405 stops reconnecting
  without `auth-required`; 402 retries at 900 s; backoff times; the ping schedule and the
  dead-socket rule; a server ping is answered; a server that accepts the connection and
  then says nothing costs a tick no more than the open, and `restore` no more than 20 s; a
  `timeout` from a binary operation ends the call's I/O at once; a `restore` that arrives
  while the timer's login is under way opens no second socket and answers by that login.
- **T9 allow-list:** the fake server sends one stanza of every inbound kind, including
  `message`, `receipt`, `presence`, `chatstate`, `call` and `notification`, during pairing,
  after login, across a reconnect and around sign-out. Every recorded outbound stanza is
  decoded and must match the table of section 11; the test fails on any other tag.
- **T10 sign-out:** online (the stanza, then state gone), offline (state gone, the fixed
  log line), and with a `timeout` from the open (no more socket I/O, state gone all the
  same).
- **T11 host:** section 8, with `test-echo`.
- **T12 integration:** the built component loads in the host; its tools answer
  `not-supported` over MCP and the CLI alike (a read at once; `send`, `edit_message` and `react` under "with
  confirmation" when the core asks the module to describe the target, so that no approval
  is shown; `set_status` as the core's own path for it gives); Teams tools and
  aggregation are unchanged with the module loaded and no sign-in running; a trap injected into the WhatsApp module leaves Teams running.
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

- Codex R2 P2 and GLM R2 P3, "an owed removal is lost when the daemon restarts with no
  WhatsApp account": accepted as a documented limit, not fixed. No export runs when a
  module loads (`manifest()` has no imports), so finishing it would need a new start-up
  call in the module contract, a change out of proportion to a device entry the user can
  remove on the phone and that the next sign-in removes anyway. Stated in "State" (Known
  limit) and in the README step.
- Codex R3 P2, "a storage read that fails once makes the module act on an empty view":
  fixed as far as the module can (one value, and nothing destructive is done from an
  empty one). What is left - a sign-in that starts from a registry it could not read
  writes a new one, and the earlier account then needs a new QR - is not fixed:
  `storage.get` cannot report a failure, and changing that is a change of the module
  contract for every module, outside this spec.
- Codex R4 P2, "one failed secret read lets another account replace the connected one":
  fixed for every account this instance restored or signed in, which never gives way. Not
  fixed for an account the core did not restore in this instance (a restore skipped after
  a module crash) whose secret also fails to read at that moment: `secrets.get` cannot
  report a failure either, same reason as above.
- Codex R4 P2, "a fan-out tool waits for WhatsApp while its sign-in runs": rejected as out
  of scope. A module serves one call at a time, so calls wait during the sign-in of any
  module (Teams with a device code or a sign-in page as well, `actor.rs`, `serve`); this
  spec adds no new wait and changes no core code path. Letting a fan-out skip a module
  that is signing in is a core change of its own. T12 now says what it covers.
- GLM R5 P2, "padding the Noise name with NUL bytes is not the Noise rule, the rule is to
  hash a short name": rejected as a misreading of the Noise specification, whose
  `InitializeSymmetric` pads a name of at most `HASHLEN` bytes with zero bytes and hashes
  only a longer one. The useful half is taken: the spec no longer rests on that sentence,
  the doc's bytes are binding, and T4 pins the initial `h`.
- Codex R5 P2, "an agent's write to WhatsApp is put before the user for approval and only
  then answers not-supported": rejected, and in R7 for a better reason than first given
  (Codex's own R7 P3): under "with confirmation" the core calls `describe-target` before
  it creates the approval (`pending.rs`, `Write::Confirm`), and this module answers
  `not-supported` there, so `send`, `edit_message` and `react` show no approval at all.
  `set_status` has its own path in the core, which this spec does not change; a module
  cannot declare which shared tools it implements, and adding that is a change of the
  tool registry for every module.

## Round changelog

R1: initial design.

R2: the account cap counts live sessions, so an account that needs a new QR can always be
signed in again (Codex P2). A new pairing is staged beside the current state and promoted
only on success, with the secret as the single commit point (Codex P2, P2; GLM P3); no
account list is kept, so state the core does not know cannot take a slot (Codex P2, P2).
`restore` logs in within the call, so its answer means what the core takes it to mean
(Codex P2). A sign-in cancelled after the phone accepted it removes its device by itself
instead of relying on an error text the host replaces (Codex P2). Deleting state is the
secret first; a surviving blob is tolerated and said so (Codex P2). The discarded success
is cleaned up by the daemon, which knows whether it has the account, not by the host
(GLM P2). Connections advance by polling with the module's own time limits, and a binary
`timeout` ends a call's I/O (GLM P3). A temporary ban is retried, not stopped (GLM P3).

R3: one account per open_mess in this milestone, which removes the session cap and its
contradictions (Codex P2) and bounds what a sign-in freezes: the host serves no timer and no
earlier socket during `sign-in()`, so that is now stated, tested, and nothing in a sign-in
depends on them (Codex P1, P2; GLM P2, P3). The old device of an account linked again and
every abandoned pairing go onto an owed list that only the timer works, so a sign-in does
no network clean-up before its first QR and stays within 25 s (GLM P2). A dropped
connection after `pair-device-sign` no longer counts as success: the sign-in proves the
device by logging in with it before promoting (Codex P2). The commit point and the owed
list are in the module's one store, so an unreadable secret can never make a committed
device look abandoned (Codex P2).

R4: slot, owed list and generation are one stored value, so no partial read can separate
them (Codex P2). Whether another account may take the slot is decided from a stored
"confirmed" mark and the presence of the device's secret, not from what this instance
happens to remember (Codex P2). `sign-out` works the account's owed removals itself,
because the core deletes their keys right after it (Codex P2). The existing account's
`renew` after a discarded success is spelled out (GLM P3), and the login payload's values
are fixed in `identity.rs` (GLM P3).

R5: an account this instance restored or signed in never gives way to another, whatever a
secret read says (Codex P2). A pairing connection lost while the QR is shown is replaced
(GLM P3). The fan-out wait during a sign-in is recorded as rejected (Codex P2).

R6: the time before the first QR is 18 s, because what is left of the call limit then is
every later socket open's budget (GLM P2). A lost pairing connection gets three attempts
and then ends the sign-in; that a stale QR can stay up meanwhile is said, not denied (Codex
P2). Promotion is named as the point where a sign-in completes, a cancel after it is told
to the user as "signed in again", and T7 no longer asks for the impossible (Codex P2). The
initial Noise hash is pinned by the doc and by a test (GLM P2, otherwise rejected). Writes
under "with confirmation" are recorded as rejected (Codex P2).

R7: a replacement pairing connection has 15 s to bring `pair-device`, so a silent server
cannot keep a stale QR up for the rest of the budget (Codex P2). `restore` takes over a
login the timer has begun, and never opens a second connection for a device (Codex P2).

R8: a secret or blob of an owed device that cannot be read is a failed attempt, not an
immediate deletion (Codex P2). A `timeout` from a binary operation ends a call's network
part only, and `sign-out` still deletes its state (Codex P2). T12 and the write-approval
rebuttal follow the core's real order, `describe-target` before the approval (Codex P3).
The phone-number retry stays inside the connection's 20 s (GLM P3).

R9: the phone-number retry is made in the same attempt only when 12 s are left, since an
open cannot be shortened (Codex P2). A temporary ban does not use up an owed removal's
three attempts (Codex P2). Raw deflate is accepted like the client does (GLM P3).

R10: the login that proves a pairing, and the login of an owed removal, make the
phone-number retry too (Codex P2, GLM P3).

R11 (after the tenth and last review round, not reviewed): an owed removal counts as done
only on an `iq result`; an error or silence is a failed attempt (Codex R10 P2).

R12 (from the commit review of the R2 to R11 text): the timer does not close the
connection of the owed removal it is working on (Codex P2); T6, T7 and T10 cover the rules
of R8 to R10 (GLM P2).

R13 (not reviewed as a round; corrections from re-reading the client for the wire constants,
`docs/protocols/whatsapp.md`, "Wire constants", which is binding where this spec is vaguer):

- The compressed flag of a frame is the mask `0x02`.
- A certificate's `issuerSerial` must be present; absent is not the same as 0, so `proto.rs`
  keeps the difference.
- Signature verification follows the client: the signature's bits `0x60` of the last byte
  must be clear, and beyond that the check is the plain Ed25519 equation, not the stricter
  variant. A stricter check would refuse nothing an honest server sends, but the tests pin
  the client's rule.
- `pair-success`: `isChatDbLidMigrated` is checked only when `client-props` is present; a
  failure there, like any failure other than a wrong HMAC or account signature, ends the
  pairing without the error `iq` (the client sends `not-authorized` for those two only).
  `device@jid` (the phone-number JID) is required, as in the client for ordinary accounts.
- The answer to a server ping has no `id` (`type`, `to` only); the allow-list has it as its
  own shape.
- The payload writer writes the values the client sets explicitly even when they are
  defaults (`passive`, `pull`, `releaseChannel`, `webSubPlatform`, empty `manufacturer`,
  empty country), in ascending field order, and never sets `lidDbMigrated`.
- Text content of a node is always sent as bytes; `to="s.whatsapp.net"` is a JID pair
  without a user; attribute order is fixed per stanza as the doc lists it.

R14 (not reviewed as a round; the text catches up with the code of the cryptographic layer):
the crate has `adv.rs` for the `pair-success` identity (HMAC, account signature, device
signature); `curve25519-dalek` alone gives X25519 and the client's verification rule, so
`x25519-dalek` and `ed25519-dalek` are not dependencies, and randomness is passed in by the
caller (`getrandom` enters with the component glue); the certificate check has the doc's
seven steps; T5 follows R13 (a non-canonical `S` is accepted as the client does, bits
`0x60` are refused). Whether the phone is the business app, which decides the hosted HMAC
prefix, cannot be read from `pair-success` by the documents we have: the module assumes it
is not, and a business primary is out of scope with the business accounts themselves.
