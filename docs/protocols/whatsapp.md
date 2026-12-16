# WhatsApp Desktop client protocol

Status: sections 1-13 (2026-12-16) come from static analysis of the installed package: no
account was signed in for them, no request was sent to any WhatsApp service, and nothing from
the official client's user data (`%LOCALAPPDATA%\Packages\5319275A.WhatsAppDesktop_...\`) or any
browser profile was read. The live observations of 2026-12-16 (process tables, public DNS and
packet metadata, "Live results" at the end) were taken with the user present and override the
static sections where they differ. Everything that open_mess will depend on still needs its own
redacted live capture before code relies on it (AGENTS.md, "Protocol facts are verified, not
remembered").

Every fact carries one marker:

- **CONFIRMED** - present in the shipped client code or configuration; evidence given.
- **UNCONFIRMED** - static analysis could not settle it; see "Needs live capture".
- **CONFIRMED LIVE** - observed on the user's machine with the user present; date and "Live
  results" item given.
- **CHANGED** - the live observation differs from what the shipped code alone suggested; what
  actually happens is given.

"Shipped code does X" never proves the server accepts X from a different client.

## Sources and method

| Artifact | Identity (sha256, first bytes) |
| --- | --- |
| Package | `5319275A.WhatsAppDesktop_2.2647.101.0_x64__cv1g1gvanyjgm`, WinUI 3 full-trust app |
| `AppxManifest.xml` | `c38d5e518f596b59...` |
| `WhatsApp.Root.exe` | `36ae9bb2ef78afaf...` (.NET 8 app host, 8.0.15 per `WhatsApp.Root.deps.json`) |
| `WhatsApp.Root.dll` | `05a81a05f4bf3313...` (managed, app layer) |
| `WhatsApp.Core.dll` | `2a84c930b9896153...` (managed, 5.4 MB, business logic and storage) |
| `WhatsApp.Networking.dll` | `e24a38a804b79c59...` (managed, 493 KB, the wire protocol) |
| `WinRTAdapter.dll` | `ea3a9df5b65ed5b7...` (native C++/WinRT, the JS bridge) |
| `WhatsAppNative.dll` | `eaba0260aac2433c...` (native: media, Curve25519, SQLite, regex) |
| `WhatsAppNative.Voip.dll` | `93c341300c9532d7...` (native, 13.8 MB: WebRTC) |
| `WhatsAppRust.dll` | `31bb5d27d6fd83fe...` (Rust media library) |
| `Extensions\CodeVerify\Chrome\` | manifest v3 "Code Verify" 4.0.0 |
| `Extensions\Zoom\` | manifest v3 "Zoom" 1.0.0 |

REA was the primary tool. What it produced, by Evidence id:

| Evidence | Operation and input | What it established |
| --- | --- | --- |
| `ev_5e257c91...` | `inspect_managed_artifact` on `WhatsApp.Networking.dll` | managed PE, .NETStandard 2.0, 805 TypeDefs, 2816 methods, refs only `netstandard`, `System.Reactive`, `WhatsApp.Core` |
| `ev_18bf43ea...` | `inspect_managed_artifact` on `WhatsApp.Core.dll` | managed PE; metadata (4.5 MB) exceeds the 64 MB representation budget: member facts unknown to REA |
| `ev_1d19fd1a...` | `inspect_managed_members` on `WhatsApp.Root.dll` | unavailable, same budget reason |
| `ev_b970fa30...` | `inspect_managed_members` on `WhatsApp.Networking.dll` | unavailable, same budget reason |
| `ev_c12a80fa...` | `inspect_managed_members` on `WinRTAdapter.dll` | the PE has no CLI metadata: WinRTAdapter is a native component, not managed |

REA limits recorded so nobody repeats them:

- Every `WhatsApp.*` managed assembly expands past REA's 64 MB metadata representation budget,
  so member inspection returns `unavailable` for all of them. Only the artifact-level facts
  (PE/CLI header, table row counts, assembly refs) came through where the metadata is small.
- `WinRTAdapter.dll` is native C++/WinRT despite the name; its types are registered in
  `AppxManifest.xml`, not in a managed assembly.

Everything past those limits came from heap-level reads of the copies (scratch directory
`%TEMP%\opencode\whatsapp-pkg`): a small ECMA-335 reader for the `#Strings` and `#US` heaps
(namespaces, compiler names, string literals) and byte scans for ASCII/UTF-16 strings. Those
facts cite the assembly and the location they were read from instead of an Evidence id. The
source-path literals in the binaries say the package was built from Meta's `fbsource` tree
(`D:\full-fbsource\whatsapp\windows\main\src\...`), and class names carry their file names
(`WhatsApp.Networking\XMPP\BinTreeNodeWriter.cs`, `WhatsApp.Root\Bridge\WamController.cs`,
`WhatsApp.Root\AppModel.cs` and others).

## 1. Package layout and the hybrid architecture

- **CONFIRMED** the app is a .NET 8 full-trust WinUI 3 application (`WhatsApp.Root.exe`,
  `Windows.FullTrustApplication`, Windows App SDK 2.3.1, WebView2 1.0.3967.48 as an external
  dependency; `AppxManifest.xml`, `WhatsApp.Root.deps.json`).
- **CONFIRMED** the UI is the WhatsApp web client loaded from `https://web.whatsapp.com` in a
  WebView2 window: the bootstrap URL is
  `https://web.whatsapp.com/spin?subplatform=win_hybrid&revision=` (string in `WhatsApp.Root.dll`),
  and dev environments exist: `https://dev-web.whatsapp.com/`,
  `https://dev-web.my-od.whatsapp.com/` (same file). The `win_hybrid` label alone does not
  identify which process manages the chat session.
- **CONFIRMED** the native side ships the complete protocol stack:
  `WhatsApp.Networking.dll` contains the socket transport, the binary XMPP writer/reader and the
  stanza builders (sections 3-6), and `WhatsApp.Root.dll` hosts a bridge layer between the two
  (section 7).
- **CHANGED, live (2026-12-16, "Live results" 2 and 5):** the web view held the long-lived
  TCP connection in all three observed starts. The second run identifies the server on port
  443 by SNI as `web.whatsapp.com`. This is the strongest candidate for the chat connection.
  Socket ownership does not establish where application messages are processed. The role of
  `web_is_direct_connection_for_plm_transparent` (`WhatsApp.Networking.dll`) and the purpose
  of the two native start-up connections remain **UNCONFIRMED**.
- **CONFIRMED** the process model: `WhatsApp.Root.exe` is also a COM background task server
  (`-RegisterForBGTaskServer /nowindow /pushnotification`, class `082f08a8-...`, manifest) and the
  toast activator (`----AppNotificationActivated:`, class `bebd6a5e-...`), plus a startup task
  (manifest). One process family, no browser engine outside the window: the WebView2 browser
  process exists only while the app runs.

## 2. Sign-in and device linking

- **CONFIRMED** the desktop is a *linked device*: protocol properties carried in server
  responses include `pair-device`, `linked_device_max_count`, `linked_parent`,
  `device-list`, `device_hash`, `device_fanout`, `deviceid`, `session_update`, `smax_id`
  (string literals in `WhatsApp.Networking.dll`).
- **CONFIRMED** JID families in the wire code: `@s.whatsapp.net` (phone-number JID), `@lid`
  (LID, the second identity space), `g.us` (groups), `bot`, plus `addressing_mode` with values
  `pn` and `lid` parsed in `StanzaParsers\AddressingModeParser.cs` - the server tells the client
  which identity space a conversation is addressed in.
- **CONFIRMED** OTP deep links `https://www.whatsapp.com/otp/code` and
  `https://www.whatsapp.com/otp/copy/` (`WhatsApp.Networking.dll`) sit next to the device-linking
  code.
- **UNCONFIRMED** the full linking flow: the QR scan itself happens on the phone; the exact
  registration request sequence (`iq` names, certificate handling) is not visible from string
  literals alone. Needs live capture.
- **UNCONFIRMED** whether the desktop can *create* an account, or only link: no account-creation
  endpoint string was found.

## 3. Transport

- **CONFIRMED** the streaming transport opens with a literal HTTP-style request line
  (`WhatsApp.Networking.dll`):

  ```
  POST /chat HTTP/1.1
  Host: c.whatsapp.net
  User-Agent: Mozilla/5.0 (compatible; WAChat/1.2; +http://www.whatsapp.com/contact)
  Transfer-Encoding: chunked
  ```

  followed by chunked framing; the reader also handles `0\r\n\r\n` (chunk terminator). This is
  the classic WhatsApp streaming transport: one socket, request framed as HTTP, responses
  streamed as binary frames.
- **CHANGED, live (2026-12-16, "Live results" 2, 4 and 5):** the session was not seen on
  `c.whatsapp.net`. That name and `e1`-`e7.whatsapp.net` resolved to four addresses of a shared
  accelerator. The watcher saw no connections to those addresses. The web view's long-lived
  connection goes to the address `web.whatsapp.com` shares with `static.whatsapp.net`, `mmg.whatsapp.net`,
  `pps.whatsapp.net`, `call.whatsapp.com`, `wa.me` and `www.whatsapp.com` (`185.60.217.53`, PTR
  `whatsapp-cdn-shv-01-ber1.fbcdn.net`, IPv6 `2a03:2880:f236:c6:face:b00c:0:167`). The native
  start-up connections went to `150.171.109.53` and either `4.207.24.68` or `4.209.244.239`.
  The DNS checks did not identify these hosts.
- **CONFIRMED** raw sockets are used (`System.Net.Sockets` in `WhatsApp.Networking.dll`
  references; `direct_connection`, `routing_info`, `edge_routing`, `fallback_hostname`,
  `fallback_ip4`, `fallback_ip6`, `media_conn`, `download_buckets`, `max_buckets`,
  `direct_path` node names in the same assembly): the server hands out per-bucket media hosts
  and alternate edges in-band.
- **CONFIRMED** media hosts `mmg.whatsapp.net` and `mmg-fallback.whatsapp.net`
  (`WhatsApp.Networking.dll`).
- **CONFIRMED LIVE (2026-12-16, "Live results" 5):** the long-lived WebView2 connection to
  `web.whatsapp.com` on TCP 443 negotiated TLS 1.3 with `TLS_AES_128_GCM_SHA256`. The client
  offered only `http/1.1` via ALPN. The selected application protocol, any WebSocket upgrade
  and use of the native request shown above remain **UNCONFIRMED**. TCP 5222 was absent in
  this run.

## 4. Wire format: binary XMPP

- **CONFIRMED** the payload is WhatsApp's binary XMPP: a token-dictionary tree writer and
  reader (`WhatsApp.Networking\XMPP\BinTreeNodeWriter.cs` path literal plus its error strings
  "invalid token/length in getToken", "invalid list size in readListSize: token",
  "bad nibble"), stream events `xmlstreamstart` / `xmlstreamend`, and list-size byte forms.
- **CONFIRMED** node and attribute names in the dictionary (strings in `WhatsApp.Networking.dll`):
  `iq`, `message`, `receipt`, `presence`, `ack`, `call`, `notification`, `usync`, `ping`,
  `query`, `list`, `item`, `enc`, `key-index-list`, `key-index`, `keygen`, `identity`,
  `registration`, `device-identity`, `handshake`, `stream:error`, `contacts`, `media`,
  `offline`, `offline_preview`, `chatstate`, `config`, `props`, `abprops`, `appdata`,
  `sidelist`, `multicast`, `md-msg-hist`, `md-app-state`, `privacy_token`, `verified_name`,
  `verified_level`, `picture`, `w:profile:picture`, `w:gp2` (groups v2), `w:m`, `w:p`, `w:stats`,
  `w:profile:picture` variants `thumbnail-image/video/document/link/gif`, `biz-cover-photo`,
  `disappearing_mode`, `ephemeral`, `expire`, `ttl`, and stanza attributes (`to`, `from`, `id`,
  `t`, `type`, `class`, `xmlns`, `notify`, `participant`, `edit`, `target`, `ts`, `count`,
  `mode`, `duration`, `secret`-like fields).
- **CONFIRMED** receipts exist as first-class nodes (`receipt` with `read`, `played`,
  `delivery`, `readreceipts` strings, and `decrypt-fail`, `retry`, `in`, `out`, `active`,
  `inactive`, `available`, `unavailable`, `composing`, `paused`, `error`, `conflict`,
  `item-not-found`, `not-authorized`, `401` value strings). open_mess must never send the
  receipt variants that mark messages as read (AGENTS.md, "Never disturb the official clients").
  As for Teams, the module is what enforces it - an allow-list of what it sends, like
  `modules/teams/src/chat.rs:400` - because the host does not read a module's traffic (design
  threat model, section 15, rebuttal R4).
