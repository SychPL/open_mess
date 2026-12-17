//! Sign-in prompts on their way from modules to the configuration window (spec 8.3, 8.8). Sign-in
//! starts only from the window, one at a time: a prompt from a module that is not signing in from
//! the window is refused. The window shows the one prompt that waits, and answers it; a newer
//! prompt, the end of the sign-in or the window closing cancel it. Once the user cancelled (or
//! closed the window), every later prompt of that sign-in is cancelled at once, so a module that
//! keeps asking runs into its call limit instead of holding the sign-in open.
//!
//! Every sign-in has a flag of its own, set once it is cancelled or over, which the host checks
//! where no prompt's answer could tell it (spec 2026-12-16-binary-websocket, 6): a prompt from the
//! modules' queue is shown only when it carries the flag of the sign-in in progress.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use open_mess_host::{Prompt, SignInReply, SignInRequest};
use tokio::sync::{mpsc, oneshot, watch};

use crate::i18n;

/// The answer to a prompt that does not come from a sign-in started in the window. It goes to the
/// module, and through its tool's answer maybe to an agent: English, whatever the window shows.
pub const NOT_FROM_WINDOW: &str = "sign-in can only start from the configuration window";
/// Why the WAM dialog can't open; to the module, like [`NOT_FROM_WINDOW`].
pub const NO_WINDOW: &str = "the configuration window is not open";

/// Why a second sign-in is refused while one runs.
pub fn busy() -> &'static str {
    i18n::pick("trwa już inne logowanie - dokończ je albo anuluj", "another sign-in is in progress - finish or cancel it")
}

/// Why an answer is refused when its prompt no longer waits.
pub fn gone() -> &'static str {
    i18n::pick("ta prośba o logowanie już nie czeka", "this sign-in request is no longer waiting")
}

/// Why a sign-in is refused when the window that asked for it is no longer the open one.
pub fn window_gone() -> &'static str {
    i18n::pick("to okno ustawień zostało zamknięte - otwórz je i spróbuj ponownie", "this settings window was closed - open it and try again")
}

/// The sign-in in progress and the prompt the window shows. Clones share it.
#[derive(Clone, Default)]
pub struct SignIns(Arc<Inner>);

#[derive(Default)]
struct Inner {
    state: Mutex<State>,
    /// Bumped whenever the shown prompt changes, for the window.
    changed: watch::Sender<u64>,
}

#[derive(Default)]
struct State {
    /// The module signing in from the window.
    module: Option<String>,
    /// The flag of the sign-in in progress: set once it is cancelled, or over.
    attempt: Option<Arc<AtomicBool>>,
    shown: Option<Shown>,
    /// The last prompt id given out. Prompts have even ids and questions odd ones, each counted on
    /// its own, so the prompts of one sign-in are the even ids above `floor`.
    last_prompt: u64,
    /// The last question id given out.
    last_question: u64,
    /// `last_prompt` when the sign-in in progress began.
    floor: u64,
    /// The configuration window's handle while it is open: the owner of the WAM dialog.
    owner: Option<isize>,
    /// Which configuration window is open: the number window.rs gave it when it built it.
    window: Option<u64>,
    /// The user cancelled the sign-in in progress, or closed the window.
    cancelled: bool,
    /// A question about the shown prompt's sign-in page; it goes with the prompt.
    question: Option<Question>,
}

impl State {
    /// Tells the host that the sign-in in progress is over for the user.
    fn signal(&self) {
        if let Some(attempt) = &self.attempt {
            attempt.store(true, Ordering::SeqCst);
        }
    }

    /// Cancels the rest of the sign-in in progress: its later prompts, and what the host does
    /// without one.
    fn cancel(&mut self) {
        self.cancelled = true;
        self.signal();
    }

    /// Takes the prompt off the screen, with its question.
    fn take_shown(&mut self) -> Option<Shown> {
        self.question = None;
        self.shown.take()
    }
}

/// May the sign-in page of the shown prompt go on to `host`? (spec 8.3, R10)
struct Question {
    id: u64,
    host: String,
    allow: oneshot::Sender<bool>,
}

/// The prompt on screen and where its answer goes.
struct Shown {
    id: u64,
    request: SignInRequest,
    reply: oneshot::Sender<SignInReply>,
}

