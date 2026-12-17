//! Each loaded module runs in one tokio task that owns its store (an actor). Calls into a module
//! are serialized, run under the time and memory limits, and a trap or timeout drops that module's
//! instance only; the next call instantiates it again, until `MAX_CRASHES` crashes in a row
//! disable it (spec 8.3).

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot, watch};
use wasmtime::{Store, UpdateDeadline};

use crate::bindings::{PlatformModule, PlatformModulePre};
use crate::error::{HostError, ModuleError};
use crate::limits::{self, Limits};
use crate::runtime::{AccountInfo, Attachment, HostState, ModuleEnv, Target};
use crate::sign_in::Caller;

/// Requests waiting for a module beyond this are refused with backpressure on the sender.
pub(crate) const QUEUE: usize = 32;
/// WebSocket frames, media batches and timer firings waiting for a module; a full queue holds the
/// socket or connection back. With `MAX_WS_MESSAGE` frames (or `MAX_RTC_QUEUE_BYTES` batches) that
/// is at most 64 MiB held for a module outside its memory.
const EVENT_QUEUE: usize = 16;

pub(crate) type Reply<T> = oneshot::Sender<Result<T, HostError>>;

/// A call into one of the module's exports, sent by a `ModuleHandle`.
pub(crate) enum Request {
    SignIn(Option<Arc<AtomicBool>>, Reply<AccountInfo>),
    Restore(String, Reply<()>),
    SignOut(String, Reply<()>),
    EndSessions(String, Reply<()>),
    Call {
        account: String,
        tool: String,
        args: String,
        reply: Reply<String>,
    },
    /// Account, conversation, message and attachment ids.
    GetAttachment {
        ids: [String; 4],
        reply: Reply<Attachment>,
    },
    /// Account and conversation ids, and the message a write is about.
    DescribeTarget {
        ids: [String; 2],
        message: Option<String>,
        reply: Reply<Target>,
    },
    /// Stops pulling the instance's events; answered once no event handler is running.
    PauseEvents(Reply<()>),
    ResumeEvents(Reply<()>),
}

impl Request {
    /// Whose call this is, for the sign-in imports.
    fn caller(&self) -> Caller {
        match self {
            Request::SignIn(..) => Caller::SignIn,
            Request::PauseEvents(_) | Request::ResumeEvents(_) => Caller::Event,
            Request::Restore(account, _) | Request::SignOut(account, _) | Request::EndSessions(account, _) | Request::Call { account, .. } => {
                Caller::Account(account.clone())
            }
            Request::GetAttachment { ids: [account, ..], .. } | Request::DescribeTarget { ids: [account, ..], .. } => {
                Caller::Account(account.clone())
            }
        }
    }

    /// Nobody waits for the answer any more: the caller's limit passed while the request queued
    /// behind others. Such a call is not run, so a write its caller reported as uncertain never goes
    /// out late (spec 2026-10-29-live-captions, 4.1, R17). Ending the sessions and signing out still
    /// run: they take back what other people see.
    fn abandoned(&self) -> bool {
        match self {
            Request::SignIn(_, reply) => reply.is_closed(),
            Request::Restore(_, reply) => reply.is_closed(),
            Request::Call { reply, .. } => reply.is_closed(),
            Request::GetAttachment { reply, .. } => reply.is_closed(),
            Request::DescribeTarget { reply, .. } => reply.is_closed(),
            Request::SignOut(..) | Request::EndSessions(..) | Request::PauseEvents(_) | Request::ResumeEvents(_) => false,
        }
    }
}

/// What a module instance's sockets and timers deliver to its `events` export, through the actor
/// so each delivery is an ordinary call with the normal limits (spec 8.3).
pub(crate) enum GuestEvent {
    WsMessage { conn: u32, text: String },
    WsClosed { conn: u32, reason: String },
    Timer { id: u32, generation: u64 },
    RtcData { conn: u32, messages: Vec<Vec<u8>>, dropped: u32 },
    RtcState { conn: u32, state: String },
}