- **CONFIRMED** attribute padding and stream control: `attribute_padding`, `heartbeat`,
  `heartbeat interval-like` values (`1080`, `540`), `0`,`1`,`2`,`3` enum-ish strings.
- **UNCONFIRMED** the exact token dictionary values (the writer's token tables are built from
  code arrays, not string literals visible in the heap dump). Needs a decompile pass or live
  capture.

## 5. End-to-end encryption

- **CONFIRMED** the Signal-style message envelopes are named in the wire code: `skmsg`
  (SenderKeyMessage), `pkmsg` (PreKeySignalMessage), `enc` with `skmsg`/`pkmsg` values,
  `key-index-list`, `keygen`, `device-identity`, `identity`, `signature`, `privacy_token`,
  `resendEncRekeyRetry`, `resendOfferOnDecryptionFailure` (the last two on the VoIP bridge,
  section 11).
- **CONFIRMED** a native crypto primitive exists: `WhatsAppNative.Curve25519`
  (ActivatableClass, `AppxManifest.xml`). The Rust media layer and VoIP layer also handle
  encrypted payloads (`shouldEncryptBeforeSending`, decryption-failure events).
- **UNCONFIRMED** the actual handshake: no `Noise_...` protocol-name string was found in any
  shipped binary (byte scan over all copied DLLs, ASCII and UTF-16). The TLS handshake in
  "Live results" 5 tells us nothing about an additional application handshake inside TLS.

