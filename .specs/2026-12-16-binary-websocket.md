# Binary WebSockets for a synchronous component call

## Goal and scope

Deliver one binary message at a time to a component, including during a QR prompt. Prove it
with a synthetic peer and test-echo. No platform login, external peer, real QR, account data,
new UI control or permission change belongs to this increment.

The public WhatsApp web code contains two binary-capable WebSocket constructors
(`docs/protocols/whatsapp.md`, Public web client, on the separate documentation branch
`docs/whatsapp-protocol` at commit `0c85651`). This motivates the capability. No inference
about the official Desktop session or acceptance of an independent client is needed here.
The host contract is independently testable. Wiring a provider requires a separate spec.

## Current behavior

In `wit/module.wit`, websocket.send and events.on-ws-message take strings. In
`crates/open-mess-host/src/ws.rs` the text worker skips binary messages. In
`crates/open-mess-host/src/actor.rs`, Actor::serve awaits the current request before
delivering events. A guest waiting inside sign-in for its own on-ws-message would wait
forever or hit the deadline. show-qr pauses the normal deadline with a separate bounded
budget. The existing HTTP polling path checks HostState::code_abandoned.

## Contract and files

1. Extend only the imported websocket interface of open-mess:module@0.1.0 in
   `wit/module.wit`. Add open-binary(url: string, headers: list<tuple<string,string>>)
   returning result<u32,http-error>, send-binary(conn: u32, data: list<u8>) returning
   result<_,http-error> and receive-binary(conn: u32, wait-ms: u32) returning
   result<option<list<u8>>,http-error>. Keep all existing signatures and guest exports.
   Existing text components must still load without recompilation. An older host cannot
   run a new component that imports the new functions. Ship no such production component
   in this increment.
2. In `crates/open-mess-host/src/ws.rs` use the existing connect path and handle namespace.
   Share the four-socket limit across both modes. Keep the text worker and events unchanged.
   Binary connections are pull-only. Keep their WebSocketStream in the instance, with no
   guest event or extra queue. Only the guest drives I/O in short calls. Outside sign-in a
   guest must poll regularly via timers to drive reads and control frames. A paused or busy
   guest may lose an idle connection and must reconnect. Never run a full session loop inside
   an export. Existing close removes either kind and is idempotent, subject to the
   sign-in ownership rule in point 5.
3. Use the existing 4 MiB frame and message cap. Reject oversized sends before writing.
   The binary send completes when flushed, with no automatic retry. On timeout or network
   error remove the binary stream because write completion is unknown. A failed operation
   on the wrong handle kind or an unknown handle returns a fixed error without affecting
   another socket. Do not copy peer error strings into new errors. Receive returns some
   for each complete binary message (including empty), none for no data. Zero wait is a
   single nonblocking poll. Cap positive wait at 100 ms. Process at most one control frame
   per call and return none for ping/pong, letting tungstenite drive responses on subsequent
   reads. A close, text on a binary stream, EOF, oversized input or I/O error removes the
   stream and returns a fixed error (too-large for capacity, network for peer close,
   EOF, text, unknown handles and I/O errors, blocked for a pre-attempt handle during
   sign-in or a wrong mode). Deliver queued wire messages
   before the close in their original order.
4. In `crates/open-mess-host/src/bindings.rs` cap open and send at the smaller of the network
   connect timeout and Deadline::remaining minus FETCH_MARGIN. Cap receive by the same
   remaining call budget minus FETCH_MARGIN, even for zero wait. When the remaining
   budget reaches FETCH_MARGIN return timeout rather than none. No available call
   budget means timeout. A guest must treat timeout as terminal for the current
   sign-in. Never retry a timeout against a frozen call budget. Only a successful
   receive returning none means poll again. Check code_abandoned
   before and after each binary operation. Check again at most every 100 ms during longer
   open/send waits without restarting I/O. Cancel or expired QR wins over a simultaneous
   reply. Map it to blocked with the existing fixed reason. Never reset the QR budget.
   If a QR cannot be delivered, return blocked("sign-in UI not available") from binary
   operations and fail the sign-in with a platform error using the same fixed text.
   For an oversize or unencodable QR use "QR code does not fit" in both places.
   In sign_in.rs and runtime.rs remember failed prompt delivery for this call even if
   binary mode is selected later. This includes overlong data, a full or disconnected
   prompt channel, or a code the UI cannot encode. Use the same qrcode 0.14.1
   QrCode::new(data.as_bytes()) as ui/commands.rs (add the dependency without default
   features in the host Cargo.toml, update Cargo.lock). Never store a second copy of
   the QR data. Test a 4096-lowercase-ASCII QR, a payload over 8192 bytes and a missing
   receiver. Encoding failure is sticky for this binary attempt. For existing flows
   preserve their prompt behavior. A binary flow may open a socket before it shows a
   prompt. Successful transport I/O never authorizes or approves an account by itself.