/// A task that belongs to a module instance (a socket, a timer): aborted when dropped, so an
/// instance that is dropped takes them with it.
pub(crate) struct Task(pub(crate) tokio::task::JoinHandle<()>);

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Whether a module is serving calls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModuleState {
    Running,
    /// The last call trapped or timed out; the next call loads the module again.
    Crashed {
        count: u32,
        last: String,
    },
    /// `MAX_CRASHES` crashes in a row; the module is not loaded again until the daemon reloads it.
    Disabled,
}

/// The deadline of the call in progress, shared by the actor, the store's epoch callback and the
/// sign-in imports, which pause it while they wait for the user (spec 8.3, R4).
#[derive(Clone, Default)]
pub(crate) struct Deadline(Arc<Mutex<DeadlineState>>);

#[derive(Default)]
struct DeadlineState {
    at: Option<Instant>,
    paused_since: Option<Instant>,
    /// The latest the call may run however long it is paused: set while a sign-in code waits on
    /// screen.
    limit: Option<Instant>,
}

impl DeadlineState {
    /// Starts the clock again; the paused time is added back.
    fn resume(&mut self) {
        self.limit = None;
        if let Some(since) = self.paused_since.take()
            && let Some(at) = &mut self.at
        {
            *at += since.elapsed();
        }
    }
}

/// While paused, the actor looks at the deadline this often.
const PAUSED_POLL: Duration = Duration::from_secs(1);

impl Deadline {
    fn state(&self) -> MutexGuard<'_, DeadlineState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set(&self, at: Option<Instant>) {
        *self.state() = DeadlineState { at, paused_since: None, limit: None };
    }

    /// When the actor should look at the deadline again; None outside a call.
    fn wake_at(&self) -> Option<Instant> {
        let state = self.state();
        if state.paused_since.is_none() {
            return state.at;
        }
        let poll = Instant::now() + PAUSED_POLL;
        state.at.map(|_| state.limit.map_or(poll, |limit| limit.min(poll)))
    }

    /// Time left in the call in progress; `None` outside a call. While the clock is paused (a
    /// sign-in code on screen, which the module polls for) it is what was left when it stopped,
    /// and no more than the time to the pause's limit.
    pub(crate) fn remaining(&self) -> Option<Duration> {
        let (state, now) = (self.state(), Instant::now());
        let at = state.at?;
        let left = at.saturating_duration_since(state.paused_since.unwrap_or(now));
        Some(state.limit.map_or(left, |limit| left.min(limit.saturating_duration_since(now))))
    }

    pub(crate) fn expired(&self) -> bool {
        let (state, now) = (self.state(), Instant::now());
        state.limit.is_some_and(|limit| now >= limit) || (state.paused_since.is_none() && state.at.is_some_and(|at| now >= at))
    }

    /// Stops the clock until the returned guard is dropped; the paused time is added back.
    pub(crate) fn pause(&self) -> Paused<'_> {
        let mut state = self.state();
        let started = state.paused_since.is_none();
        if started {
            state.paused_since = Some(Instant::now());
        }
        Paused { deadline: self, started }
    }

    /// Stops the clock until [`Deadline::resume`] (or the call's end), but lets the call run no
    /// later than `limit`: a sign-in code on screen, which the module polls for (spec 8.3, R4).
    pub(crate) fn pause_until(&self, limit: Instant) {
        let mut state = self.state();
        state.paused_since.get_or_insert_with(Instant::now);
        state.limit = Some(limit);
    }

    pub(crate) fn resume(&self) {
        self.state().resume();
    }
}

pub(crate) struct Paused<'a> {
    deadline: &'a Deadline,
    /// Whether this guard paused the clock; a pause it found in place is not its to end.
    started: bool,
}

impl Drop for Paused<'_> {
    fn drop(&mut self) {
        if self.started {
            self.deadline.state().resume();
        }
    }
}