## 6. Smax: the typed session layer

- **CONFIRMED** `WhatsApp.Networking.dll` carries a generated, typed layer named `smax` over the
  node protocol: namespaces `WhatsApp.Networking.Smax` and
  `WhatsApp.Smax.Generated.<Domain>.<Direction>` with per-domain message classes
  (from the `#Strings` heap of `WhatsApp.Networking.dll`):
  - `Blocklists` (incoming/outgoing)
  - `Bot` (incoming/outgoing)
  - `Chatstate` (outgoing)
  - `DirtyBits` (incoming/outgoing)
  - `Groups` (incoming/outgoing)
  - `Offline` (incoming: `ThreadMetadata`, ...)
  - `Pings` (incoming/outgoing: `ClientResponseServerResponse`)
  - `PreKeys` (incoming `Set` with `SetResponseSuccess`/`...PreKeySuccessVnameFailure`/`...RequestError`/`...ServerError`; outgoing)
  - `Presence` (incoming `ServerUpdate`; outgoing)
  - `Tos` (acceptance state set/query, incoming notifications)
  - `UnifiedSession` (outgoing)
- **CONFIRMED** generated handler classes per message (`...Handler`, `...ServerRequest`,
  `...ResponseSuccess`, `...ResponseClientError`, `...ResponseServerError`) with their
  `D:\full-fbsource\...` path literals; `smax:any` and `smax_id` string literals sit in the same
  assembly. This is a request/response framework with per-domain codegen, not a hand-written
  stanza pile.
