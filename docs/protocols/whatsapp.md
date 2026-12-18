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

## Web client linking and login, 2026-12-17

How the public web client links itself as a device with a QR code and logs in afterwards.
This is what an open_mess module implements; nothing here was taken from a signed-in session.

**Evidence.** REA capture `ev_d6beb744d42ae09920d20286e714759883a9bd86215238f5132a80f60e878e35`
of the signed-out page `https://web.whatsapp.com/` in a headless browser with a temporary
profile: script response bodies only (no WebSocket frames, DOM, screenshot or storage), and
nothing was executed afterwards. Client build `client_revision` 1059559109, wire version
`2.3000.1059559109`. The scripts were split on the bundle's own `__d("<module>", ...)`
boundaries; module and function names below are the bundle's. No QR value, key, ref or id
was recorded.

Markers in this section: **CONFIRMED** = read in the client code of this build.
**CONFIRMED (client side)** = the client handles it; that the server does it, or tolerates a
client that differs, is not shown by static analysis. **UNCONFIRMED** = open, to be measured
in the first live test.

Everything build-bound (client revision, token tables, dictionary version, root key) must be
taken from one and the same build.

### Transport

- **CONFIRMED** URLs `wss://web.whatsapp.com/ws/chat` and `wss://web.whatsapp.com:5222/ws/chat`
  (`WAWebOpenSocket`). The client opens both at once, keeps the first that opens and closes
  the other (`openWebSocketsConcurrently`). This explains 443 in one start and 5222 in another
  ("Live results" 2 and 5).
- **CONFIRMED** no subprotocol, `binaryType = "arraybuffer"`. An optional query
  `?ED=<base64url>` carries stored edge routing info; a new device has none.
- **CONFIRMED live** ("Live results" 6) the upgrade is accepted with
  `Origin: https://web.whatsapp.com` and no browser `User-Agent`. Whether `Origin` itself is
  required was not tried.
- **CONFIRMED** connection header, sent once before the first frame in the same WebSocket
  message: `57 41 06 03` (`"WA"`, protocol 6, dictionary version 3; `WAWebOpenChatSocket`,
  `WAWapDict.DICT_VERSION`). With stored routing info it is preceded by `"ED" 00 01`, a
  3-byte big-endian length and the routing bytes.
- **CONFIRMED** framing: a 3-byte big-endian length, then the payload (`WAFrameSocket`).
  Frames are not aligned with WebSocket messages on receive: the reader appends every
  message to one buffer and takes complete frames from it. On send the client writes one
  frame per WebSocket message.
- **CONFIRMED** keepalive is an application ping, `<iq id type="get" xmlns="w:p"
  to="s.whatsapp.net"/>`, sent when nothing is pending after `15 s * (1 + random[0,1))`
  (`WAComms.maybeScheduleHealthCheck`). After any request the socket counts as dead when
  nothing arrives within 20 s. The server may ping too: an `iq` with `xmlns="urn:xmpp:ping"`
  is answered with `<iq type="result" to=<from>/>` (`WAWebHandleStanzaCommon.handleIq`).
- **CONFIRMED** reconnect backoff: Fibonacci from 1 s to 900 s with 10% jitter
  (`WAWebCommsConfigBase`).

### Handshake

- **CONFIRMED** Noise names (`WAWebOpenChatSocket`): `Noise_XX_25519_AESGCM_SHA256` (full
  handshake, the one a new device uses), `Noise_IK_25519_AESGCM_SHA256` (resume, only with a
  stored server static key) and `Noise_XXfallback_25519_AESGCM_SHA256`. XX and IK are padded
  with four NUL bytes to 32 bytes.
- **CONFIRMED** symmetric state (`WANoiseHandshake`): `h` = the name when it is 32 bytes,
  else its SHA-256; `ck = h`; then `h = SHA256(h || 57 41 06 03)`. `authenticate(x)`:
  `h = SHA256(h || x)`. `mixIntoKey(dh)`: counter 0, `HKDF-SHA256(salt = ck, ikm = dh, no
  info, 64 bytes)`, first half the new `ck`, second half the AES key. Encryption is
  AES-256-GCM with a 12-byte IV of 8 zero bytes and the 32-bit big-endian counter, `h` as
  associated data, a 16-byte tag, then `h = SHA256(h || ciphertext)`. `finish()`:
  `HKDF(salt = ck, empty ikm, 64 bytes)`, first half the client's write key, second half its
  read key.
- **CONFIRMED** after the handshake (`WANoiseSocket`): AES-256-GCM per frame, a counter per
  direction from 0, the same IV layout, no associated data.
- **CONFIRMED** messages are protobuf `HandshakeMessage` (`WAWebProtobufsWa6.pb`):
  `clientHello = 2`, `serverHello = 3`, `clientFinish = 4`; hello messages have
  `ephemeral = 1`, `static = 2`, `payload = 3`, `ClientFinish` has `static = 1`,
  `payload = 2`. Post-quantum fields exist and are not set by this build.