5. In `crates/open-mess-host/src/actor.rs` close all binary sockets opened by this sign-in
   on both success and failure. Start a fresh socket after successful sign-in if needed.
   During sign-in reject send-binary and receive-binary on any socket that predates
   the attempt before touching its stream. Track ownership on the socket, not by
   comparing handle numbers. A cancelled send on a sign-in socket must discard the
   socket, including any buffered partial write. Test a pre-existing binary socket
   remains usable with no bytes sent from sign-in, even after guest error handling
   invokes close on the refused handle. A guest close during sign-in must be a no-op
   on pre-existing binary connections, including before the first binary call. Keep
   explicit text close unchanged. Automatic sign-in cleanup preserves all pre-existing
   sockets. Use one collision-free active handle namespace, including on u32 wrap.
   On trap, module unload or timeout,
   dropping the store drops the streams. No changes to Teams or text callback behavior.
   Validate cancellation again at return for this binary flow. Clear the completed prompt's
   reply receiver. No global cancellation semantics change for other sign-in flows.
6. Cancellation must also reach a binary call before its first QR and after a different
   prompt takes over. In `crates/open-mess/src/ui/sign_in.rs` give each SignIns::begin a
   fresh Arc<AtomicBool>. Set it on user cancellation, refusal ending the attempt,
   window_closed and Active drop, alongside existing state. Replacing a shown code does
   not signal this flag. In `ui/commands.rs` pass the current flag for the active module
   from sign_in_run through `accounts.rs`, ModuleHandle (runtime.rs) and Request::SignIn
   (actor.rs) into HostState for this call only. Keep the existing public sign_in methods
   for callers without a UI guard, using no external flag. A missing or mismatched UI
   attempt in sign_in_run fails closed. Check the flag together with code_abandoned
   before I/O, during waits and at the final binary sign-in decision, even if code_done
   took the receiver. On cancellation report blocked("sign-in cancelled") and fail the
   export result with that fixed platform error. The final check before accepting the
   guest result linearizes completion. A later cancel cannot undo it. Test window close
   before any prompt, cancellation after a QR is superseded by a page, and a fresh
   attempt after cancellation. No binary attempt can rely on a dropped QR receiver for
   a previous prompt. Neither the active flag nor test controls are exposed over WIT.
   At binary sign-in return replace a late success with module-error.platform carrying
   "sign-in cancelled", "sign-in timed out", "QR code does not fit" or
   "sign-in UI not available" as applicable,
   before signed_in can persist any WAM pick. This transport step stores no account
   credentials. A future module must stage its state until its account is accepted.
7. Binary attempt status is per export, cleared before the next request. Mark use
   on the first binary open, send or receive, including failed attempts. Track the
   absolute first code deadline even before that mark. Never infer time remaining
   from the presence of a reply receiver. Consult CodeShown.until directly alongside
   code_abandoned before and after each binary I/O, on each 100 ms check, before
   replacing a code and at export return, including after code_done, open-page or WAM.
   The first failure stays terminal for binary mode. If an active attempt is cancelled
   at the same check as expiry, cancellation wins. Expiry wins over a simultaneous
   failed prompt delivery. Do not enqueue replacements after a known failure in binary
   mode. If the first binary operation follows a page that outlasted the original code
   budget, refuse it even if no code is currently on screen. Exercise QR, page, elapsed
   code deadline, replacement QR and attempted binary success. Assert a fixed timeout
   and a running module. Existing non-binary prompt budgets and results are unchanged.
   This increment does not shorten calls to other imports such as WAM or open-page.