- **UNCONFIRMED** whether each smax message rides inside an ordinary `iq`/`message` node or
  replaces the stanza encoding wholesale (the `UnifiedSession` domain suggests the latter for the
  session core). Needs live capture.
- **CONFIRMED** group details still parse on the node level (`StanzaParsers` `ParseGroupInfo`):
  `subject`, `s_o`/`s_t` (subject author/time), `creation`, `creator`, `announce`, `locked`,
  `support`, `suspended`, `member_add_mode`, `all_member_add`, `default_sub_group`, `parent`,
  `linked_parent`, `growth_locked`, `limit_sharing_enabled`, `incognito`, `capi`,
  `membership_approval_request`, `membership_approval_mode`, `group_join`, `size`, `addressing_mode`
  (`WhatsApp.Networking.dll`).

## 7. The web-view session and the bridge layer

- **CONFIRMED** the web client talks to native through a dynamic WinRT dispatch adapter:
  `WinRTAdapter.DispatchAdapter` with a factory per bridge
  (`WinRTAdapter.dll`, `AppxManifest.xml`, and the `WinRTAdapter.XxxBridge` type-name strings in
  `WhatsApp.Root.dll`). Bridges observed (`WinRTAdapter.dll` strings + manifest):
  `AbPropsBridge`, `AppActivationBridge`, `BrowserExtentionsBridge`, `ClientKeyBridge`,
  `ContactsBridge`, `DebugFeaturesBridge`, `LifecycleBridge`, `LinksPreviewBridge`,
  `MediaFilesBridge`, `MediaTranscodingBridge`, `MetaConfigBridge`, `NativeAppStateBridge`,
  `OdsBridge`, `PicturesBridge`, `PreferencesBridge`, `RateAppBridge`, `RingtoneBridge`,
  `SQLiteBridge`, `ScalingControlBridge`, `ServerEncKeySaltBridge`, `SharesheetBridge`,
  `SystemIntegrationsBridge`, `TouchpadFixBridge`, `VoipBridge`, `VoipSignalingBridge`,
  `WamBridge`, `WebUpdateBridge`.
