//! The `platform-module` world of `wit/module.wit`: the host imports as the module's `Host`, and
//! the exports, handed to the one `Module`.

// The ABI glue wit-bindgen generates (bindings and the `export!` expansion) uses `unsafe`; no
// unsafe is written by hand. Listed in AGENTS.md, "Never crash".
#[allow(unsafe_code)]
pub(crate) mod bindings {
    wit_bindgen::generate!({ world: "platform-module", path: "../../wit" });

    use super::WhatsApp;
    export!(WhatsApp);
}

use std::cell::RefCell;
use std::time::{Duration, Instant};

use bindings::exports::open_mess::module::{events, module};
use bindings::open_mess::module::{host, http, secrets, sign_in, storage, types, websocket};

use crate::host::{Host, NetError, SessionState};
use crate::session::{Failure, Module, not_supported};
use crate::{cert, manifest};

struct WhatsApp;

thread_local! {
    /// The module's state between calls, with the pinned certificate root.
    static MODULE: RefCell<Module> = const { RefCell::new(Module::new(cert::ROOT)) };
    /// Where the module's clock starts.
    static START: Instant = Instant::now();
}

/// The host imports.
struct Imports;

fn net(error: http::HttpError) -> NetError {
    match error {
        http::HttpError::Blocked(_) => NetError::Blocked,
        http::HttpError::Timeout => NetError::Timeout,
        _ => NetError::Failed,
    }
}

impl Host for Imports {
    fn open(&mut self, url: &str, headers: &[(&str, &str)]) -> Result<u32, NetError> {
        let headers: Vec<(String, String)> = headers.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect();
        websocket::open_binary(url, &headers).map_err(net)
    }

    fn send(&mut self, socket: u32, data: &[u8]) -> Result<(), NetError> {
        websocket::send_binary(socket, data).map_err(net)
    }

    fn receive(&mut self, socket: u32, wait_ms: u32) -> Result<Option<Vec<u8>>, NetError> {
        websocket::receive_binary(socket, wait_ms).map_err(net)
    }

    fn close(&mut self, socket: u32) {
        websocket::close(socket);
    }

    fn storage_get(&mut self, key: &str) -> Option<Vec<u8>> {
        storage::get(key)
    }

    fn storage_set(&mut self, key: &str, value: &[u8]) -> bool {
        storage::set(key, value).is_ok()
    }

    fn storage_delete(&mut self, key: &str) {
        storage::delete(key);
    }

    fn secret_get(&mut self, account: &str, key: &str) -> Option<String> {
        secrets::get(account, key)
    }

    fn secret_set(&mut self, account: &str, key: &str, value: &str) -> bool {
        secrets::set(account, key, value).is_ok()
    }

    fn secret_delete(&mut self, account: &str, key: &str) {
        secrets::delete(account, key);
    }

    fn show_qr(&mut self, text: &str) {
        sign_in::show_qr(text);
    }

    fn set_timer(&mut self, id: u32, after_ms: u32) {
        host::set_timer(id, after_ms);
    }

    fn session(&mut self, account: &str, state: SessionState) {
        let state = match state {
            SessionState::Online => host::SessionState::Online,
            SessionState::Offline => host::SessionState::Offline,
            SessionState::AuthRequired => host::SessionState::AuthRequired,
        };
        host::session(account, state);
    }

    fn log(&mut self, level: u8, line: &str) {
        host::log(level, line);
    }

    fn now_ms(&mut self) -> u64 {
        START.with(|start| u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX))
    }

    fn sleep(&mut self, ms: u32) {
        std::thread::sleep(Duration::from_millis(ms.into()));
    }

    fn random(&mut self, bytes: &mut [u8]) -> bool {
        getrandom::fill(bytes).is_ok()
    }
}

/// Runs `call` on the module. The host makes one call at a time, so the module is never busy;
/// `busy` only keeps a second borrow from being a panic.
fn with<T>(busy: T, call: impl FnOnce(&mut Module, &mut Imports) -> T) -> T {
    MODULE.with(|module| match module.try_borrow_mut() {
        Ok(mut module) => call(&mut module, &mut Imports),
        Err(_) => busy,
    })
}

fn error(failure: Failure) -> types::ModuleError {
    match failure {
        Failure::AuthRequired(text) => types::ModuleError::AuthRequired(text.to_string()),
        Failure::Incompatible(text) => types::ModuleError::Incompatible(text.to_string()),
        Failure::Platform(text) => types::ModuleError::Platform(text.to_string()),
        Failure::NotSupported(text) => types::ModuleError::NotSupported(text.to_string()),
    }
}

const BUSY: Failure = Failure::Platform("the WhatsApp module is busy");

impl module::Guest for WhatsApp {
    fn manifest() -> types::Manifest {
        types::Manifest {
            name: manifest::NAME.to_string(),
            version: manifest::VERSION.to_string(),
            platform: manifest::PLATFORM.to_string(),
            hosts: manifest::HOSTS.map(str::to_string).to_vec(),
            sign_in_hosts: Vec::new(),
            wam: None,
            extra_tools: Vec::new(),
            media: None,
        }
    }

    fn sign_in() -> Result<types::AccountInfo, types::ModuleError> {
        let account = with(Err(BUSY), |module, host| module.sign_in(host)).map_err(error)?;
        Ok(types::AccountInfo { id: account.id, display_name: account.display_name })
    }

    fn restore(account: String) -> Result<(), types::ModuleError> {
        with(Err(BUSY), |module, host| module.restore(host, &account)).map_err(error)
    }

    fn sign_out(account: String) {
        with((), |module, host| module.sign_out(host, &account));
    }

    /// Nothing to end: this module shows other people nothing (spec 12).
    fn end_sessions(_account: String) {}

    fn call(_account: String, _tool: String, _args_json: String) -> Result<String, types::ModuleError> {
        Err(error(not_supported()))
    }

    fn get_attachment(
        _account: String,
        _conversation: String,
        _message: String,
        _attachment: String,
    ) -> Result<types::Attachment, types::ModuleError> {
        Err(error(not_supported()))
    }

    fn describe_target(_account: String, _conversation: String, _message: Option<String>) -> Result<types::Target, types::ModuleError> {
        Err(error(not_supported()))
    }
}

impl events::Guest for WhatsApp {
    // The module opens binary sockets only, which are polled: no socket event is its own.
    fn on_ws_message(_conn: u32, _text: String) {}

    fn on_ws_closed(_conn: u32, _reason: String) {}

    fn on_rtc_data(_conn: u32, _messages: Vec<Vec<u8>>, _dropped: u32) {}

    fn on_rtc_state(_conn: u32, _state: String) {}

    fn on_timer(id: u32) {
        with((), |module, host| module.timer(host, id));
    }
}