impl Shown {
    fn cancel(self) {
        let _ = self.reply.send(SignInReply::Cancelled);
    }
}

/// The sign-in of one module from the window; dropping it ends the sign-in and cancels what still
/// waits.
pub struct Active(SignIns);

impl Drop for Active {
    fn drop(&mut self) {
        let shown = {
            let mut state = self.0.state();
            state.module = None;
            state.signal();
            state.attempt = None;
            state.take_shown()
        };
        if let Some(shown) = shown {
            shown.cancel();
            self.0.changed();
        }
    }
}

impl SignIns {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn changed(&self) {
        self.0.changed.send_modify(|count| *count = count.wrapping_add(1));
    }

    /// Changes whenever the prompt to show changes.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.0.changed.subscribe()
    }

    /// Starts the sign-in of `module`; refused while another one runs.
    pub fn begin(&self, module: &str) -> Result<Active, String> {
        self.start(&mut self.state(), module)
    }

    /// [`SignIns::begin`] for the configuration window numbered `window` (as its page sends the
    /// number: in decimal), refused unless that window is the open one: a request of a window closed
    /// meanwhile starts nothing, also once another one is open (spec 2026-12-16-binary-websocket, 11).
    /// The number only orders the windows; it is no secret.
    pub fn begin_in_window(&self, module: &str, window: &str) -> Result<Active, String> {
        let mut state = self.state();
        if window.parse().ok().is_none_or(|window: u64| state.window != Some(window)) {
            return Err(window_gone().into());
        }
        self.start(&mut state, module)
    }

    fn start(&self, state: &mut State, module: &str) -> Result<Active, String> {
        if state.module.is_some() {
            return Err(busy().into());
        }
        state.module = Some(module.into());
        state.attempt = Some(Arc::default());
        state.floor = state.last_prompt;
        state.cancelled = false;
        Ok(Active(self.clone()))
    }

    /// The flag of `module`'s sign-in in progress, for the host: set once the sign-in is cancelled
    /// or over. None when the module is not the one signing in.
    pub fn attempt(&self, module: &str) -> Option<Arc<AtomicBool>> {
        let state = self.state();
        state.attempt.clone().filter(|_| state.module.as_deref() == Some(module))
    }

    /// Takes the modules' prompts until every module context is gone. A prompt `allowed` refuses
    /// (a sign-in page off the approved hosts: sign_in_page.rs, `page_allowed`) is never shown: its
    /// module gets the refusal, and may try another way. A prompt waited in the queue: one whose
    /// answer nobody waits for any more, or of another sign-in than the one in progress (an earlier
    /// one of the same module too), is not shown either, and changes nothing on screen.
    pub async fn forward(self, mut prompts: mpsc::Receiver<Prompt>, allowed: impl Fn(&SignInRequest) -> Result<(), String>) {
        while let Some((request, reply, attempt)) = prompts.recv().await {
            // The module moved on, or its call ended.
            if reply.is_closed() {
                continue;
            }
            match allowed(&request) {
                Ok(()) => self.place(request, reply, attempt),
                Err(why) => {
                    let _ = reply.send(SignInReply::Refused(why));
                }
            }
        }
    }

    /// Shows a prompt, if its module is the one signing in; it replaces the one shown. For a prompt
    /// made here; the modules' own come through [`SignIns::forward`].
    pub fn offer(&self, request: SignInRequest, reply: oneshot::Sender<SignInReply>) {
        let attempt = self.state().attempt.clone();
        self.place(request, reply, attempt);
    }

    /// Shows a prompt of the sign-in whose flag is `attempt`, if that is the one in progress.
    fn place(&self, request: SignInRequest, reply: oneshot::Sender<SignInReply>, attempt: Option<Arc<AtomicBool>>) {
        let (replaced, shows) = {
            let mut state = self.state();
            // The guest may have moved on during the page check or while waiting for this lock.
            if reply.is_closed() {
                return;
            }
            if state.module.as_deref() != Some(request.module()) {
                let _ = reply.send(SignInReply::Refused(NOT_FROM_WINDOW.into()));
                return;
            }
            // Checked in the step that shows the prompt, so none of a sign-in that ended slips in.
            let current = matches!((&attempt, &state.attempt), (Some(asked), Some(active)) if Arc::ptr_eq(asked, active));
            if !current {
                // An earlier sign-in from the window is over, and its flag says so; anything else
                // did not start in the window.
                let over = attempt.is_some_and(|attempt| attempt.load(Ordering::SeqCst));
                let _ = reply.send(if over { SignInReply::Cancelled } else { SignInReply::Refused(NOT_FROM_WINDOW.into()) });
                return;
            }
            if state.cancelled {
                let _ = reply.send(SignInReply::Cancelled);
                return;
            }
            if let SignInRequest::WamWindow { .. } = request {
                // Answered here: the user sees the WAM dialog itself, and no longer the prompt the
                // module left for it.
                let _ = reply.send(state.owner.map_or_else(|| SignInReply::Refused(NO_WINDOW.into()), SignInReply::Window));
                let replaced = state.take_shown();
                let shows = replaced.is_some();
                (replaced, shows)
            } else {
                // Ids only grow: past the last one the prompt ends unanswered.
                let Some(id) = state.last_prompt.checked_add(2) else { return };
                state.last_prompt = id;
                let replaced = state.take_shown();
                state.shown = Some(Shown { id, request, reply });
                (replaced, true)
            }
        };
        if let Some(old) = replaced {
            old.cancel();
        }
        if shows {
            self.changed();
        }
    }

    /// The prompt to show, with the id its answer names.
    pub fn shown(&self) -> Option<(u64, SignInRequest)> {
        self.state().shown.as_ref().map(|shown| (shown.id, shown.request.clone()))
    }

    /// Asks the user whether the sign-in page of prompt `page` may go on to `host`; false when the
    /// user says no, or the prompt ends first.
    pub async fn ask_host(&self, page: u64, host: &str) -> bool {
        let allowed = {
            let mut state = self.state();
            if state.shown.as_ref().is_none_or(|shown| shown.id != page) {
                return false;
            }
            // Odd, and only growing: past the last one nothing is asked.
            let Some(id) = (state.last_question | 1).checked_add(2) else { return false };
            state.last_question = id;
            let (allow, allowed) = oneshot::channel();
            state.question = Some(Question { id, host: host.into(), allow });
            allowed
        };
        self.changed();
        allowed.await.unwrap_or(false)
    }

    /// The question to show instead of the prompt, with the id its answer names, and the host.
    pub fn question(&self) -> Option<(u64, String)> {
        self.state().question.as_ref().map(|question| (question.id, question.host.clone()))
    }

    /// The user's answer to prompt or question `id`. A prompt goes off the screen, and a cancel
    /// cancels the rest of the sign-in too; a question is answered yes by anything but a cancel.
    pub fn answer(&self, id: u64, reply: SignInReply) -> Result<(), String> {
        self.end_prompt(id, reply, false, false)
    }

    /// The user's own Cancel, clicked on prompt or question `id`: it means the sign-in in progress,
    /// so it also counts when the module replaced that prompt meanwhile (a QR code refreshed under
    /// the click). Then the prompt on screen is cancelled; with none on screen the sign-in is still
    /// cancelled, and the answer is that nothing waits. An id of an earlier sign-in, one never
    /// given out and a question no longer asked cancel nothing.
    pub fn cancel(&self, id: u64) -> Result<(), String> {
        self.end_prompt(id, SignInReply::Cancelled, false, true)
    }

    /// Answers prompt `id`; `end` (or a cancel) also ends the rest of the sign-in, in the same step,
    /// so no prompt of the module slips in between. `earlier`: any prompt of the sign-in in progress
    /// stands for the one on screen ([`SignIns::cancel`]).
    fn end_prompt(&self, id: u64, reply: SignInReply, end: bool, earlier: bool) -> Result<(), String> {
        let shown = {
            let mut state = self.state();
            if state.question.as_ref().is_some_and(|question| question.id == id) {
                let allow = reply != SignInReply::Cancelled;
                // A host the user refused ends the sign-in for the host here, before anybody can
                // answer the page: the refusal that follows (sign_in_page.rs) may come after the
                // page's own redirect (spec 2026-12-16-binary-websocket, 9).
                if !allow {
                    state.signal();
                }
                let question = state.question.take();
                drop(state);
                if let Some(question) = question {
                    let _ = question.allow.send(allow);
                }
                self.changed();
                return Ok(());
            }
            if state.shown.as_ref().is_some_and(|shown| shown.id == id) {
                if end || reply == SignInReply::Cancelled {
                    state.cancel();
                }
            } else if earlier && id.is_multiple_of(2) && id > state.floor && id <= state.last_prompt {
                state.cancel();
            } else {
                return Err(gone().into());
            }
            match state.take_shown() {
                Some(shown) => shown,
                None => return Err(gone().into()),
            }
        };
        let _ = shown.reply.send(reply);
        self.changed();
        Ok(())
    }

    /// The user refused what prompt `id` asked (a sign-in page's new host): the prompt ends refused,
    /// and the rest of the sign-in with it (spec 8.3, R10). A refusal for a technical reason is an
    /// ordinary [`SignIns::answer`], after which the module may try another way.
    pub fn refuse(&self, id: u64, why: String) -> Result<(), String> {
        self.end_prompt(id, SignInReply::Refused(why), true, false)
    }

    /// The sign-in window of prompt `page` closed: if the prompt still waits, the user cancelled.
    pub fn page_closed(&self, page: u64) {
        let _ = self.answer(page, SignInReply::Cancelled);
    }

    /// Configuration window `window` opened (window.rs numbers each one it builds), with this
    /// handle (`HWND`), if it has one.
    pub fn window_opened(&self, window: u64, owner: Option<isize>) {
        let mut state = self.state();
        state.window = Some(window);
        state.owner = owner;
    }

    /// Configuration window `window` closed: what it showed is cancelled. Nothing changes when
    /// another window is the open one by now.
    pub fn window_closed(&self, window: u64) {
        let shown = {
            let mut state = self.state();
            if state.window != Some(window) {
                return;
            }
            state.window = None;
            state.owner = None;
            if state.module.is_some() {
                state.cancel();
            }
            state.take_shown()
        };
        if let Some(shown) = shown {
            shown.cancel();
            self.changed();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::oneshot::error::TryRecvError;

    use super::*;

    type Answer = oneshot::Receiver<SignInReply>;

    fn qr(module: &str) -> SignInRequest {
        SignInRequest::Qr { module: module.into(), data: "x".into() }
    }

    fn page(module: &str) -> SignInRequest {
        let (url, redirect_prefix) = ("https://login.example.com/start".into(), "https://login.example.com/done".into());
        SignInRequest::OpenPage { module: module.into(), url, redirect_prefix }
    }

    /// Shows a prompt as the window's own code does; its id and where its answer comes.
    fn offer(sign_ins: &SignIns, request: SignInRequest) -> (u64, Answer) {
        let (reply, answer) = oneshot::channel();
        sign_ins.offer(request, reply);
        (sign_ins.shown().map_or(0, |(id, _)| id), answer)
    }

    fn set(flag: &AtomicBool) -> bool {
        flag.load(Ordering::SeqCst)
    }

    #[test]
    fn every_sign_in_has_a_flag_of_its_own() {
        let sign_ins = SignIns::default();
        assert!(sign_ins.attempt("m").is_none());
        let active = sign_ins.begin("m").unwrap();
        let first = sign_ins.attempt("m").unwrap();
        // Only the module signing in has one.
        assert!(sign_ins.attempt("other").is_none());
        // A code that replaces another, an answer and a refusal for a technical reason leave it.
        let (_, _replaced) = offer(&sign_ins, qr("m"));
        let (id, _answer) = offer(&sign_ins, qr("m"));
        sign_ins.answer(id, SignInReply::Done(None)).unwrap();
        let (id, _answer) = offer(&sign_ins, page("m"));
        sign_ins.answer(id, SignInReply::Refused("the sign-in window did not open".into())).unwrap();
        assert!(!set(&first));
        // The user's cancel sets it.
        let (id, _answer) = offer(&sign_ins, qr("m"));
        sign_ins.answer(id, SignInReply::Cancelled).unwrap();
        assert!(set(&first));
        drop(active);
        assert!(sign_ins.attempt("m").is_none());

        // The next sign-in starts with another one, not set; the first one's stays set.
        let active = sign_ins.begin("m").unwrap();
        let second = sign_ins.attempt("m").unwrap();
        assert!(!Arc::ptr_eq(&first, &second) && !set(&second) && set(&first));
        // A refusal that ends the sign-in sets it.
        let (id, _answer) = offer(&sign_ins, page("m"));
        sign_ins.refuse(id, "refused".into()).unwrap();
        assert!(set(&second));
        drop(active);

        // The window closing sets it, before any prompt too; a sign-in that just ends sets it as well.
        sign_ins.window_opened(1, None);
        let active = sign_ins.begin("m").unwrap();
        let third = sign_ins.attempt("m").unwrap();
        sign_ins.window_closed(1);
        assert!(set(&third));
        drop(active);
        let active = sign_ins.begin("m").unwrap();
        let fourth = sign_ins.attempt("m").unwrap();
        assert!(!set(&fourth));
        drop(active);
        assert!(set(&fourth));
    }

    /// The modules' queue, forwarded; every prompt allowed.
    fn forwarding(sign_ins: &SignIns) -> mpsc::Sender<Prompt> {
        let (prompts, queued) = mpsc::channel(8);
        tokio::spawn(sign_ins.clone().forward(queued, |_| Ok(())));
        prompts
    }

    async fn shown_id(sign_ins: &SignIns, id: u64) {
        for _ in 0..500 {
            if sign_ins.shown().is_some_and(|(shown, _)| shown == id) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("prompt {id} never showed");
    }

    #[tokio::test]
    async fn a_prompt_abandoned_during_the_page_check_leaves_the_current_one_alone() {
        let sign_ins = SignIns::default();
        let _active = sign_ins.begin("m").unwrap();
        let (id, mut current) = offer(&sign_ins, qr("m"));
        let (prompts, queued) = mpsc::channel(1);
        let (reply, answer) = oneshot::channel();
        prompts.send((page("m"), reply, sign_ins.attempt("m"))).await.unwrap();
        drop(prompts);
        let waiting = Mutex::new(Some(answer));
        sign_ins
            .clone()
            .forward(queued, |_| {
                drop(waiting.lock().unwrap().take());
                Ok(())
            })
            .await;
        assert_eq!(current.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(sign_ins.shown(), Some((id, qr("m"))));
    }

    #[tokio::test]
    async fn a_queued_prompt_of_an_earlier_sign_in_is_not_shown() {
        let sign_ins = SignIns::default();
        let prompts = forwarding(&sign_ins);
        // Sign-in A showed a code that is still in the queue when it ends, and its module starts B.
        let earlier = sign_ins.begin("m").unwrap();
        let a = sign_ins.attempt("m").unwrap();
        drop(earlier);
        let _active = sign_ins.begin("m").unwrap();
        let b = sign_ins.attempt("m").unwrap();
        let (id, mut current) = offer(&sign_ins, qr("m"));

        // A's code, its answer still waited for: cancelled, as A is.
        let (reply, late) = oneshot::channel();
        prompts.send((qr("m"), reply, Some(Arc::clone(&a)))).await.unwrap();
        assert_eq!(late.await, Ok(SignInReply::Cancelled));
        // A prompt of a call that is no sign-in from the window, by B's module too: refused as ever.
        let (reply, unscoped) = oneshot::channel();
        prompts.send((qr("m"), reply, None)).await.unwrap();
        assert_eq!(unscoped.await, Ok(SignInReply::Refused(NOT_FROM_WINDOW.into())));
        let (reply, stranger) = oneshot::channel();
        prompts.send((qr("m"), reply, Some(Arc::default()))).await.unwrap();
        assert_eq!(stranger.await, Ok(SignInReply::Refused(NOT_FROM_WINDOW.into())));
        let (reply, outside) = oneshot::channel();
        prompts.send((qr("other"), reply, None)).await.unwrap();
        assert_eq!(outside.await, Ok(SignInReply::Refused(NOT_FROM_WINDOW.into())));
        // B's own code that nobody waits for any more.
        let (reply, _) = oneshot::channel();
        prompts.send((qr("m"), reply, Some(Arc::clone(&b)))).await.unwrap();
        // B's next code shows, with the very next id: none of the others took the screen, and
        // none cancelled B.
        let (reply, _next) = oneshot::channel();
        prompts.send((qr("m"), reply, Some(Arc::clone(&b)))).await.unwrap();
        shown_id(&sign_ins, id + 2).await;
        assert_eq!(current.try_recv(), Ok(SignInReply::Cancelled));
        assert!(!set(&b));
    }

    #[tokio::test]
    async fn a_refused_host_ends_the_sign_in_before_the_page_answers() {
        let sign_ins = SignIns::default();
        let _active = sign_ins.begin("m").unwrap();
        let flag = sign_ins.attempt("m").unwrap();
        let (page_id, mut answer) = offer(&sign_ins, page("m"));
        let ask = |host: &'static str| {
            let sign_ins = sign_ins.clone();
            tokio::spawn(async move { sign_ins.ask_host(page_id, host).await })
        };
        let asked = |sign_ins: &SignIns| sign_ins.question().map(|(id, _)| id);

        // Allowed: the sign-in goes on. An answer to a question no longer asked changes nothing.
        let asking = ask("login.contoso-adfs.example");
        tokio::task::yield_now().await;
        let first = asked(&sign_ins).unwrap();
        sign_ins.answer(first, SignInReply::Done(Some("allow".into()))).unwrap();
        assert!(asking.await.unwrap());
        assert!(sign_ins.cancel(first).is_err());
        assert!(!set(&flag));

        // Refused, and the page's redirect comes before the one who asked gets to refuse the page:
        // the sign-in is over for the host already, though the page still gets its answer.
        let asking = ask("evil.example");
        tokio::task::yield_now().await;
        let second = asked(&sign_ins).unwrap();
        assert!(second > first && !first.is_multiple_of(2) && !second.is_multiple_of(2) && page_id.is_multiple_of(2));
        sign_ins.cancel(second).unwrap();
        assert!(set(&flag));
        let redirect = SignInReply::Done(Some("https://login.example.com/done?code=1".into()));
        sign_ins.answer(page_id, redirect.clone()).unwrap();
        assert_eq!(answer.try_recv(), Ok(redirect));
        assert!(!asking.await.unwrap());
        assert_eq!(sign_ins.refuse(page_id, "refused".into()), Err(gone().to_string()));
    }

    #[test]
    fn cancel_reaches_the_sign_in_through_a_replaced_code() {
        let sign_ins = SignIns::default();
        let active = sign_ins.begin("m").unwrap();
        let flag = sign_ins.attempt("m").unwrap();
        // The code was replaced twice under the user's click on the first one.
        let (first, _one) = offer(&sign_ins, qr("m"));
        let (second, _two) = offer(&sign_ins, qr("m"));
        let (third, mut three) = offer(&sign_ins, qr("m"));
        assert_eq!((second, third), (first + 2, first + 4));
        // An answer through an old id is none; only the cancel is the sign-in's.
        assert_eq!(sign_ins.answer(first, SignInReply::Done(None)), Err(gone().to_string()));
        assert_eq!(sign_ins.answer(first, SignInReply::Cancelled), Err(gone().to_string()));
        // Nor does an id never given out, or a question's, cancel anything.
        assert_eq!(sign_ins.cancel(third + 2), Err(gone().to_string()));
        assert_eq!(sign_ins.cancel(first + 1), Err(gone().to_string()));
        assert!(!set(&flag) && sign_ins.shown().is_some());
        sign_ins.cancel(first).unwrap();
        assert_eq!(three.try_recv(), Ok(SignInReply::Cancelled));
        assert!(set(&flag) && sign_ins.shown().is_none());
        // Nothing waits now, and the sign-in stays cancelled.
        assert_eq!(sign_ins.cancel(first), Err(gone().to_string()));
        assert_eq!(offer(&sign_ins, qr("m")).1.try_recv(), Ok(SignInReply::Cancelled));
        drop(active);

        // The next sign-in: the old id cancels nothing.
        let active = sign_ins.begin("m").unwrap();
        let flag = sign_ins.attempt("m").unwrap();
        let (fourth, mut four) = offer(&sign_ins, qr("m"));
        assert_eq!(fourth, third + 2);
        for old in [first, second, third] {
            assert_eq!(sign_ins.cancel(old), Err(gone().to_string()));
        }
        assert!(!set(&flag));
        assert_eq!(four.try_recv(), Err(TryRecvError::Empty));
        // With no prompt on screen, a cancel through this sign-in's code still cancels it.
        sign_ins.answer(fourth, SignInReply::Done(None)).unwrap();
        assert_eq!(sign_ins.cancel(fourth), Err(gone().to_string()));
        assert!(set(&flag));
        assert_eq!(offer(&sign_ins, qr("m")).1.try_recv(), Ok(SignInReply::Cancelled));
        drop(active);
    }

    #[test]
    fn cancel_on_a_code_reaches_the_page_that_took_its_place() {
        let sign_ins = SignIns::default();
        let _active = sign_ins.begin("m").unwrap();
        let flag = sign_ins.attempt("m").unwrap();
        let (code, _code) = offer(&sign_ins, qr("m"));
        let (shown, mut answer) = offer(&sign_ins, page("m"));
        assert_ne!(code, shown);
        // The page closing by itself would name the page; the user's click still names the code.
        sign_ins.cancel(code).unwrap();
        assert_eq!(answer.try_recv(), Ok(SignInReply::Cancelled));
        assert!(set(&flag) && sign_ins.shown().is_none());
        // The page's window closes after it (window.rs): nothing is left to cancel.
        sign_ins.page_closed(shown);
        assert_eq!(offer(&sign_ins, qr("m")).1.try_recv(), Ok(SignInReply::Cancelled));
    }

    #[test]
    fn a_window_is_told_from_the_one_before_it() {
        let sign_ins = SignIns::default();
        // No window, a number that is none, and a window closed before its request came.
        assert_eq!(sign_ins.begin_in_window("m", "1").err(), Some(window_gone().to_string()));
        sign_ins.window_opened(1, Some(7));
        for bad in ["", "one", "-1", "1.0", "2"] {
            assert_eq!(sign_ins.begin_in_window("m", bad).err(), Some(window_gone().to_string()), "{bad:?}");
        }
        sign_ins.window_closed(1);
        assert_eq!(sign_ins.begin_in_window("m", "1").err(), Some(window_gone().to_string()));
        // Reopened: the old window's late request starts nothing, and its late close closes nothing.
        sign_ins.window_opened(2, Some(8));
        assert_eq!(sign_ins.begin_in_window("m", "1").err(), Some(window_gone().to_string()));
        sign_ins.window_closed(1);
        let active = sign_ins.begin_in_window("m", "2").unwrap();
        let flag = sign_ins.attempt("m").unwrap();
        let (_, mut answer) = offer(&sign_ins, qr("m"));
        sign_ins.window_closed(1);
        assert!(!set(&flag));
        assert_eq!(answer.try_recv(), Err(TryRecvError::Empty));
        let (reply, mut owner) = oneshot::channel();
        sign_ins.offer(SignInRequest::WamWindow { module: "m".into() }, reply);
        assert_eq!(owner.try_recv(), Ok(SignInReply::Window(8)));
        // One sign-in at a time, from the window too.
        assert_eq!(sign_ins.begin_in_window("other", "2").err(), Some(busy().to_string()));
        // The open window closing cancels the sign-in it started.
        sign_ins.window_closed(2);
        assert!(set(&flag));
        drop(active);
        assert_eq!(sign_ins.begin_in_window("m", "2").err(), Some(window_gone().to_string()));
        // The administrative API signs in without a window.
        let _active = sign_ins.begin("m").unwrap();
        assert!(!set(&sign_ins.attempt("m").unwrap()));
    }

    #[test]
    fn the_wam_dialog_takes_the_code_off_the_screen() {
        let sign_ins = SignIns::default();
        let _active = sign_ins.begin("m").unwrap();
        sign_ins.window_opened(1, Some(7));
        let (_, mut code) = offer(&sign_ins, qr("m"));
        let changes = sign_ins.subscribe();
        let (reply, mut owner) = oneshot::channel();
        sign_ins.offer(SignInRequest::WamWindow { module: "m".into() }, reply);
        assert_eq!(owner.try_recv(), Ok(SignInReply::Window(7)));
        // The code is gone, as when another prompt replaces it, and the window is told.
        assert!(sign_ins.shown().is_none());
        assert_eq!(code.try_recv(), Ok(SignInReply::Cancelled));
        assert!(changes.has_changed().unwrap());
        // The sign-in goes on: its next prompt shows.
        assert!(!set(&sign_ins.attempt("m").unwrap()));
        let (id, _answer) = offer(&sign_ins, qr("m"));
        assert!(sign_ins.shown().is_some_and(|(shown, _)| shown == id));
    }
}
