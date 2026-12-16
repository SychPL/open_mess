//! The host side of `wit/module.wit`: generated bindings, the imports a module may call and the
//! conversions between the generated types and the crate's plain ones.

use std::sync::Arc;

use keyring_core::api::CredentialStore;

use crate::error::ModuleError;
use crate::limits;
use crate::net;
use crate::runtime::{
    AccountInfo, Attachment, HostEvent, HostState, Manifest, MediaAccess, NewMessage, Participant, SessionState, Target, ToolDecl, WamIdentity,
};
use crate::sign_in::Caller;
use crate::storage::{Storage, StorageError};

wasmtime::component::bindgen!({
    world: "platform-module",
    path: "../../wit",
    // Imports may wait on the network or the user; exports are called with the async API so a
    // call can be interrupted.
    imports: { default: async },
    exports: { default: async },
});

use open_mess::module::{host, http, rtc, secrets, storage, types, websocket};

impl HostState {
    /// The module's storage, opened on first use. Not while the manifest is read at load: the
    /// module has no name yet.
    pub(crate) fn storage(&mut self) -> Result<&mut Storage, StorageError> {
        if self.env.name.is_empty() {
            return Err(StorageError::Failed("storage is not available while the module loads".to_string()));
        }
        if self.storage.is_none() {
            self.storage = Some(Storage::open(&self.env.data_dir, &self.env.name)?);
        }
        self.storage.as_mut().ok_or_else(|| StorageError::Failed("storage did not open".to_string()))
    }

    pub(crate) fn secret_store(&self) -> Result<Arc<CredentialStore>, String> {
        if self.env.name.is_empty() {
            return Err("secrets are not available while the module loads".to_string());
        }
        crate::secrets::platform_store()
    }
}

impl types::Host for HostState {}

impl http::Host for HostState {
    async fn fetch(&mut self, req: http::Request) -> Result<http::Response, http::HttpError> {
        // A module polling for a sign-in code stops once the user cancelled it or its time is up.
        if let Some(why) = self.code_abandoned() {
            return Err(http::HttpError::Blocked(why.to_string()));
        }
        let req = net::Request { method: req.method, url: req.url, headers: req.headers, body: req.body };
        let fetch = self.env.net.fetch_up_to(&self.env.hosts, req, self.max_body);
        // A body that keeps trickling in never trips the read timeout: the fetch ends before the
        // call does, so a slow server costs the module an error, not an unload.
        let response = match self.deadline.remaining() {
            Some(left) => tokio::time::timeout(left.saturating_sub(limits::FETCH_MARGIN), fetch).await.map_err(|_| net::HttpError::Timeout)??,
            None => fetch.await?,
        };
        Ok(http::Response { status: response.status, headers: response.headers, body: response.body })
    }
}

impl websocket::Host for HostState {
    async fn open(&mut self, url: String, headers: Vec<(String, String)>) -> Result<u32, http::HttpError> {
        Ok(self.sockets.open(&self.env.net, &self.env.hosts, &url, &headers, &self.guest_events).await?)
    }

    async fn send(&mut self, conn: u32, text: String) -> Result<(), http::HttpError> {
        Ok(self.sockets.send(conn, text).await?)
    }

    async fn close(&mut self, conn: u32) {
        self.sockets.guest_close(conn, self.caller == Caller::SignIn);
    }

    async fn open_binary(&mut self, url: String, headers: Vec<(String, String)>) -> Result<u32, http::HttpError> {
        let net = &self.env.net;
        let open = self.sockets.open_binary(net, &self.env.hosts, &url, &headers, self.caller == Caller::SignIn);
        Ok(self.attempt.binary_io(&self.deadline, net.limits.connect_timeout, open).await?)
    }

    async fn send_binary(&mut self, conn: u32, data: Vec<u8>) -> Result<(), http::HttpError> {
        let sign_in = self.caller == Caller::SignIn;
        let send = self.sockets.send_binary(conn, sign_in, data);
        let result = self.attempt.binary_io(&self.deadline, self.env.net.limits.connect_timeout, send).await;
        // A cancelled flush can leave bytes buffered. Never retry them on the next send.
        if matches!(result, Err(net::HttpError::Timeout | net::HttpError::Blocked(_))) {
            self.sockets.discard_write(conn, sign_in);
        }
        Ok(result?)
    }