/// One export call on an instance; boxed because it borrows the store it runs in.
type Export<'a, R> = Pin<Box<dyn Future<Output = wasmtime::Result<R>> + Send + 'a>>;

/// Runs `call` until it finishes or the deadline passes. Dropping the call cancels it wherever it
/// is: in WebAssembly (which yields on every epoch tick) or in a host import.
async fn within<R>(deadline: &Deadline, call: impl Future<Output = wasmtime::Result<R>>) -> Result<R, HostError> {
    tokio::pin!(call);
    loop {
        let Some(at) = deadline.wake_at() else { return Err(HostError::Timeout) };
        tokio::select! {
            result = &mut call => {
                // The root cause is the trap itself; the outer error is a WebAssembly backtrace.
                return result.map_err(|e| if deadline.expired() { HostError::Timeout } else { HostError::Crashed(e.root_cause().to_string()) });
            }
            () = tokio::time::sleep_until(at.into()) => {
                if deadline.expired() {
                    return Err(HostError::Timeout);
                }
            }
        }
    }
}

pub(crate) struct Actor {
    env: Arc<ModuleEnv>,
    engine: wasmtime::Engine,
    pre: PlatformModulePre<HostState>,
    limits: Limits,
    deadline: Deadline,
    instance: Option<(Store<HostState>, PlatformModule)>,
    /// The current instance's events; replaced and dropped with it, so a dropped instance's
    /// leftovers never reach the next one.
    events: Option<mpsc::Receiver<GuestEvent>>,
    crashes: u32,
    /// Every crash since the module was loaded; unlike `crashes`, a good call does not reset it.
    pub(crate) crashes_since_load: Arc<AtomicU32>,
    /// While true the actor leaves the instance's events queued (their senders wait on the full queue).
    paused: bool,
    state: watch::Sender<ModuleState>,
    /// Whose call the next `run` makes.
    caller: Caller,
}

impl Actor {
    pub(crate) fn new(
        engine: wasmtime::Engine,
        pre: PlatformModulePre<HostState>,
        limits: Limits,
        env: Arc<ModuleEnv>,
    ) -> (Actor, watch::Receiver<ModuleState>) {
        let (state, watch) = watch::channel(ModuleState::Running);
        let actor = Actor {
            env,
            engine,
            pre,
            limits,
            deadline: Deadline::default(),
            instance: None,
            events: None,
            crashes: 0,
            crashes_since_load: Arc::default(),
            paused: false,
            state,
            caller: Caller::Event,
        };
        (actor, watch)
    }

    fn store(&self) -> (Store<HostState>, mpsc::Receiver<GuestEvent>) {
        let (events, queue) = mpsc::channel(EVENT_QUEUE);
        let mut store = Store::new(&self.engine, HostState::new(self.deadline.clone(), self.env.clone(), events));
        store.limiter(|state| &mut state.limiter);
        // Yield to the executor on every epoch tick, so a busy module never holds a thread, and
        // stop it once its call is past the deadline.
        store.set_epoch_deadline(1);
        store.epoch_deadline_callback(|state| Ok(if state.data().deadline.expired() { UpdateDeadline::Interrupt } else { UpdateDeadline::Yield(1) }));
        (store, queue)
    }

    /// Gives the module a new environment; the current instance is dropped so the next call
    /// runs with it.
    pub(crate) fn reset(&mut self, env: Arc<ModuleEnv>) {
        self.env = env;
        self.instance = None;
        self.events = None;
    }

    /// Runs one export under the call limits, instantiating the module first if the last call
    /// dropped it.
    pub(crate) async fn run<R>(
        &mut self,
        export: impl for<'a> FnOnce(&'a PlatformModule, &'a mut Store<HostState>) -> Export<'a, R>,
    ) -> Result<R, HostError> {
        self.run_for(self.limits.call_timeout, export).await
    }