8. Prompt identity and mixed flows. Pass the same optional per-attempt Arc in the
   host-to-daemon Prompt envelope, including codes, pages and WAM. Clone the sender
   configuration per call so concurrent modules cannot share attempt state. Update the
   Rust tuple consumers and tests together. WIT is unaffected. In SignIns::forward,
   check Arc::ptr_eq with the active token under the same lock as installing the
   prompt. Discard mismatched or unscoped queued prompts and ones with a closed reply
   channel without changing the displayed prompt or cancelling the current attempt.
   Preserve the direct offer helper for local UI tests. Preserve the existing fixed
   refusal for requests outside a window login. Test a delayed QR from attempt A
   delivered after the same module starts attempt B, even with A's receiver still open.
   For all sign-in callers, including the direct host API with no UI token, remember
   code cancellation before discarding a receiver. Latch open-page and WAM cancellation
   and timeout results in the per-call state even if the guest handles the error and
   only then selects binary mode. Fail a binary flow closed after refused interactive
   prompts as well. A silent WAM error is not an interactive prompt. No binary failure
   latch is enforced on a non-binary flow. Test a direct caller switching from QR to a
   cancelled page and then attempting binary I/O followed by a guest success.
   Expect blocked on the I/O and a platform error instead of the guest success.
   For close and EOF use "the WebSocket is closed", unexpected text "expected a binary
   message", other network failures "WebSocket operation failed", absent handle
   "no such WebSocket", wrong mode "wrong WebSocket mode" and pre-attempt handle
   "WebSocket outside this sign-in". Use the existing localized gone() message when
   sign_in_run has no matching attempt. Tests pin these classifications.
9. In SignIns::end_prompt, on declining a matching host question set the attempt's
   cancellation flag inside the state lock, before taking the question or waking
   its waiter. Do not rely on the later asynchronous refuse in ui/sign_in_page.rs.
   Even if a redirect answers the underlying page before that refuse, the binary
   attempt cannot succeed. Accepting a question, a reply to a stale question ID,
   or just replacing a code must not set the flag. Keep the existing page response
   path for non-binary callers. Pin the race in a direct UI test by answering the
   question and immediately delivering a redirect without yielding to the waiter.
   The lock winner decides if the question still exists. Do not reinterpret a
   cancellation received after the final host decision as a rollback.
10. Explicit Cancel from commands::sign_in_answer is for the current attempt even
    when the displayed code was just replaced. Remember the ID floor at begin.
    Allocate even, nonzero prompt IDs and odd question IDs from separate monotone
    counters (opaque to callers, no gaps within the prompt sequence, no wrap).
    A stale explicit Cancel for an issued prompt ID above that floor and
    no higher than the last issued prompt ID sets the current attempt flag under
    the state lock. If another prompt is showing in that attempt, cancel it and
    wake its waiter. If none is showing, latch the flag and keep returning gone().
    Never apply a stale positive answer, stale question, unknown ID or prior attempt
    ID. Preserve exact-ID handling for asynchronous page events such as page_closed,
    which do not mean the user clicked Cancel on the current sign-in. Test replacing
    QR twice then cancelling through the first ID, and reusing that ID after a fresh
    begin. No unbounded ID collection. A backend can only act on a command it receives
    before the completion decision.
11. Desktop window lifetime. In crates/open-mess/src/ui/window.rs assign a unique
    process-local generation on each new configuration window build, distinct from
    the optional WAM HWND. Inject it as a decimal string in a main-window initialization
    script. Send that string from crates/open-mess/ui/app.js only on desktop sign_in_start.
    Require it for this Tauri command. The admin API keeps its existing inputs and begin
    path. Mark the generation live only for a successful build, and invalidate it on
    destruction through a window-specific handler capturing that generation, replacing
    the label-only close for the main window. An old callback cannot clear the new
    generation. Validate the generation under the same SignIns lock as starting the
    guarded attempt. A stale, missing or closed window fails before sending any sign-in
    request, even after reopening under the same label. If begin wins, destruction
    cancels the attempt per point 6. Preserve changes_allowed and the single sign-in
    gate on both paths. Generation is for ordering only, never an authorization secret.
    Test close-before-begin, reopen with a late old request and late old destroy, new
    request success, and admin sign-in without a desktop window.