    async fn receive_binary(&mut self, conn: u32, wait_ms: u32) -> Result<Option<Vec<u8>>, http::HttpError> {
        let receive = self.sockets.receive_binary(conn, self.caller == Caller::SignIn, wait_ms);
        let message = self.attempt.binary_io(&self.deadline, std::time::Duration::MAX, receive).await?;
        // The wait and call timers can fire together. Do not invite another poll then.
        if message.is_none() && self.deadline.remaining().unwrap_or_default() <= limits::FETCH_MARGIN {
            return Err(http::HttpError::Timeout);
        }
        Ok(message)
    }
}

impl rtc::Host for HostState {
    async fn open(&mut self, label: String) -> Result<(u32, String), http::HttpError> {
        Ok(self.rtc.open(self.env.media.as_ref(), &label, &self.guest_events).await?)
    }

    async fn accept(&mut self, conn: u32, answer: String) -> Result<(), http::HttpError> {
        Ok(self.rtc.accept(conn, &answer).await?)
    }

    async fn close(&mut self, conn: u32) {
        self.rtc.close(conn);
    }
}

impl storage::Host for HostState {
    async fn get(&mut self, key: String) -> Option<Vec<u8>> {
        match self.storage().and_then(|storage| storage.get(&key)) {
            Ok(value) => value,
            Err(e) => {
                tracing::warn!(module = %self.env.name, "storage read failed: {e:?}");
                None
            }
        }
    }

    async fn set(&mut self, key: String, value: Vec<u8>) -> Result<(), storage::StorageError> {
        self.storage().and_then(|storage| storage.set(&key, &value)).map_err(|e| match e {
            StorageError::QuotaExceeded => storage::StorageError::QuotaExceeded,
            StorageError::Failed(why) => storage::StorageError::Failed(why),
        })
    }

    async fn delete(&mut self, key: String) {
        if let Err(e) = self.storage().and_then(|storage| storage.delete(&key)) {
            tracing::warn!(module = %self.env.name, "storage delete failed: {e:?}");
        }
    }
}

impl secrets::Host for HostState {
    async fn get(&mut self, account: String, key: String) -> Option<String> {
        let store = self.secret_store().ok()?;
        crate::secrets::get(&*store, &self.env.name, &account, &key)
    }

    async fn set(&mut self, account: String, key: String, value: String) -> Result<(), String> {
        let store = self.secret_store()?;
        let env = self.env.clone();
        let storage = self.storage().map_err(|e| format!("{e:?}"))?;
        crate::secrets::set(&*store, storage, &env.name, &account, &key, &value)
    }

    async fn delete(&mut self, account: String, key: String) {
        let env = self.env.clone();
        if let Ok(store) = self.secret_store() {
            crate::secrets::delete(&*store, self.storage().ok(), &env.name, &account, &key);
        }
    }
}

impl host::Host for HostState {
    /// 0 error, 1 warn, 2 info, 3 debug, anything higher trace.
    async fn log(&mut self, level: u8, mut message: String) {
        // The manifest call, before the module has a name (runtime.rs): like its other imports its
        // log reaches nothing, so a module still waiting for approval never writes the daemon's log.
        if self.env.name.is_empty() {
            return;
        }
        message.truncate(message.floor_char_boundary(limits::MAX_LOG_MESSAGE));
        let module = self.env.name.as_str();
        match level {
            0 => tracing::error!(module, "{message}"),
            1 => tracing::warn!(module, "{message}"),
            2 => tracing::info!(module, "{message}"),
            3 => tracing::debug!(module, "{message}"),
            _ => tracing::trace!(module, "{message}"),
        }
    }