    /// [`Actor::run`] with a shorter limit than the call limit.
    async fn run_for<R>(
        &mut self,
        limit: Duration,
        export: impl for<'a> FnOnce(&'a PlatformModule, &'a mut Store<HostState>) -> Export<'a, R>,
    ) -> Result<R, HostError> {
        if *self.state.borrow() == ModuleState::Disabled {
            return Err(HostError::Closed);
        }
        self.deadline.set(Some(Instant::now() + limit.min(self.limits.call_timeout)));
        let result = self.run_on_instance(export).await;
        self.deadline.set(None);
        match result {
            Ok(value) => {
                if self.crashes > 0 {
                    self.crashes = 0;
                    self.state.send_replace(ModuleState::Running);
                }
                Ok(value)
            }
            Err(error) => Err(self.crashed(error)),
        }
    }

    async fn run_on_instance<R>(
        &mut self,
        export: impl for<'a> FnOnce(&'a PlatformModule, &'a mut Store<HostState>) -> Export<'a, R>,
    ) -> Result<R, HostError> {
        // Taken out, and put back only after a clean return: a trapped or cancelled store is dropped.
        let (mut store, module) = match self.instance.take() {
            Some(instance) => instance,
            None => {
                let (mut store, events) = self.store();
                let module = within(&self.deadline, self.pre.instantiate_async(&mut store)).await?;
                self.events = Some(events);
                (store, module)
            }
        };
        let data = store.data_mut();
        data.caller = std::mem::take(&mut self.caller);
        data.pick = None;
        data.attempt = Default::default();
        let value = within(&self.deadline, export(&module, &mut store)).await?;
        self.instance = Some((store, module));
        Ok(value)
    }

    fn crashed(&mut self, error: HostError) -> HostError {
        self.events = None;
        self.crashes = self.crashes.saturating_add(1);
        self.crashes_since_load.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(module = %self.env.name, crashes = self.crashes, "module stopped: {error}");
        self.state.send_replace(if self.crashes >= limits::MAX_CRASHES {
            ModuleState::Disabled
        } else {
            ModuleState::Crashed { count: self.crashes, last: error.to_string() }
        });
        error
    }

    /// Serves requests and the instance's events until every handle is dropped or the module is
    /// disabled.
    pub(crate) async fn serve(mut self, mut requests: mpsc::Receiver<Request>) {
        loop {
            let work = tokio::select! {
                request = requests.recv() => match request {
                    Some(request) => Ok(request),
                    None => break,
                },
                Some(event) = next_event(&mut self.events), if !self.paused => Err(event),
            };
            match work {
                Ok(request) => self.answer(request).await,
                Err(event) => self.deliver(event).await,
            }
            if *self.state.borrow() == ModuleState::Disabled {
                break;
            }
        }
    }

    async fn deliver(&mut self, event: GuestEvent) {
        self.caller = Caller::Event;
        // A crash is recorded by `run`; there is nobody else to tell.
        let _delivered = match event {
            GuestEvent::WsMessage { conn, text } => {
                self.run(move |m, s| Box::pin(async move { m.open_mess_module_events().call_on_ws_message(s, conn, &text).await })).await
            }
            GuestEvent::WsClosed { conn, reason } => {
                self.run(move |m, s| {
                    Box::pin(async move {
                        s.data_mut().sockets.close(conn);
                        m.open_mess_module_events().call_on_ws_closed(s, conn, &reason).await
                    })
                })
                .await
            }
            GuestEvent::RtcData { conn, messages, dropped } => {
                self.run(move |m, s| Box::pin(async move { m.open_mess_module_events().call_on_rtc_data(s, conn, &messages, dropped).await })).await
            }
            GuestEvent::RtcState { conn, state } => {
                self.run(move |m, s| {
                    Box::pin(async move {
                        // A failed or closed connection is gone; the module hears it once.
                        if state != "connected" {
                            s.data_mut().rtc.close(conn);
                        }
                        m.open_mess_module_events().call_on_rtc_state(s, conn, &state).await
                    })
                })
                .await
            }
            GuestEvent::Timer { id, generation } => {
                self.run(move |m, s| {
                    Box::pin(async move {
                        if !s.data_mut().timers.fired(id, generation) {
                            return Ok(());
                        }
                        m.open_mess_module_events().call_on_timer(s, id).await
                    })
                })
                .await
            }
        };
    }