- **CONFIRMED** bridge methods observed in `WinRTAdapter.dll` strings (selection):
  - `SQLiteBridge`: `executeSqlite` (the web client's database access is native SQL execution).
  - `ClientKeyBridge`: `getClientKey`, `setClientKey`, `clearClientKey`;
    `ServerEncKeySaltBridge`: `getServerEncKeySalt`, `setServerEncKeySalt` - the database
    encryption material is native-owned and handed to the web client on demand.
  - `NativeAppStateBridge`: `getAppState`, `setConfigs`, `detectNativeClockSkew`,
    `getNowSinceProcessStartMs`, `updateServerTimeAsync`, `updateWebRevision`,
    `hasBootstrappedSuccessfully`.
  - `ContactsBridge`: `requestDeviceJidList`, `requestPhoneNumberJid`, `requestLidJid`,
    `handleDeviceJidList`, `handlePhoneNumberJid`, `handlePhoneNumberJidBatch`, `updateContacts`,
    `invalidateContacts`, `receiveFrequentContacts`, `requestFrequentContacts`,
    `receiveFrequentChatsForSharing`, `setProfilePictures`, `setChatNameAndIcon`,
    `setSelfCountryCode`, `verifyPicture`.
  - `VoipBridge` / `VoipSignalingBridge`: see section 11.
  - `SystemIntegrationsBridge` / notifications: see section 8.
  - `MediaFilesBridge` / `MediaTranscodingBridge`: see section 10.
  - `LifecycleBridge`: `handleWebViewReady`, `connect`, `connectWithReason`, `disconnect`,
    `connectEvent`, `disconnectEvent`, `handleConnectionState`, `handleSignOut`,
    `endBackgroundRun`.
  - `WebUpdateBridge`: `requestUpdate`, `requestUpdateEvent`.
  - `OdsBridge`: `incr`, `incrRequested`, `getAllKeyNames` (analytics counters).
  - `WamBridge` (`WhatsApp.Root\Bridge\WamController.cs`): analytics event export.
- **CONFIRMED LIVE (2026-12-16, "Live results" 3 and 5):** QUIC connections to
  `web.whatsapp.com` and `static.whatsapp.net` on UDP 443 used TLS 1.3,
  `TLS_AES_128_GCM_SHA256`, with X25519MLKEM768 (0x11ec) and x25519 key shares offered.
  The client offered HTTP/3 (`h3`). The summaries do not show the server's ALPN choice.
- **UNCONFIRMED** the dispatch schema (JSON shape, error channel) and whether the bridge is
  restricted to `web.whatsapp.com` (a bare `.whatsapp.com` string exists in `WhatsApp.Root.dll`;
  enforcement not proven). Needs live capture or decompile of `DispatchAdapter`.

## 8. Notifications, WNS and background runs

- **CONFIRMED** Windows push notifications are used: `WhatsApp.Root.dll` creates the WNS channel
  (`PushWnsTokenAsync`, "Failed to create WNS push channel", "Exhausted retries creating WNS push
  channel"), exposes `System.Reactive.Subjects.Subject`1[Windows.Networking.PushNotifications.RawNotification]`,
  a background task COM server (`/pushnotification`, `PushTask`), and toast activation
  (`----AppNotificationActivated:`); the manifest declares
  `windows.toastNotificationActivation` and `windows.backgroundTasks`.
- **CONFIRMED** the token crosses the bridge both ways: event `WnsToken`
  (`EventHandler_For_WnsToken` in `WinRTAdapter.dll`), bridge methods
  `updateNotificationsToken`, `acknowledgeNotificationsToken`, `notificationsTokenJson` /
  `notificationsTokenJsonEvent`, and `messageNotificationAction` / `...Event`,
  `showMessageNotification`, `closeMessageNotification(s)`, `isNotificationEnabledInSystem`,
  `isPermissionGranted`, `requestObtainDevicePermissionAsync`.
- **CONFIRMED** a "background run" model: background runs have phases
  (`WhatsApp.Background.BackgroundRunPhase`), records (`background_run_records`), telemetry
  (`BackgroundRunTelemetry`), and hand-over to a fresh process ("Process handover: previous
  process did not exit in time", "previous WebView2 browser process did not exit in time");
  a background run can answer a call and hand over to the foreground process
  ("a call was answered after the run committed to exiting").
- **UNCONFIRMED** WNS channel URI shape and payload format (never observed - no traffic).

## 9. Storage

- **CONFIRMED** store names (strings in `WhatsApp.Root.dll`, `WhatsApp.Core.dll`):
  `genericStorage.db` (with `web_preferences` and `background_run_records` tables),
  `contactsState.db` (contacts sync state, `StoreContacts`, invalid-contact tracking),
  `callExitRecord.dat`, `startup_attempts`, `app_instance_redirection`, `startup_telemetry`,
  `db_encryption` (a marker next to the client-key bridge names).
- **CONFIRMED** `WhatsApp.Core.dll` has a `WhatsApp.Sqlite2` namespace (`SqliteResult`) and a
  `Database\IDbEntitiesCache.cs` path literal: SQL is executed from managed code
  (`executeSqlite` bridge goes to native `WinRTAdapter`/`WhatsAppNative.Sqlite`).
- **CONFIRMED** media cache integrity: cached files are verified by hash and deleted on
  mismatch ("Cached media file hash mismatch. The file will be deleted and the database record
  removed.", "Cached file path exists in database but file not found for hash: ...").
- **UNCONFIRMED** the exact database schema and the encryption algorithm behind
  `ClientKeyBridge`/`ServerEncKeySaltBridge` (the key material itself stays in native/DPAPI-like
  storage; not read, and must never be read).

## 10. Media pipeline

- **CONFIRMED** `WhatsAppRust.dll` is the media library: Rust module paths
  `xplat\whatsapp\wamedia\libwamediastreams-rs`, `libmp4operations-rs`, `libwamediadetection-rs`
  (mp4/mp3/ogg/opus/amr/qcelp/speex parsing, remuxing, repair, forensics).
- **CONFIRMED** the media bridge surface (`WinRTAdapter.dll`): `tryCopyCachedMediaFile`,
  `tryOpenCachedMediaFileFile`, `trySaveCachedMediaFileAs`, `trySaveMediaFileFromSharedBuffer`,
  `tryRequestSharedBufferForMediaFile`, `tryRequestSharedBufferForTranscodingAsync`,
  `performVideoTranscodingFromSharedBuffer`, `shouldEncryptBeforeSending`,
  `prepareForMediaFileSaving`, `prepareForZipArchiveSavingAndUnarchiveToFolder`,
  `waitTillMediaDownloadCompletes`, `selectFolderForBulkMediaSaving`,
  `tryRegisterCachedMediaFileForDragOut` (drag-out of media into other apps with hash checks and
  name-length limits), thumbnail sizes `64x64`/`208x208`/`424x424`/`1080x1080`.
- **CONFIRMED** upload/download placement comes from the socket (section 3:
  `download_buckets`, `media_conn`, `mmg.whatsapp.net`).
- **UNCONFIRMED** upload protocol details (auth token fields, encryption key distribution for
  media).

## 11. VoIP

- **CONFIRMED** calls run on native WebRTC: `WhatsAppNative.Voip.dll` contains WebRTC source
  strings (`https://webrtc.googlesource.com/src/`, RTP header extensions incl.
  `abs-capture-time`, `transport-wide-cc-02`, `playout-delay`, AV1 RTP), and the managed side
  (`WhatsApp.VoIP.dll`) talks to `https://graph.facebook.com/` and
  `https://static.whatsapp.net/wa/static/network_resource` (both strings in `WhatsApp.VoIP.dll`).
- **CONFIRMED** the signaling is XML-ish and crosses the bridge as events: WinRT types
  `XmlNode`, `XmlAttr`, `VoipSignalingXmppEventArgs` (manifest), bridge methods
  `handleIncomingSignalingOffer`, `handleIncomingSignalingMessage`, `handleIncomingSignalingAck`,
  `handleIncomingSignalingReceipt`, `handleSignalingXmpp`, `handleSignalingXmppEvent`,
  `signalingXmppJson`, `signalingXmppJsonEvent`, `EventHandler_For_SendVoipSignalingXmpp`
  (`WinRTAdapter.dll`).
- **CONFIRMED** the call bridge surface (`WinRTAdapter.dll`): `voipInit`, `startCall`,
  `startGroupCall`, `joinOngoingCall`, `inviteToCall`, `endCall`, `checkOngoingCalls`,
  `rejectCallWithoutCallContext`, `previewCallLink`, `previewAndJoinCallLink`,
  `openCallTransferLobby`, `transferCallStartAsync`, `handleVoipCall`/`...Event`,
  `handleVoipReady`/`...Event`, `handleOngoingCallInfo`, `handleRequestJoinCallEvent`,
  `handleRequestOngoingCallInfoEvent`, `handleRequestOpenChatEvent`, `handleCallAgain`,
  `handleLidCallerDisplayInfo`, `getDeviceCountAsync`, `requestObtainDevicePermissionAsync`,
  `setIncomingOfferReceivedMs`, `resendEncRekeyRetry`, `resendOfferOnDecryptionFailure`,
  `handleLidJid`/`handleRequestLidJidEvent`, `handlePhoneNumberJid`/`...Batch`.
- **CONFIRMED** call-link types in the native VoIP winmd: `CallLinkInfo`, `CallLinkCreateParams`,
  `CallLinkParams`, `CallLinkNackEvent`, `LinkQueryAckedEvent`, `LinkCreateAckedEvent`,
  `GroupCallReminderEvent` (`AppxManifest.xml`).
- **UNCONFIRMED** the signaling XML vocabulary and the keying of call links (needs capture;
  decryption-failure/rekey methods suggest per-sender encrypted offers).

## 12. Browser integrations

- **CONFIRMED** the package ships two Chrome extensions (`Extensions\`):
  - `CodeVerify` (manifest v3, "Code Verify" 4.0.0): content script `contentWA.js` on
    `*://*.whatsapp.com/*` at `document_start`, background service worker, host permissions for
    `https://*.privacy-auditability.cloudflare.com/`, `https://static.xx.fbcdn.net/`,
    `https://static.whatsapp.net/`, `*://*.whatsapp.com/*`. The desktop side has
    `BrowserExtentionsBridge` with `enableBrowserExtensionAsync`, `removeBrowserExtensionAsync`,
    `getBrowserExtensionsInfoAsync` and validation plumbing: `ChromeCodeVerifyExtension`,
    `Extensions\CodeVerify\Chrome`, `background.js`, `manifest.json`, `contentWA.js`,
    `__VALIDATION__RESULT__FILTER__NONCE__`, `https://web.whatsapp.com/bt_validation_result/`
    (strings in `WhatsApp.Root.dll`). This is the anti-tamper check that the code the web
    client serves is the code Meta published.
  - `Zoom` (manifest v3): `installZoomBrowserExtensionAsync` and drag/copy plumbing
    (`WinRTAdapter.dll`, `WhatsApp.Root.dll`; uses `CoreWebView2.Profile`).
- **UNCONFIRMED** the CodeVerify validation protocol itself (hashing scheme, exchange with
  `privacy-auditability.cloudflare.com`) - not analyzed here yet.

## 13. Deep links and protocol handlers

- **CONFIRMED** deep links (strings in `WhatsApp.Root.dll`, handlers declared in
  `AppxManifest.xml`): `whatsapp://` with `appOpen` (`appOpen?session=`), `chatOpen`
  (`chatOpen?lid=`), `send`, `newchat`, `newcall`, `callActive`. Registered URI schemes:
  `whatsapp`, `whatsapp-smb`, `tel`, `ms-voip-call`, `ms-voip-video`, `im`, `ms-ipmessaging`
  (manifest).
- **CONFIRMED** share target (any file type, `URI`/`Text` formats) and contacts capability
  (manifest).

## Public web client, 2026-12-16

**CONFIRMED (static only).** The signed-out [web application](https://web.whatsapp.com/)
referenced a public script on `static.whatsapp.net` with SHA-256
`d2e0b9b5f3bd0badf60d986807da86c2153dbb8baf7048404d2ddb5597ab4374`.
Two definitions in that file, `WASocketTransport` and `WAWebOpenSocket`, each construct a
WebSocket and set its binary type to `arraybuffer`. REA analyzed the script as inert source
(`ev_73cf894a...`, partial graph). A second REA pass on just these two definitions
(`ev_ef76dfe3...`, two request relations) reduced the scope. The constructor and binary
type assignments were checked against the original script. No application code was run.

**UNCONFIRMED.** Static support for binary WebSocket messages does not identify the protocol
of Desktop stream 3, establish which branches run during linking, or prove that a third-party
device can link. [Meta's description of multiple devices](https://engineering.fb.com/2021/07/14/security/whatsapp-multi-device/)
describes independent connections for companion devices. The documented
[Business Platform](https://developers.facebook.com/documentation/business-messaging/whatsapp/overview)
is for business numbers. Neither reference provides a personal-account client API for open_mess.

## Needs live capture

Everything open_mess will depend on:

1. The host names and purpose of the two native start-up connections, and what determines
   the choice of TCP 5222 or 443 for the long-lived WebView2 connection.
2. The transport on TCP 5222 and the application protocol on each port. The TLS result for
   TCP 443 ("Live results" 5) only establishes the outer transport for that connection.
3. The token dictionary of the binary XMPP writer (section 4).
4. The linking sequence for a new device (`pair-device`, certificates, OTP page flow).
5. smax message framing inside the stream, and the `UnifiedSession` shape.
6. The bridge dispatch schema (`DispatchAdapter`), and its origin check.
7. WNS channel creation parameters and the raw notification payload the web client gets.
8. Media upload (`mmg.whatsapp.net`) request shape and key distribution.
9. VoIP signaling XML vocabulary.

Captures must be redacted per AGENTS.md (no tokens, ids, names, message text) before they are
written anywhere.

## open_mess constraints this layer imposes

- The protocol session lives in the desktop client's own storage; open_mess must never read or
  write it (`%LOCALAPPDATA%\Packages\5319275A.WhatsAppDesktop_...\`, `genericStorage.db`,
  `contactsState.db`, client keys, `db_encryption`).
- Receipt nodes (`receipt`/`read`/`played`/`readreceipts`) exist in this protocol; the WhatsApp
  module must never emit them, enforced the way the Teams module does it (allow-list of writes,
  `modules/teams/src/chat.rs:400`). The host cannot do it: it does not read a module's traffic.
- All inbound message content is untrusted data; the E2EE envelope names (`skmsg`, `pkmsg`)
  confirm content is not readable without the session's own keys - there is no token-extraction
  shortcut here, and none must be built.
- An open_mess module for WhatsApp would talk to WhatsApp's servers with its own linked-device
  session, never by driving the installed app's web view or reading its storage. Whether the
  installed app processes messages natively or in its web view remains open ("Live results"
  2 and 5).

## Live results

Observed on the user's own machine with the user present. Nothing here contains a token, account
id, JID, phone number or message text: items 1 and 2 read only the process and connection tables
of Windows and public DNS. Items 3 and 5 include packet metadata. Server addresses are given
as observed on that day. Items 2 and 3 rely on observations recorded before the original
first-run files were accidentally deleted. The surviving local copies were reconstructed
from the transcript. Item 5 uses the original second-run reports.

1. **Idle snapshot** (2026-12-16, one snapshot of the TCP table, no packets captured).
   - `WhatsApp.Root.exe` (running since 2026-12-13) owned **no** TCP socket at all. One
     `msedgewebview2.exe` child of it held one established connection to port 443, to an address
     that `web.whatsapp.com`, `mmg.whatsapp.net`, `pps.whatsapp.net` and `www.whatsapp.com` all
     resolved to at that moment (one anycast address: only the SNI tells the host).
   - Two readings fit, and the capture run decides between them: the native process keeps no
     socket while the app is idle and reconnects when woken (the "background run" model, section
     8), or the web view still runs the session itself (section 1).
   - Public DNS the same day: `c.whatsapp.net`, `e2.whatsapp.net`, `g.whatsapp.net`,
     `mmg.whatsapp.net`, `mmg-fallback.whatsapp.net`, `pps.whatsapp.net`, `static.whatsapp.net`,
     `web.whatsapp.com`, `www.whatsapp.com`, `call.whatsapp.com` and `wa.me` resolve;
     `static.whatsapp.com` and `media.whatsapp.net` do not.

2. **Long-lived TCP connection held by the web view** (2026-12-16, run `20261216-213026`:
   process and TCP tables polled for 387 s across two cold starts, with packet coverage
   limited to item 3, then a snapshot at 21:53 taken by the live pipeline's own
   test). Times count from the moment `WhatsApp.Root.exe` appears in the process table, which the
   poller can notice up to about 2 s late.
   - Cold start 1 (the app was not running before). Native: TCP 443 to `150.171.109.53` at
     +1.3 s, TCP 443 to `4.207.24.68` at +1.8 s. The web view processes appear at +3.9 s and one
     of them at once owns TCP 443 to the `web.whatsapp.com` address (`185.60.217.53`); at +7.9 s
     another web view process opens two TCP 443 connections to `40.101.112.136`. At +69.9 s the
     native process opens a third connection, TCP 443 to `157.240.224.60` (PTR
     `whatsapp-cdn-shv-01-iev1.fbcdn.net`), closed after 0.4 s. At +91.7 s the server closes the
     first native connection (`CLOSE_WAIT`); at +111.5 s both native connections are gone.
   - From +111.6 s on (send text, send image, download, 120 s in the background, return to the
     window) the native process owns **no** socket. The web view keeps TCP 443 connections: to
     the `web.whatsapp.com` address until +346 s, to `150.171.28.11` from +60 s to +197 s, to
     `40.101.112.136` in pairs that it reopens, and again to the `web.whatsapp.com` address from
     +265 s to +330 s. No connection on port 5222 was seen in this start.
   - Cold start 2 (Quit from the tray, relaunch). Native: `150.171.109.53:443` and
     `4.209.244.239:443`, both within 1 s. The web view at +3.9 s: **TCP 5222** to the
     `web.whatsapp.com` address; at +4.7 s three TCP 443 connections to `40.101.112.193`. The run
     ended 9 s later.
   - Snapshot at 21:53 (about 16 min after start 2): `WhatsApp.Root.exe` owns no socket; the web
     view owns the 5222 connection, exchanging 69 and 71 bytes.
   - Reading: the long-lived connection is the web view's, to the `web.whatsapp.com` address - on
     port 5222 in start 2, on 443 in start 1. The two native 443 connections are a start-up phase
     of about 110 s to addresses without PTR records (`150.171.109.53` at both starts,
     `4.207.24.68` / `4.209.244.239`). The `40.101.112.x` addresses have no PTR record either.
     The first run did not establish the host names or purpose of these connections.

3. **QUIC at start-up** (2026-12-16, the 0.7 s of packets that passed the address filter of
   run `20261216-213026`). The client offered `h3` over QUIC to `web.whatsapp.com` and
   `static.whatsapp.net`. Both connections used TLS 1.3 with `TLS_AES_128_GCM_SHA256`
   (0x1301). The client offered key shares for X25519MLKEM768 (0x11ec) and x25519.
   The summary recorded 152 packets for each host (117 kB and 127 kB respectively).

4. **Public DNS on 2026-12-16.** `web.whatsapp.com`, `static.whatsapp.net`, `mmg.whatsapp.net`,
   `pps.whatsapp.net`, `call.whatsapp.com`, `wa.me` and `www.whatsapp.com` all resolve to
   `185.60.217.53` (PTR `whatsapp-cdn-shv-01-ber1.fbcdn.net`) and
   `2a03:2880:f236:c6:face:b00c:0:167`; `g.whatsapp.net` to `185.60.217.54`;
   `mmg-fallback.whatsapp.net` to `57.144.111.32` and `2a03:2880:f257:c3:face:b00c:0:167`;
   `graph.facebook.com` to `185.60.217.20`; `static.xx.fbcdn.net` to `185.60.217.28`.
   `c.whatsapp.net` and `e1`-`e7.whatsapp.net` resolve to four other addresses
   (`15.197.210.208`, `3.33.252.61`, `15.197.206.217`, `3.33.221.48`) of a shared anycast
   accelerator (owner **UNCONFIRMED**); `w1`-`w8.web.whatsapp.com` do not resolve. The client
   showed no TCP connection to those four addresses in the watcher data.

5. **Cold start with packet metadata** (2026-12-16, run `20261216-215920`). Times below
   use the first packet as zero. The packet summary spans 357.5 s and retains eight TCP
   and eight QUIC streams. The process watcher ran for 358.9 s and recorded ten TCP
   connections, all on port 443.
   - Stream 3: WebView2, TCP 443, SNI `web.whatsapp.com`. The SYN, ClientHello and
     ServerHello were observed. TLS 1.3 selected `TLS_AES_128_GCM_SHA256` (0x1301).
     The only ALPN offer was `http/1.1`. The 148 packets span +22.1 to +344.2 s, across
     the text, image, download and idle markers. No FIN or RST was observed. The watcher
     still listed the socket as established at the end. The last packet time does not
     establish a close time.
   - The native process opened TCP 443 to `150.171.109.53` and `4.209.244.239` at +21.4
     and +21.7 s. Both disappeared by +131.4 s, partway through the text step (+72.4 to
     +227.2 s). Neither appears in the retained packet streams. Their SNI and transport
     remain unknown. All eight retained TCP streams belong to WebView2.
   - Two shorter WebView2 connections to the same address as stream 3 used distinct SNI
     names: `dit.whatsapp.net` at +224.2 s and `webtp.whatsapp.net` at +257.7 s. The latter
     began during the download step. Timing alone cannot identify the contents of either
     connection or assign individual messages to stream 3.
   - The QUIC streams offered `h3` for `web.whatsapp.com`, `static.whatsapp.net` and
     `www.whatsapp.com`. The summary matched UDP by local port and lists no process name
     for those streams. No TCP 5222 connection was observed in this run.