    async fn set_timer(&mut self, id: u32, after_ms: u32) {
        #[cfg(any(test, feature = "test-support"))]
        let after_ms = self.env.timer_cap.map_or(after_ms, |cap| after_ms.min(cap));
        if !self.timers.set(id, after_ms, &self.guest_events) {
            tracing::warn!(module = %self.env.name, "timer not set: {} timers are pending", limits::MAX_TIMERS);
        }
    }

    async fn session(&mut self, account: String, state: host::SessionState) {
        if account.len() > limits::MAX_EVENT_TEXT {
            tracing::warn!(module = %self.env.name, "session event dropped: account id over {} bytes", limits::MAX_EVENT_TEXT);
            return;
        }
        let state = match state {
            host::SessionState::Online => SessionState::Online,
            host::SessionState::Offline => SessionState::Offline,
            host::SessionState::AuthRequired => SessionState::AuthRequired,
        };
        self.env.events.send(HostEvent::Session { module: self.env.name.clone(), account, state }).await.ok();
    }

    async fn message_arrived(&mut self, msg: host::NewMessage) {
        if [&msg.account, &msg.conversation, &msg.message, &msg.sender].iter().any(|text| text.len() > limits::MAX_EVENT_TEXT) {
            tracing::warn!(module = %self.env.name, "message event dropped: a field is over {} bytes", limits::MAX_EVENT_TEXT);
            return;
        }
        let msg = NewMessage {
            module: self.env.name.clone(),
            account: msg.account,
            conversation: msg.conversation,
            message: msg.message,
            sender: msg.sender,
            own: msg.own,
            mentions_me: msg.mentions_me,
            direct: msg.direct,
        };
        self.env.events.send(HostEvent::MessageArrived(msg)).await.ok();
    }
}

impl From<net::HttpError> for http::HttpError {
    fn from(e: net::HttpError) -> Self {
        match e {
            net::HttpError::Blocked(s) => http::HttpError::Blocked(s),
            net::HttpError::Timeout => http::HttpError::Timeout,
            net::HttpError::TooLarge => http::HttpError::TooLarge,
            net::HttpError::Throttled(secs) => http::HttpError::Throttled(secs),
            net::HttpError::Network(s) => http::HttpError::Network(s),
        }
    }
}

impl From<types::Manifest> for Manifest {
    fn from(m: types::Manifest) -> Self {
        Manifest {
            name: m.name,
            version: m.version,
            platform: m.platform,
            hosts: m.hosts,
            sign_in_hosts: m.sign_in_hosts,
            wam: m.wam.map(|w| WamIdentity { client_id: w.client_id, scopes: w.scopes }),
            extra_tools: m
                .extra_tools
                .into_iter()
                .map(|t| ToolDecl { name: t.name, description: t.description, input_schema: t.input_schema, writes: t.writes })
                .collect(),
            media: m.media.map(|media| MediaAccess { peers: media.peers }),
        }
    }
}

impl From<types::AccountInfo> for AccountInfo {
    fn from(a: types::AccountInfo) -> Self {
        AccountInfo { id: a.id, display_name: a.display_name }
    }
}

impl From<types::Attachment> for Attachment {
    fn from(a: types::Attachment) -> Self {
        Attachment { file_name: a.file_name, content_type: a.content_type, data: a.data }
    }
}

impl From<types::Target> for Target {
    fn from(t: types::Target) -> Self {
        Target {
            conversation_title: t.conversation_title,
            participants: t.participants.into_iter().map(|p| Participant { id: p.id, display_name: p.display_name }).collect(),
            target_text: t.target_text,
        }
    }
}

impl From<types::ModuleError> for ModuleError {
    fn from(e: types::ModuleError) -> Self {
        match e {
            types::ModuleError::AuthRequired(s) => ModuleError::AuthRequired(s),
            types::ModuleError::Incompatible(s) => ModuleError::Incompatible(s),
            types::ModuleError::Platform(s) => ModuleError::Platform(s),
            types::ModuleError::InvalidArgs(s) => ModuleError::InvalidArgs(s),
            types::ModuleError::NotSupported(s) => ModuleError::NotSupported(s),
            types::ModuleError::Uncertain(s) => ModuleError::Uncertain(s),
        }
    }
}