## Threat model

The core and user at the configuration window are trusted. Modules and remote peers can
send arbitrary data or stall. Apply the same host list, IP restrictions, proxy checks,
TLS and deadlines as text sockets. Enforce limits in the host. Distinguish modes without
interpreting binary payloads, converting to text, logging URLs, payloads, close reasons or
prompt contents. A stream belongs to one instance, like text sockets. Account multiplexing
inside a module remains the module's responsibility. The new imports cannot extend a
deadline, initiate a sign-in prompt or grant tool permissions.

## Steps and acceptance

- Include daemon integration tests in `crates/open-mess/tests/sign_in.rs` and direct state
  tests in `crates/open-mess/src/ui/sign_in.rs`. Exercise actual begin, cancellation,
  refusal, window close, Active drop, replacement and the stale attempt queue. Drive
  commands::sign_in_run through Accounts and ModuleHandle with test-echo. A missing
  or mismatched attempt must be refused and closing the window before a synthetic
  binary operation must fail sign-in with no account added. Retry with a new flag
  and show that the previous cancellation does not carry over. Run the existing
  page, WAM and administrative sign-in regressions. Confirm module-initiated prompts
  outside a window attempt still get the normal refusal.
- Add failing loopback tests first in `crates/open-mess-host/tests/events.rs` and
  `crates/open-mess-host/tests/sign_in.rs`, using `modules/test-echo/src/lib.rs`. Add
  host unit cases in ws.rs where a synthetic stream is simpler. No public network in CI.
- Require a non-UTF8 round trip, an empty frame distinct from pending, ordered close,
  oversized send and receive, wrong mode, shared socket cap, blocked host, bounded idle
  poll, and no loss after an empty poll. Use a stall with a timeout to exercise write
  cleanup where practical.
- A synthetic QR sign-in must complete on a binary reply without actor reentry. Exercise
  cancellation, dropped window reply, budget expiry, missing window, late data and repeated
  attempts with no leaked slots. The module must stay running and a prior socket must work.
- Build the pre-change test guest and check it still loads on the changed host. Build the
  new guest for wasm32-wasip2. Run sign_in, events, net, Teams regressions and cargo xtask ci.

## Rebuttal register

No rejected findings.

## Round changelog

R1: initial contract and offline acceptance cases.

R2: handle QR encoder failure and prevent interrupted writes to pre-existing sockets
(Codex P2, P2). Fix the documentation reference and specify the unavailable UI error
(GLM P3, P3).

R3: propagate attempt cancellation independently of prompt lifetime (Codex R2 P2, P2)
and define the error for a late success (GLM R2 P3).

R4: retain and check the first code deadline independently of the prompt receiver
(Codex R3 P2). Distinguish an invalid QR payload from unavailable UI (GLM R3 P3).

R5: bind queued prompts to their original sign-in and retain interactive cancellation
for direct callers (Codex R4 P2, P2). Cover the full daemon cancellation path and
the UI guard in tests (GLM R4 P2).

R6: make the binary attempt observe a declined host question synchronously, including
a redirect racing the asynchronous refusal (Codex R5 P2). Specify error variants
and apply FETCH_MARGIN to receive (GLM R5 P3, P3).

R7: protect pre-existing binary handles from guest close during sign-in and cover the
error cleanup path (Codex R6 P2). Specify the negative test result and fixed text
(GLM R6 P3, P3).

R8: route explicit cancel to the correct attempt across QR refresh (Codex R7 P2).
Require the guest to stop on timeout even under a paused clock (GLM R7 P3).

R9: scope desktop begin to the originating window lifetime (Codex R8 P2).