- **CONFIRMED** XX sequence: client `ephemeral`; server `ephemeral`, encrypted `static`,
  encrypted `payload` (the certificate chain), with the key mixes `ee` then `es`; client
  encrypted `static`, mix `se`, encrypted `payload` (the `ClientPayload`). Keys are X25519,
  32 raw bytes. The client's handshake timeout is 30 s.
- **CONFIRMED** certificate check (`WAVerifyChainCertificateWA6`): payload `CertChain{leaf =
  1, intermediate = 2}`, each `{details = 1, signature = 2}`, details `{serial = 1,
  issuerSerial = 2, key = 3, notBefore = 4, notAfter = 5}`. In order: both present with
  64-byte signatures; the intermediate's issuer serial is 0; its signature over the raw
  `details` verifies under the root key built into the module ("Wire constants"); the
  leaf's issuer serial
  equals the intermediate's serial; the leaf's signature verifies under the intermediate's
  key; the leaf's key equals the decrypted server static key. The validity dates are parsed
  and not compared with the clock.
- **CONFIRMED** the client payload travels inside the handshake, registration or login
  chosen per connection (`isRegistered ? getClientPayloadForLogin :
  getClientPayloadForRegistration`). A connection's identity is fixed at handshake time.
- **CONFIRMED** `ClientPayload` of a new device: `passive = 3` false, `pull = 33` false,
  `connectType = 12`, `connectReason = 13`, `userAgent = 5` (`platform` WEB 14,
  `appVersion {2, 3000, <revision>}`, `releaseChannel` RELEASE, device and locale fields
  from the browser), `webInfo = 6 {webSubPlatform}` WEB_BROWSER, and `devicePairingData =
  19`: `eRegid = 1` (4 bytes big-endian), `eKeytype = 2` (`05`), `eIdent = 3`, `eSkeyId = 4`
  (3 bytes big-endian), `eSkeyVal = 5`, `eSkeySig = 6`, `buildHash = 7` (MD5 of the version
  string), `deviceProps = 8` (serialized `DeviceProps`: `os`, `version`, `platformType`,
  `requireFullSync`, `historySyncConfig`).
- **CONFIRMED** a registered device sends instead: `username = 1` (the numeric user part),
  `device = 18`, `lc = 24` (login counter), `connectAttemptCount = 16`, `pushName = 7` when
  known, `passive`, `pull = true`; for a LID login also `product = 20` WHATSAPP_LID, with a
  fallback to the phone-number identity when the server refuses it.
- **CONFIRMED live** ("Live results" 6) the server accepts the module's `userAgent` and
  `DeviceProps`, and the phone lists the device under the name in `DeviceProps.os`.
  **UNCONFIRMED** whether it refuses a revision that is not current (the
  client has a `client_expiration` notice and a 5xx stream error path).

### Node encoding

- **CONFIRMED** codec `WAWap`, tables `WAWapDict`: 235 single-byte tokens and four secondary
  dictionaries of 256 strings each.
- **CONFIRMED** a decrypted frame is a flag byte and a node. `flag & 0x02` on receive means
  the rest is compressed (`fflate.decompressSync`, which accepts gzip, zlib and raw deflate). The
  client never compresses what it sends. **UNCONFIRMED** which format the server uses.
- **CONFIRMED** a node is a list header (`248` with a 1-byte size or `249` with a 2-byte
  size, size = `1 + 2 * attributes + (content ? 1 : 0)`), the tag, attribute pairs, then the
  content: a list of nodes, bytes, or a string or JID value.
- **CONFIRMED** value tags: `0` empty; `1..235` a single-byte token; `236..239` dictionary
  0..3 and an index byte; `245` interop JID; `246` FB JID; `247` AD JID (domain type, device,
  user); `250` JID pair; `251` HEX_8 and `255` NIBBLE_8 packed strings (length byte with the
  high bit for an odd length; alphabets `0-9 - .` and `0-9 A-F`); `252`, `253`, `254` bytes
  with an 8, 20 or 32-bit length. Short strings that fit a packed alphabet are packed on
  send. Stanza ids are `<random>.<random>-<counter>`.
- The client's decoder trusts sizes and lengths. An open_mess decoder must cap depth, child
  count and total size.

### Pairing

- **CONFIRMED** created locally before anything is shown (`WAWebRegistration`): a Noise
  static key pair, a registration id (random 1..16380), an identity key pair, and one signed
  pre-key signed with the identity key.
- **CONFIRMED** the server starts pairing with `<iq type="set" xmlns="md"><pair-device>` and
  exactly six `<ref>` children (`WASmaxMdSetToCompanionRPC`). The client answers `<iq
  type="result" id=<same>/>` and generates a fresh ADV secret of 32 random bytes
  (`WAWebAdvSignatureApi.generateADVSecretKey`).