    async fn answer(&mut self, request: Request) {
        if request.abandoned() {
            return;
        }
        self.caller = request.caller();
        match request {
            // The actor runs one request or event at a time, so answering proves no handler runs.
            Request::PauseEvents(reply) => {
                self.paused = true;
                reply.send(Ok(())).ok();
            }
            Request::ResumeEvents(reply) => {
                self.paused = false;
                reply.send(Ok(())).ok();
            }
            Request::SignIn(cancel, reply) => {
                let result = self
                    .run(move |m, s| {
                        Box::pin(async move {
                            s.data_mut().attempt.cancel = cancel;
                            let result = m.open_mess_module_module().call_sign_in(&mut *s).await?;
                            s.data_mut().sockets.finish_sign_in();
                            Ok(s.data_mut().signed_in(result))
                        })
                    })
                    .await;
                let result = result.and_then(|signed_in| match signed_in {
                    Ok(result) => module_result(Ok(result)).map(Into::into),
                    Err((why, account)) => Err(HostError::SignInDiscarded { why: why.to_string(), account: account.into() }),
                });
                reply.send(result).ok();
            }
            Request::Restore(account, reply) => {
                let result = self.run(move |m, s| Box::pin(async move { m.open_mess_module_module().call_restore(s, &account).await })).await;
                reply.send(module_result(result)).ok();
            }
            Request::SignOut(account, reply) => {
                let result = self.run(move |m, s| Box::pin(async move { m.open_mess_module_module().call_sign_out(s, &account).await })).await;
                reply.send(result).ok();
            }
            Request::EndSessions(account, reply) => {
                let result = self
                    .run_for(limits::END_SESSIONS_TIMEOUT, move |m, s| {
                        Box::pin(async move { m.open_mess_module_module().call_end_sessions(s, &account).await })
                    })
                    .await;
                reply.send(result).ok();
            }
            Request::Call { account, tool, args, reply } => {
                let result =
                    self.run(move |m, s| Box::pin(async move { m.open_mess_module_module().call_call(s, &account, &tool, &args).await })).await;
                reply.send(module_result(result)).ok();
            }
            Request::GetAttachment { ids: [account, conversation, message, attachment], reply } => {
                let result = self
                    .run(move |m, s| {
                        Box::pin(async move {
                            // Attachments have their own size limit (spec 8.5); a trap or timeout
                            // drops the store, so the limit never outlives the call.
                            s.data_mut().max_body = limits::MAX_ATTACHMENT;
                            let result =
                                m.open_mess_module_module().call_get_attachment(&mut *s, &account, &conversation, &message, &attachment).await;
                            s.data_mut().max_body = limits::MAX_BODY;
                            result
                        })
                    })
                    .await;
                reply.send(module_result(result).map(Into::into)).ok();
            }
            Request::DescribeTarget { ids: [account, conversation], message, reply } => {
                let result = self
                    .run(move |m, s| {
                        Box::pin(
                            async move { m.open_mess_module_module().call_describe_target(s, &account, &conversation, message.as_deref()).await },
                        )
                    })
                    .await;
                reply.send(module_result(result).map(Into::into)).ok();
            }
        }
    }
}

async fn next_event(events: &mut Option<mpsc::Receiver<GuestEvent>>) -> Option<GuestEvent> {
    match events {
        Some(events) => events.recv().await,
        None => std::future::pending().await,
    }
}

/// A call that ran but returned the module's own error.
fn module_result<T, E: Into<ModuleError>>(result: Result<Result<T, E>, HostError>) -> Result<T, HostError> {
    result.and_then(|r| r.map_err(|e| HostError::Module(e.into())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{HttpError, blocked};
    use crate::sign_in::Attempt;

    #[tokio::test]
    async fn binary_io_needs_a_budget_and_reserves_time_for_the_guest() {
        let deadline = Deadline::default();
        let mut attempt = Attempt::default();
        for at in [None, Some(Instant::now() + limits::FETCH_MARGIN)] {
            deadline.set(at);
            let result = attempt.binary_io(&deadline, Duration::MAX, async { Ok(42) }).await;
            assert_eq!(result, Err(HttpError::Timeout));
        }
        deadline.set(Some(Instant::now() + Duration::from_secs(5)));
        let result = attempt.binary_io::<()>(&deadline, Duration::from_millis(10), std::future::pending()).await;
        assert_eq!(result, Err(HttpError::Timeout));
    }

    #[tokio::test]
    async fn cancellation_wins_over_a_stall_or_a_simultaneous_reply() {
        let deadline = Deadline::default();
        deadline.set(Some(Instant::now() + Duration::from_secs(5)));
        for stall in [true, false] {
            let cancel = Arc::new(AtomicBool::new(false));
            let mut attempt = Attempt::default();
            attempt.cancel = Some(cancel.clone());
            let io = attempt.binary_io(&deadline, Duration::MAX, async {
                cancel.store(true, Ordering::SeqCst);
                if stall {
                    std::future::pending::<()>().await;
                }
                Ok(())
            });
            let result = tokio::time::timeout(Duration::from_secs(2), io).await.unwrap();
            assert_eq!(result, Err(blocked("sign-in cancelled")));
            cancel.store(false, Ordering::SeqCst);
            assert_eq!(attempt.binary_io(&deadline, Duration::MAX, async { Ok(()) }).await, result);
        }
    }

    #[test]
    fn paused_time_does_not_count() {
        let deadline = Deadline::default();
        deadline.set(Some(Instant::now() + Duration::from_millis(50)));
        {
            let _paused = deadline.pause();
            std::thread::sleep(Duration::from_millis(100));
            assert!(!deadline.expired());
        }
        // The 100 ms paused were added back: 50 ms are still left.
        assert!(!deadline.expired());
        std::thread::sleep(Duration::from_millis(80));
        assert!(deadline.expired());
    }

    #[test]
    fn remaining_time_stands_still_while_paused() {
        let deadline = Deadline::default();
        deadline.set(Some(Instant::now() + Duration::from_millis(500)));
        deadline.pause_until(Instant::now() + Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(600));
        // Past the call's own end in wall time, but its clock stopped with about 500 ms left.
        let left = deadline.remaining().unwrap();
        assert!(left > Duration::from_millis(400) && left <= Duration::from_millis(500), "{left:?}");
        // Never past the pause's limit.
        deadline.set(Some(Instant::now() + Duration::from_secs(30)));
        deadline.pause_until(Instant::now() + Duration::from_millis(200));
        assert!(deadline.remaining().unwrap() <= Duration::from_millis(200));
    }

    #[test]
    fn code_on_screen_pauses_up_to_its_limit() {
        let deadline = Deadline::default();
        deadline.set(Some(Instant::now() + Duration::from_millis(50)));
        deadline.pause_until(Instant::now() + Duration::from_millis(150));
        {
            // A wait inside it does not end it.
            let _paused = deadline.pause();
        }
        std::thread::sleep(Duration::from_millis(100));
        assert!(!deadline.expired());
        std::thread::sleep(Duration::from_millis(80));
        // Past the limit, paused or not.
        assert!(deadline.expired());
        // Resumed before the limit, the call's own time goes on.
        deadline.set(Some(Instant::now() + Duration::from_millis(50)));
        deadline.pause_until(Instant::now() + Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(100));
        deadline.resume();
        assert!(!deadline.expired());
        std::thread::sleep(Duration::from_millis(80));
        assert!(deadline.expired());
    }
}