- **CONFIRMED** QR text (`WAWebLinkDeviceQrcode.react`): `ref , base64(Noise static public)
  , base64(identity public) , base64(ADV secret) , platform digit`, comma-separated,
  standard base64 with padding. Platform digits (`DEVICE_PLATFORM`): 0 unknown, 1 Chrome,
  2 Edge, 3 Firefox, 4 IE, 5 Opera, 6 Safari, 7 Electron, 8 UWP, 9 other web client. Length:
  137 characters plus the ref. **UNCONFIRMED** the ref's length.
- **CONFIRMED** rotation (`WAWebHandlePairDevice`): the first ref is shown for 60 s, the
  other five for 20 s each, then nothing. Only the ref changes. A refresh opens a new
  connection, which brings a new `pair-device` and a new ADV secret.
- **CONFIRMED (client side)** after the scan (`WASmaxMdSetRegRPC`): `<iq type="set"
  xmlns="md"><pair-success>` with `<device-identity>` (1..500 bytes), `<device lid [jid]>`,
  `<platform name>`, `<jurisdiction>`, and optional `<biz>`, `<client-props>`,
  `<encryption-metadata>`, `<companion_recovery_server_token>`. Field by field: "Wire
  constants".
- **CONFIRMED** what the client checks and signs (`WAWebHandlePairSuccess`,
  `WAWebAdvSignatureApi`):
  1. `device-identity` is `ADVSignedDeviceIdentityHMAC{details = 1, hmac = 2, accountType =
     3}`; `HMAC-SHA256(ADV secret, details)` must equal `hmac` (for a hosted account the
     input is `06 05 || details`).
  2. `details` is `ADVSignedDeviceIdentity{details = 1, accountSignatureKey = 2,
     accountSignature = 3, deviceSignature = 4}`; the account signature must verify under
     the account key over `06 00 || details || identity public`.
  3. The device signature is made with the device's identity key over `06 01 || details ||
     identity public || account key`.
  4. `keyIndex` comes from the inner `ADVDeviceIdentity{rawId = 1, timestamp = 2, keyIndex =
     3, accountType = 4, deviceType = 5}`.
  5. `client-props.isChatDbLidMigrated` must be true, or the client logs out.
- **CONFIRMED** the answer: `<iq type="result" id=<same>><pair-device-sign><device-identity
  key-index=<keyIndex>>` with the signed identity without the account key. On a failed check:
  `<iq type="error"><error text="not-authorized" code="401"/></iq>`.
- **CONFIRMED** the device's own ids come from `pair-success`: `device@lid` (required) and
  `device@jid` (optional). No display name is in it.
- **CONFIRMED** the signature scheme (`WASignalSignatures`): signing derives the Ed25519
  public key from the X25519 private scalar, mixes 64 random bytes in, and stores the public
  key's sign bit in bit 7 of the signature's last byte; verifying converts the Montgomery
  public key to Edwards form, restores the sign bit, refuses signatures with bits `0x60` of
  the last byte set, and runs an Ed25519 verification.

### After pair-success

- **CONFIRMED** the pairing connection never becomes a session: the login payload is only
  ever sent in the `ClientFinish` of a new handshake.
- **CONFIRMED (client side)** the client sends `pair-device-sign` and waits on the same
  socket for `stream:error code=515`. Its handler (`WAWebHandleStreamError`) then stops the
  connection, marks the device registered, clears the ADV secret and starts a new connection
  with the login payload. The client has no timer that reconnects when 515 never comes.
  Code 516 means "log out and start over".
- **CONFIRMED live** ("Live results" 6) in one pairing the server sent `stream:error` 515
  653 ms after `pair-device-sign`, and the login that followed was accepted. **UNCONFIRMED**
  that it always does.

### State and traffic around the first login

- **CONFIRMED** the minimum a client keeps to log in again without a QR: the Noise static
  key pair, the identity key pair, the registration id, the signed pre-key with its id and
  signature, the signed device identity, the primary's account key, and its own device JIDs
  (LID form, and phone-number form when given). About 1 KB. The ADV secret is deleted at
  login and must not be kept.
- **CONFIRMED** the official client sends these by itself around the first login; whether
  the server requires any of them from a linked device is **UNCONFIRMED**:
  - the login payload with `passive = true` while start-up tasks are pending, `pull = true`,
  - a pre-key upload (`iq xmlns="encrypt"`, 812 one-time pre-keys),
  - `<iq xmlns="passive" type="set"><active/>` when the start-up tasks end or after 60 s,
  - AB-props and media connection queries, app-state sync for the critical collections,
  - `<ack>` for server notifications, receipts and messages,
  - delivery, history-sync and retry receipts for incoming messages,
  - `<presence>` with the push name when app state delivers it, and `<presence
    type="available"|"unavailable">` when the UI becomes active or inactive,
  - read and played receipts only from UI actions.
- **CONFIRMED** neither presence nor a read or played receipt is part of logging in.
- **CONFIRMED** on a successful login the server sends `<success>`; the client reads its
  `t`, `lid`, `display_name`, `companion_enc_static`, `abprops` and `group_abprops`
  attributes and builds no reply to it (`WAWebHandleSuccess`).
- **CONFIRMED (client side)** the offline backlog is announced with `<ib><offline_preview>`,
  the client pulls it with `<ib><offline_batch count=N/>`, and `<ib><offline count=N/>` ends
  it. **UNCONFIRMED** whether nothing is delivered to a client that stays passive and never
  pulls, and what `pull` in the login payload means to the server.
- **CONFIRMED** what the web client puts in `DeviceProps` (`WAWebClientPayload`): `os` and
  `version` parsed from the browser's user agent, `platformType` from the browser name,
  `requireFullSync = false`, and a `historySyncConfig` with `storageQuotaMb` from the
  browser's storage estimate, `inlineInitialPayloadInE2EeMsg = true`,
  `thumbnailSyncDaysLimit = 60` and about ten `support*` flags set; the day, size, recent
  and per-chat limits are unset. Its `userAgent` is constants (`WEB`, device `Desktop`, OS
  version `0.1`, `mcc` and `mnc` `000`) plus locale and device type.
- **CONFIRMED** no field declines history, and the client has no path that skips it: it logs
  itself out after 3 minutes without the initial history, a rule of the client only.
  **UNCONFIRMED** whether the phone honours zero limits or sends a first chunk anyway.

### Logging out and being removed

- **CONFIRMED** the client removes itself with (`WAWebUnpairDeviceJob`) `<iq
  to="s.whatsapp.net" type="set" id xmlns="md"><remove-companion-device jid=<own device JID>
  reason="user_initiated"/></iq>`. The JID is the device's own AD JID, LID form preferred,
  phone-number form as the fallback. The client waits for the `iq` answer with a 3 s
  timeout, closes the socket itself, and wipes its local state whether the answer came, was
  an error, or timed out; it does not retry later. **UNCONFIRMED** whether the server checks
  `reason`.
- **CONFIRMED (client side)** `<failure reason>` at login (`WAWebHandleFailure`): 401 and
  406 wipe and log out; 403 wipes (account locked); 402 is a temporary ban, no wipe; 405
  and 409 force a client update, no wipe; 503 is service unavailable; 400, 500 and 501 are
  only logged. On 400, 401 or 403 after a LID login, a client that also holds the
  phone-number JID retries once with the phone-number identity.
- **CONFIRMED (client side)** `stream:error` (`WAWebHandleStreamError`): `conflict
  type="device_removed"`, and any conflict type other than `replaced`, wipes and logs out;
  `conflict type="replaced"` stops the connection and keeps the credentials; 515 restarts
  as a login; 516 logs out locally and restarts; other 5xx codes, `ack`,
  `xml-not-well-formed` and unknown errors only close the socket.
- **UNCONFIRMED** whether a device removed on the phone sees failure 401 or
  `device_removed`.
- **CONFIRMED** linking by a phone-number code (`WAWebAltDeviceLinking*`) and a passkey
  family (`WAWebShortcakeLinking*`) also exist and end in the same `pair-success` handling.
  Not analysed.

### Wire constants

Exact values of the same build, for the code to depend on. All **CONFIRMED** in the module
named. The token tables themselves are in `modules/whatsapp/src/tokens.rs`, generated from
`WAWapDict` (235 single-byte tokens, 4 x 256 dictionary tokens, `DICT_VERSION = 3`).

**Node codec tags** (`WAWap`). Integers are big-endian.

| Tag | Value | Layout |
| --- | --- | --- |
| LIST_EMPTY | 0 | null value, or the absent user of a JID pair |
| token | 1..235 | byte `n` is single-byte token `n - 1` |
| DICTIONARY_0..3 | 236..239 | then one index byte |
| - | 240..244 | invalid |
| INTEROP_JID | 245 | user string, uint16 device, uint16 integrator, server string |
| FB_JID | 246 | user string, uint16 device, server string |
| AD_JID | 247 | domain-type byte, device byte, user string |
| LIST_8, LIST_16 | 248, 249 | 1-byte or 2-byte size |
| JID_PAIR | 250 | user (a string, or byte 0), server string |
| HEX_8 | 251 | packed, alphabet `0123456789ABCDEF` |
| BINARY_8, _20, _32 | 252, 253, 254 | 1-byte, 3-byte (low 20 bits) or 4-byte length |
| NIBBLE_8 | 255 | packed, alphabet `0123456789-.` (the client decodes nibbles 12..15 to U+FFFD) |

- Frame flag byte: the client tests `flag & 0x02` for "compressed" and always sends 0.
- A node's list size counts the tag, two per attribute, and one for content; size 0 is an
  error. Attributes go out in the order the client's code lists them (below). A size of
  65536 or more has no list tag: the client writes such a node with no header at all, so an
  encoder must refuse it.
- Decoding: the tag and attribute keys must be strings; an attribute value may be any value.
  Content is a node list or bytes: a token, a packed string or a JID in the content position
  becomes the UTF-8 bytes of its string form.
- String forms of the other JIDs (`WapJid.toString`): FB `user:device@msgr`, interop
  `integrator-user:device@interop`; a JID pair without a user is just `server`.
- Token numbers of the strings the login uses, as the byte on the wire (`n`), or `tag:index`
  for a dictionary token: `s.whatsapp.net` 3, `type` 4, `from` 6, `id` 8, `jid` 12, `to` 17,
  `message` 19, `result` 20, `xmlns` 22, `iq` 25, `t` 26, `ack` 27, `get` 41,
  `urn:xmpp:ping` 43, `text` 56, `device` 59, `location` 61, `display_name` 72, `platform`
  74, `abprops` 75, `success` 76, `key-index` 80, `version` 84, `w:p` 87, `set` 90, `code`
  112, `lid` 118, `name` 137, `401` 141, `stream:error` 157, `error` 168, `not-authorized`
  209, `url` 210, `device-identity` 230, `conflict` 236:14, `replaced` 236:17, `reason`
  236:46, `companion_enc_static` 236:230, `ref` 237:80, `pair-device` 237:238, `failure`
  238:60, `biz` 238:84. Not tokens: `md`, `pair-success`, `pair-device-sign`, `client-props`,
  `jurisdiction`, `iso`, `cc`, `beta`, `encryption-metadata`,
  `companion_recovery_server_token`, `remove-companion-device`, `user_initiated`,
  `device_removed`, `group_abprops`, `xml-not-well-formed`.
- String encoding, in order: `""` is `FC 00`; a single-byte token; a dictionary token
  (dictionary 0 first); under 128 bytes, NIBBLE_8 when all characters are `0-9 . -`, else
  HEX_8 when all are `0-9 A-F`; else BINARY by length. Packed form: one byte `ceil(len / 2)`
  with `0x80` for an odd length, two characters per byte, high nibble first, an odd tail
  padded with nibble 15. `-` is 10 and `.` is 11.
- Text content is always sent as bytes (BINARY), never as a token or packed string. Integer
  attributes are decimal strings.
- Stanza ids: `<uint16>.<uint16>-<counter from 1>`, two random numbers chosen once.
- AD JID domain types (`WAWapJid.DomainType`): 0 `s.whatsapp.net`, 1 `lid`, 128 `hosted`,
  129 `hosted.lid`; a decoder also takes any even byte with bit 7 set as hosted. String
  form `user:device@server`, or `user@server` for device 0. There is no agent byte.
- `to="s.whatsapp.net"` is a JID pair without a user, bytes `FA 00 03`, not a bare token.
- The device's own JID in a stanza is always the AD form (`WAWebCommsWapMd.DEVICE_JID`):
  `F7 01 <device> <user>` for the LID, `F7 00 <device> <user>` for the phone number.
- Device ids have at most two digits and a LID user at most 15 (`WAJids`).

**Protobuf** (`WAWebProtobufsWa6.pb`, `WACert.pb`, `WAWebProtobufsAdv.pb`,
`WAWebProtobufsCompanionReg.pb`). `v` varint, `b` bytes, `s` string, `m` message. The
client's encoder writes fields in ascending number and writes every value that is set,
`false`, `0` and `""` included; its decoder tells an absent field from a zero.

| Message | Fields |
| --- | --- |
| `HandshakeMessage` | `clientHello` 2 m, `serverHello` 3 m, `clientFinish` 4 m |
| `ClientHello`, `ServerHello` | `ephemeral` 1 b, `static` 2 b, `payload` 3 b |
| `ClientFinish` | `static` 1 b, `payload` 2 b |
| `CertChain` | `leaf` 1 m, `intermediate` 2 m |
| `CertChain.NoiseCertificate` | `details` 1 b, `signature` 2 b |
| its `Details` | `serial` 1 v, `issuerSerial` 2 v, `key` 3 b, `notBefore` 4 v, `notAfter` 5 v |
| `ClientPayload` | `username` 1 v, `passive` 3 v, `userAgent` 5 m, `webInfo` 6 m, `pushName` 7 s, `connectType` 12 v, `connectReason` 13 v, `connectAttemptCount` 16 v, `device` 18 v, `devicePairingData` 19 m, `product` 20 v, `lc` 24 v, `pull` 33 v, `lidDbMigrated` 41 v (never set by this build) |
| `UserAgent` | `platform` 1 v, `appVersion` 2 m, `mcc` 3 s, `mnc` 4 s, `osVersion` 5 s, `manufacturer` 6 s, `device` 7 s, `osBuildNumber` 8 s, `releaseChannel` 10 v, `localeLanguageIso6391` 11 s, `localeCountryIso31661Alpha2` 12 s, `deviceType` 15 v |
| `AppVersion` (both) | `primary` 1 v, `secondary` 2 v, `tertiary` 3 v, `quaternary` 4 v, `quinary` 5 v |
| `WebInfo` | `webSubPlatform` 4 v |
| `DevicePairingRegistrationData` | `eRegid` 1 b, `eKeytype` 2 b, `eIdent` 3 b, `eSkeyId` 4 b, `eSkeyVal` 5 b, `eSkeySig` 6 b, `buildHash` 7 b, `deviceProps` 8 b |
| `DeviceProps` | `os` 1 s, `version` 2 m, `platformType` 3 v, `requireFullSync` 4 v, `historySyncConfig` 5 m, `deviceName` 6 s |
| `HistorySyncConfig` | `fullSyncDaysLimit` 1 v, `fullSyncSizeMbLimit` 2 v, `storageQuotaMb` 3 v, `inlineInitialPayloadInE2EeMsg` 4 v, `recentSyncDaysLimit` 5 v, `support*` flags 6..15, 17, 21, 22, 24..26, 28, 29 v, `onDemandReady` 16 v, `completeOnDemandReady` 18 v, `thumbnailSyncDaysLimit` 19 v, `initialSyncMaxMessagesPerChat` 20 v, `supportedBotChannelFbids` 23 repeated s |
| `ADVSignedDeviceIdentityHMAC` | `details` 1 b, `hmac` 2 b, `accountType` 3 v |
| `ADVSignedDeviceIdentity` | `details` 1 b, `accountSignatureKey` 2 b, `accountSignature` 3 b, `deviceSignature` 4 b |
| `ADVDeviceIdentity` | `rawId` 1 v, `timestamp` 2 v, `keyIndex` 3 v, `accountType` 4 v, `deviceType` 5 v |
| `ClientPairingProps` | `isChatDbLidMigrated` 1 v (others 2..8, 10 unused here) |

| Enum | Values used |
| --- | --- |
| `UserAgent.Platform` | `WEB` 14 |
| `UserAgent.ReleaseChannel` | `RELEASE` 0, `BETA` 1, `ALPHA` 2, `DEBUG` 3 |
| `UserAgent.DeviceType` | `PHONE` 0, `TABLET` 1, `DESKTOP` 2 |
| `ConnectType` | `WIFI_UNKNOWN` 1 |
| `ConnectReason` | `USER_ACTIVATED` 1 |
| `WebInfo.WebSubPlatform` | `WEB_BROWSER` 0 |
| `Product` | `WHATSAPP` 0, `WHATSAPP_LID` 4 |
| `DeviceProps.PlatformType` | `UNKNOWN` 0, `CHROME` 1, `FIREFOX` 2, `IE` 3, `OPERA` 4, `SAFARI` 5, `EDGE` 6, `DESKTOP` 7, `UWP` 21 |
| `ADVEncryptionType` (account and device type) | `E2EE` 0, `HOSTED` 1, `NON_E2EE` 2 |

**Handshake transcript** (`WANoiseHandshake`, `WAWebOpenChatSocket`), the calls in order,
`e`/`s` the ephemeral and static keys, `c` the client and `s` the server:

1. `h = name || 00 00 00 00` (32 bytes, not hashed), `ck = h`, `h = SHA256(h || 57 41 06 03)`.
2. `ClientHello{ephemeral = e_c}`; `authenticate(e_c)`. Nothing else is mixed in: a generic
   Noise library also hashes the (empty) payload of this message, the client does not.
3. From `ServerHello`: `authenticate(e_s)`; `mixIntoKey(DH(e_c, e_s))`; decrypt `static`
   (counter 0) to `s_s`; `mixIntoKey(DH(e_c, s_s))`; decrypt `payload` (counter 0).
4. `ClientFinish`: encrypt `s_c` under the same key (counter 1); `mixIntoKey(DH(s_c, e_s))`;
   encrypt the payload (counter 0); then `finish()`.

`mixIntoKey` sets the counter to 0, and every encryption or decryption takes the counter and
adds 1. The client's `ClientHello` has only `ephemeral` and its `ClientFinish` only `static`
and `payload`. With the name as the first `h`, the hash, key derivation, IV and split are
those of the Noise specification, so its public test vectors apply to them. Two things here
are taken from that specification and RFC 5116 and were not read in the client itself
(**CONFIRMED live**, "Live results" 6: the handshake and every later frame of a session
decrypt): that the counter goes up by one per
operation (read: its reset and the IV layout), and that an encrypted field is the ciphertext
followed by the 16-byte tag.

**Keys** (`WASignalKeys`, `WAWebCryptoCurve25519`): a private key is 32 random bytes clamped
at generation, `k[0] &= 248`, `k[31] = 64 | (k[31] & 63)`; the public key is X25519 of it
and the base point 9; a shared secret is plain X25519 (no test of an all-zero result was
seen, and the module makes none; not read line by line, **UNCONFIRMED**).

**Certificate root** (`WAVerifyChainCertificateWA6`): serial 0, Curve25519 public key
`142375574d0a587166aae71ebe516437c4a28b73e3695c6ce1f7f9545da8ee6b`. The label `WhatsAppLongTerm1` is not compared
with anything. A certificate must carry `details`, a 64-byte `signature`, and in its details
`serial`, `issuerSerial` and `key` (present with value 0 counts as present). The client's
steps, which the six checks of "Handshake" fold together: (1) `leaf` and `intermediate` are
present; (2) the intermediate is complete; (3) its `issuerSerial` is 0; (4) the root signed
its raw `details`; (5) the leaf is complete and its `issuerSerial` is the intermediate's
`serial`; (6) the intermediate's `key`, which must be 32 bytes, signed the leaf's raw
`details`; (7) the leaf's `key` is the decrypted server static key. Unknown fields are
skipped (a newer certificate format adds some).

**Signature scheme** (`WASignalSignatures`, Ed25519 primitives from `tweetnacl-1.0.3-fast`). Private keys
are clamped X25519 scalars `k`; a "serialized" public key is `05` and the 32 bytes.

- Sign `M` with 64 random bytes `Z`: `A` = the Ed25519 point `k * B` packed, sign bit kept;
  `r = SHA-512(FE || FF x 31 || k || M || Z) mod L`; `R = r * B`;
  `h = SHA-512(R || A || M) mod L`; `S = r + h * k mod L`; the signature is `R || S` with
  bit 7 of its last byte replaced by the sign bit of `A`. `k` is never negated.
- Verify: refuse when the last byte has `0x60` set; clear its bit 7; convert the Montgomery
  `u` to `y = (u - 1) / (u + 1)`, pack it and set its sign bit from the signature's bit 7;
  then an Ed25519 verification that recomputes `R` and compares the bytes. The client's
  verification does not check `S < L` and does not refuse small-order points; a stricter
  verifier accepts every signature this signer makes.
- Verify, the details: bit 255 of `u` is ignored; `u = -1` gives `y = 0` (inferred, not read
  in the client: the library inverts by exponentiation, which maps 0 to 0); a `u` whose `y`
  is no curve point fails; `h = SHA-512(R || A || M) mod L`
  with `A` as packed above (sign bit included), `R' = S * B - h * A`, and the packed `R'`
  must equal the signature's first 32 bytes. The key is 32 bytes and the signature 64.

| Signature | Key | Signed bytes |
| --- | --- | --- |
| intermediate certificate | the root key | its raw `details` |
| leaf certificate | the intermediate's `key` | its raw `details` |
| signed pre-key (`eSkeySig`) | our identity key | `05 \|\| signed pre-key public` |
| ADV account signature (we verify) | `accountSignatureKey` (32 bytes) | `06 00 \|\| details \|\| identity public`; `06 05` when the inner `deviceType` is `HOSTED` |
| ADV device signature (we sign) | our identity key | `06 01 \|\| details \|\| identity public \|\| accountSignatureKey` |

`details` in the ADV rows is `ADVSignedDeviceIdentity.details`, and the identity public key
is the 32 raw bytes. The HMAC of pairing is `HMAC-SHA256(ADV secret, HMAC.details)`; the
client prefixes `06 05` only when `accountType` is `HOSTED` and the primary is the business
app (`WAWebBizCoexGatingUtils`). The
other prefixes of `WAWebAdvSignatureConstants` are `06 02` (key index list) and `06 06`
(hosted device signature); the web client signs with `06 01` for a hosted device too.

Order and requirements in the client (`WAWebHandlePairSuccess`): the outer `details` and
`hmac` must be present, then the HMAC; `accountSignatureKey` must be 32 bytes and
`accountSignature` 64, then the account signature; then the device signature; the inner
`keyIndex` must be present. The answer is re-encoded as `details` 1, `accountSignature` 3,
`deviceSignature` 4. Only a wrong HMAC and a wrong account signature are answered with the
error `iq`; a missing field or a bad length ends the pairing with no answer. The client keeps
the account key (as the primary's identity, `05 || key`) and the signed identity.
**UNCONFIRMED** how a client without the bundle's gate tells that the primary is the
business app (which `platform@name` values mean it).

**Registration fields** (`WAWebClientPayload`): `eRegid` = the registration id (1..16380)
as 4 bytes big-endian; `eKeytype` = `05`; `eIdent` and `eSkeyVal` = 32 raw bytes; `eSkeyId`
= 3 bytes big-endian, the first id is 1; `eSkeySig` = 64 bytes; `buildHash` = the 16 bytes
of `MD5("2.3000.<revision>")`; `deviceProps` = the serialized `DeviceProps`. The web
client's `userAgent` also carries `manufacturer = ""` and, without a UI region, an empty
country, both as present fields. In full (`getWebUserAgent`): `platform` WEB, `appVersion`
`{primary 2, secondary 3000, tertiary <revision>}`, `mcc` and `mnc` "000", `osVersion` "0.1",
`manufacturer` "", `device` "Desktop", `osBuildNumber` "0.1", `releaseChannel` RELEASE,
`localeLanguageIso6391` the UI language, the country, `deviceType` DESKTOP. Around it the
registration payload has `passive` and `pull` false, both written, `webInfo
{webSubPlatform}`, `connectType` WIFI_UNKNOWN and `connectReason` USER_ACTIVATED, and no
`username`, `device` or `lc`. The registration id is drawn as `random below 16380, plus 1`.
`DeviceProps.version` is left out when the client has no numeric OS version, and
`requireFullSync = false` is written.

**Login payload** (`getClientPayloadForLogin`): the same common part with `passive` and
`pull` from the caller, plus `username`, `device`, `product` (below), `lc` (the login
counter: 0 at the first login, plus 1 for each opened stream, back to 0 at 2^31 - 1),
`connectAttemptCount` (counts from 0 per page, raised at the same moment), and `pushName`
only when one is known and not empty.

**Login identity** (`WAWebChatdLoginIdentity`): `username` = the user digits of the device
JID as an integer, `device` = its device id (0 when none); a LID login adds `product =
WHATSAPP_LID`, a phone-number login has no `product`. The client logs in by LID when it has
no phone-number JID or a gate says so (a gk, true in this capture, before the first AB-props
sync; AB prop `prefer_lid_for_chatd_login`, default off, after it).

**Stanzas**, attributes in wire order (`S` = the pair JID `s.whatsapp.net`):

| Stanza | Shape |
| --- | --- |
| result for `pair-device` | `<iq id to=<from> type="result"/>` |
| `pair-device-sign` | `<iq id to=S type="result"><pair-device-sign><device-identity key-index="<decimal>">bytes</device-identity></pair-device-sign></iq>` |
| pairing error | `<iq id to=S type="error"><error text="not-authorized" code="401"/></iq>` |
| client ping | `<iq id type="get" xmlns="w:p" to=S/>`; the answer has `type="result"`, the same `id`, and `t` |
| answer to a server ping | `<iq type="result" to=<from>/>`, without `id` |
| unpair | `<iq to=S type="set" id xmlns="md"><remove-companion-device jid=<own AD JID> reason="user_initiated"/></iq>` |

Inbound (client side): `pair-device` needs `from` = `s.whatsapp.net`, `xmlns="md"`, `id`,
`type="set"` and six `ref`. `pair-success` reads `device-identity` (1..500 bytes), `device`
(`lid`, optional `jid`, optional `beta`), `platform@name`, `jurisdiction` (`iso`, `cc`),
and optionally `biz@name`, `client-props`, `encryption-metadata` (`version="1"`,
`algorithm="aes-256-gcm"`, children `encrypted_key`, `nonce`, `encrypted_data`, `auth_tag`)
and `companion_recovery_server_token`. The `isChatDbLidMigrated` rule applies only when
`client-props` is present. `<failure>` needs `reason` (400..599) and `location`.
`<stream:error>` is read as: a `conflict` child with `type`, else a `code` attribute, else
an `ack` child, else an `xml-not-well-formed` child.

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

6. **First linked-device session of the open_mess module** (2026-12-18, the owner's personal
   account, the owner present; module build of client revision `2.3000.1059559109`). Recorded
   from the module's log, which carries fixed texts, codes, counts and times only.
   - The WebSocket upgrade to `wss://web.whatsapp.com/ws/chat` with the `Origin` header alone
     was accepted. The `ServerHello` frame was 347 bytes; the certificate chain verified under
     the pinned root, and the handshake finished with message 1 hashing only the ephemeral
     key.
   - `pair-device` with six refs arrived 418 ms after the socket opened. `pair-success` came
     22 s after the first code was shown (the scan). The server answered `pair-device-sign`
     with `stream:error` 515 after 653 ms. The login with the new keys was accepted, and so was
     every later login by LID; no phone-number retry was needed.
   - The phone lists the device under the `DeviceProps.os` value.
   - A session that stays passive, uploads no pre-keys and acknowledges nothing: over 37
     minutes the connection ended ten times without a `stream:error` or a `failure`, after
     48 s to 5.3 min each, and every new login was accepted at once. On each connection the
     server sent two `ib` stanzas and no `message`, `receipt`, `notification`, `call`,
     `presence` or `chatstate` at all: the phone's history never reached the device. What ends
     the connections (the server, or a ping without an answer) was not logged in that build.
   - No inbound frame was compressed in that time, so the format the server uses is still
     unobserved.
   - After the daemon was killed and started again the stored device logged in within a
     second.
   - Sign-out and removal from the phone were not run: the owner keeps the device linked for
     the next milestone.
