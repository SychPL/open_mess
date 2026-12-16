//! The tray icon and the window, on Tauri (WebView2). Closing the window destroys it and its
//! webview; the tray icon and the daemon stay until `Zakończ`. The window loads only the embedded
//! `ui/` folder and runs only the commands `capabilities/main.json` grants it.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, RunEvent, Url, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tokio::runtime::Runtime;

use open_mess_host::{SignInReply, SignInRequest};

use super::{Opener, UiState, sign_in_page};
use crate::i18n::{self, Lang};
use crate::{Error, approval};

/// The window's label; the capability file grants its commands to this label only.
const LABEL: &str = "main";
/// The tray icon's id.
const TRAY: &str = "open_mess";
/// The number of the next window built: each has its own, so a sign-in asked for by a window
/// closed meanwhile is told from one of the window open now, though both have the same label
/// (spec 2026-12-16-binary-websocket, 11).
static NEXT_WINDOW: AtomicU64 = AtomicU64::new(1);

pub(super) fn run(runtime: &Runtime, state: UiState, opener: Opener, quit: impl Future<Output = ()> + Send + 'static) -> Result<(), Error> {
    // Commands and Tauri's own tasks run on the daemon's runtime.
    tauri::async_runtime::set(runtime.handle().clone());
    // The webview's profile stays in the data folder (spec 8.4), not in a folder of its own.
    let profile = state.accounts.data_dir().join("webview");
    let pending = std::sync::Arc::clone(&state.pending);
    let sign_ins = state.sign_ins.clone();
    let ui_ready = std::sync::Arc::clone(&state.ui_ready);
    let app = tauri::Builder::default()
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            ipc::status,
            ipc::accounts,
            ipc::remove_account,
            ipc::modules,
            ipc::approve_module,
            ipc::set_module_enabled,
            ipc::rescan_modules,
            ipc::mcp_command,
            ipc::permissions,
            ipc::set_permissions,
            ipc::clear_permission_override,
            ipc::waiting,
            ipc::decide,
            ipc::sign_in_start,
            ipc::sign_in_request,
            ipc::sign_in_answer,
            ipc::sign_in_open_link,
            ipc::rules,
            ipc::put_rule,
            ipc::delete_rule,
            ipc::pick_program,
            ipc::channel_setup,
            ipc::update_status,
            ipc::check_update,
            ipc::install_update,
            ipc::cancel_update,
            ipc::set_auto_install,
            ipc::language,
            ipc::set_language,
            ipc::model_status,
            ipc::download_model,
            ipc::delete_model,
            ipc::recordings,
            ipc::set_recording_settings,
            ipc::show_transcript,
            ipc::delete_recording,
            ipc::delete_all_recordings,
            ipc::retry_recording,
            ipc::stop_recording,
            ipc::set_captions_settings,
            ipc::show_captions,
            ipc::stop_captions
        ])
        .build(tauri::generate_context!())
        .map_err(failed)?;
    tray(&app, profile.clone()).map_err(failed)?;
    let page_profile = profile.clone();

    let handle = app.handle().clone();
    runtime.spawn(async move {
        while let Some(request) = opener.next().await {
            let (app, profile, waiting) = (handle.clone(), profile.clone(), opener.take_waiting());
            // A request the event loop drops tells its caller that the window is not available.
            let _ = handle.run_on_main_thread(move || {
                let _ = request.send(open_window(&app, &profile, waiting));
            });
        }
    });
    // The page's "pending-changed" and "sign-in-request" events, sent by evaluating a line in the
    // page, so the window needs no event permissions.
    let (handle, mut changed) = (app.handle().clone(), pending.subscribe());
    runtime.spawn(async move {
        while changed.changed().await.is_ok() {
            dispatch(&handle, "pending-changed");
        }
    });
    let (handle, mut prompts, watched) = (app.handle().clone(), sign_ins.subscribe(), sign_ins.clone());
    runtime.spawn(async move {
        // The prompt whose sign-in page has a window.
        let mut page_open = None;
        while prompts.changed().await.is_ok() {
            dispatch(&handle, "sign-in-request");
            let page = match watched.shown() {
                Some((id, SignInRequest::OpenPage { module, url, redirect_prefix })) => Some((id, module, url, redirect_prefix)),
                _ => None,
            };
            if page.as_ref().map(|(id, ..)| *id) == page_open {
                continue;
            }
            // The prompt changed: its page's window goes, the new one's opens.
            if let Some(old) = page_open.take() {
                let app = handle.clone();
                let _ = handle.run_on_main_thread(move || sign_in_page::close(&app, old));
            }
            if let Some((id, module, url, prefix)) = page {
                page_open = Some(id);
                let (app, profile, sign_ins) = (handle.clone(), page_profile.clone(), watched.clone());
                let _ = handle.run_on_main_thread(move || {
                    if let Err(why) = sign_in_page::open(&app, &profile, id, &module, &url, &prefix) {
                        let _ = sign_ins.answer(id, SignInReply::Refused(why));
                    }
                });
            }
        }
    });
    let handle = app.handle().clone();
    runtime.spawn(async move {
        quit.await;
        handle.exit(0);
    });

    app.run_return(move |_, event| match event {
        // Tauri has finished its setup; the tray was made before the loop started.
        RunEvent::Ready => ui_ready.store(true, Ordering::SeqCst),
        // The last window closing asks to exit; only `Zakończ` and `quit` end the loop.
        RunEvent::ExitRequested { code: None, api, .. } => api.prevent_exit(),
        // The user closed a sign-in page: that sign-in is cancelled, if it still waits. (The
        // configuration window has a handler of its own: `open_window`.)
        RunEvent::WindowEvent { label, event: WindowEvent::Destroyed, .. } => {
            if let Some(page) = sign_in_page::page_of(&label) {
                sign_ins.page_closed(page);
            }
        }
        _ => {}
    });
    Ok(())
}

/// What shows the language once it changed (spec 2026-10-30-ui-languages, 4.5): the tray menu, the
/// titles of the open windows, the page (it reloads on `language-changed`) and the notifications'
/// names. Each only where it exists.
fn relabel<R: tauri::Runtime>(app: &AppHandle<R>, lang: Lang) {
    // ponytail: a menu or title that fails to change keeps the old language until the next change.
    refresh_tray(app);
    if let Some(window) = app.get_webview_window(LABEL) {
        let _ = window.set_title(title(lang));
    }
    sign_in_page::retitle(app, lang);
    dispatch(app, "language-changed");
    approval::rename(lang);
}

/// The window's title.
fn title(lang: Lang) -> &'static str {
    lang.pick("open_mess - ustawienia", "open_mess - settings")
}

/// Sends an event to the page, if the window is open.
fn dispatch<R: tauri::Runtime>(app: &AppHandle<R>, event: &str) {
    if let Some(window) = app.get_webview_window(LABEL) {
        // ponytail: a page that misses one refreshes on the next change or when shown.
        let _ = window.eval(format!("window.dispatchEvent(new Event('{event}'))"));
    }
}

fn failed(err: tauri::Error) -> Error {
    Error::Ui(err.to_string())
}

/// The commands: commands.rs behind Tauri's IPC, with the arguments named as in Rust. Each one is
/// listed in build.rs and granted in capabilities/main.json.
mod ipc {
    // The glue `tauri::command` generates uses unreachable!; nothing written here does.
    #![allow(clippy::unreachable)]

    use tauri::{AppHandle, State};

    use crate::ui::UiState;
    use crate::ui::commands::{
        self, AccountDto, AnswerDto, ChannelSetupDto, LanguageDto, McpCommandsDto, ModuleDto, PermissionsDto, PreviewDto, RuleDto, RuleViewDto,
        SignInPromptDto, StatusDto,
    };
    use crate::update::service::UpdateView;

    #[tauri::command(rename_all = "snake_case")]
    pub async fn status(state: State<'_, UiState>) -> Result<StatusDto, String> {
        commands::status(&state)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn accounts(state: State<'_, UiState>) -> Result<Vec<AccountDto>, String> {
        commands::accounts(&state)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn remove_account(state: State<'_, UiState>, id: String) -> Result<(), String> {
        commands::remove_account(&state, &id).await
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn modules(state: State<'_, UiState>) -> Result<Vec<ModuleDto>, String> {
        commands::modules(&state)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn approve_module(state: State<'_, UiState>, name: String, file_sha256: String, manifest_sha256: String) -> Result<(), String> {
        commands::approve_module(&state, &name, &file_sha256, &manifest_sha256).await
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn set_module_enabled(state: State<'_, UiState>, name: String, enabled: bool) -> Result<(), String> {
        commands::set_module_enabled(&state, &name, enabled).await
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn rescan_modules(state: State<'_, UiState>) -> Result<(), String> {
        commands::rescan_modules(&state).await
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn mcp_command(state: State<'_, UiState>) -> Result<McpCommandsDto, String> {
        Ok(commands::mcp_command(&state))
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn permissions(state: State<'_, UiState>, account: String) -> Result<PermissionsDto, String> {
        commands::permissions(&state, &account)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn set_permissions(
        state: State<'_, UiState>,
        account: String,
        conversation: Option<String>,
        read: bool,
        write: String,
    ) -> Result<(), String> {
        commands::set_permissions(&state, &account, conversation, read, &write)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn clear_permission_override(state: State<'_, UiState>, account: String, conversation: String) -> Result<(), String> {
        commands::clear_permission_override(&state, &account, &conversation)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn waiting(state: State<'_, UiState>) -> Result<Vec<PreviewDto>, String> {
        Ok(commands::waiting(&state))
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn decide(state: State<'_, UiState>, action: String, approve: bool) -> Result<String, String> {
        commands::decide(&state, &action, approve).await
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn sign_in_start(
        state: State<'_, UiState>,
        module: String,
        account: Option<String>,
        window_generation: String,
    ) -> Result<AccountDto, String> {
        commands::sign_in_start_in_window(&state, &window_generation, &module, account.as_deref()).await
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn sign_in_request(state: State<'_, UiState>) -> Result<Option<SignInPromptDto>, String> {
        Ok(commands::sign_in_request(&state))
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn sign_in_answer(state: State<'_, UiState>, request_id: u64, reply: AnswerDto) -> Result<(), String> {
        commands::sign_in_answer(&state, request_id, reply)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn sign_in_open_link(state: State<'_, UiState>, request_id: u64) -> Result<(), String> {
        commands::sign_in_open_link(&state, request_id)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn rules(state: State<'_, UiState>) -> Result<Vec<RuleViewDto>, String> {
        commands::rules(&state)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn put_rule(state: State<'_, UiState>, rule: RuleDto) -> Result<Option<String>, String> {
        commands::put_rule(&state, rule)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn delete_rule(state: State<'_, UiState>, id: String) -> Result<(), String> {
        commands::delete_rule(&state, &id)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn pick_program() -> Result<Option<String>, String> {
        commands::pick_program().await
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn channel_setup(state: State<'_, UiState>) -> Result<ChannelSetupDto, String> {
        commands::channel_setup(&state)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn update_status(state: State<'_, UiState>) -> Result<UpdateView, String> {
        commands::update_status(&state)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn check_update(state: State<'_, UiState>) -> Result<(), String> {
        commands::check_update(&state)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn install_update(state: State<'_, UiState>) -> Result<(), String> {
        commands::install_update(&state)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn cancel_update(state: State<'_, UiState>) -> Result<(), String> {
        commands::cancel_update(&state)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn model_status(state: State<'_, UiState>) -> Result<crate::recording::model::ModelView, String> {
        commands::model_status(&state)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn download_model(state: State<'_, UiState>) -> Result<(), String> {
        commands::download_model(&state)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn delete_model(state: State<'_, UiState>) -> Result<(), String> {
        commands::delete_model(&state)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn recordings(state: State<'_, UiState>) -> Result<commands::RecordingsDto, String> {
        commands::recordings(&state)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn set_recording_settings(state: State<'_, UiState>, auto: bool, microphone: bool, language: String) -> Result<(), String> {
        commands::set_recording_settings(&state, auto, microphone, &language)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn show_transcript(state: State<'_, UiState>, id: String) -> Result<Vec<commands::CueDto>, String> {
        commands::show_transcript(&state, &id)
    }

    // Deleting waits for a transcription to stop: off the async workers.
    #[tauri::command(rename_all = "snake_case")]
    pub async fn delete_recording(state: State<'_, UiState>, id: String) -> Result<(), String> {
        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(commands::delete_recording(&state, &id)))
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn delete_all_recordings(state: State<'_, UiState>) -> Result<(), String> {
        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(commands::delete_all_recordings(&state)))
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn set_captions_settings(state: State<'_, UiState>, auto: bool, language: String) -> Result<(), String> {
        commands::set_captions_settings(&state, auto, &language).await
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn show_captions(state: State<'_, UiState>, id: String) -> Result<commands::CaptionsDto, String> {
        commands::show_captions(&state, &id)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn stop_captions(state: State<'_, UiState>, id: Option<String>) -> Result<(), String> {
        commands::stop_captions(&state, id.as_deref()).await
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn retry_recording(state: State<'_, UiState>, id: String) -> Result<(), String> {
        commands::retry_recording(&state, &id)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn stop_recording(state: State<'_, UiState>) -> Result<(), String> {
        tokio::task::block_in_place(|| commands::stop_recording(&state))
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn set_auto_install(state: State<'_, UiState>, on: bool) -> Result<(), String> {
        commands::set_auto_install(&state, on)
    }

    #[tauri::command(rename_all = "snake_case")]
    pub async fn language(state: State<'_, UiState>) -> Result<LanguageDto, String> {
        Ok(commands::language(&state))
    }

    /// Returns the language now, `pl` or `en`; the page reloads in it.
    #[tauri::command(rename_all = "snake_case")]
    pub async fn set_language(app: AppHandle, state: State<'_, UiState>, setting: String) -> Result<&'static str, String> {
        let (lang, changed) = commands::set_language(&state, &setting)?;
        if changed {
            super::relabel(&app, lang);
        }
        Ok(lang.code())
    }
}

/// The tray menu in `lang`; while a call is recorded it can stop it (spec
/// 2026-10-28-local-transcription, 4.2), and while calls' captions are kept it says how many and
/// stops them all (spec 2026-11-04-captions-archive, 4.7). Its items are told apart by id, never
/// by label.
fn tray_menu<R: tauri::Runtime, M: Manager<R>>(manager: &M, lang: Lang, recording: bool, captions: usize) -> tauri::Result<Menu<R>> {
    let open = MenuItem::with_id(manager, "open", lang.pick("Otwórz ustawienia", "Open settings"), true, None::<&str>)?;
    let stop = MenuItem::with_id(manager, "stop_recording", lang.pick("Zatrzymaj nagrywanie", "Stop recording"), true, None::<&str>)?;
    let kept = match lang {
        Lang::Pl => format!("Zapisuję napisy: {captions} {}", crate::i18n::plural_pl(captions, "rozmowa", "rozmowy", "rozmów")),
        Lang::En => format!("Keeping captions: {captions} {}", if captions == 1 { "call" } else { "calls" }),
    };
    let kept = MenuItem::with_id(manager, "captions", kept, false, None::<&str>)?;
    let stop_all = MenuItem::with_id(manager, "stop_captions", lang.pick("Zatrzymaj wszystkie", "Stop all"), true, None::<&str>)?;
    let quit = MenuItem::with_id(manager, "quit", lang.pick("Zakończ", "Quit"), true, None::<&str>)?;
    let mut items: Vec<&dyn tauri::menu::IsMenuItem<R>> = vec![&open];
    if recording {
        items.push(&stop);
    }
    if captions > 0 {
        items.extend([&kept as &dyn tauri::menu::IsMenuItem<R>, &stop_all]);
    }
    items.push(&quit);
    Menu::with_items(manager, &items)
}

/// The tray's tooltip, which says while a call is recorded or its captions kept.
fn tray_tooltip(lang: Lang, recording: bool, captions: usize) -> &'static str {
    match (recording, captions > 0) {
        (true, _) => lang.pick("open_mess - nagrywanie", "open_mess - recording"),
        (false, true) => lang.pick("open_mess - zapis napisów", "open_mess - keeping captions"),
        (false, false) => "open_mess",
    }
}

/// Whether a call is recorded, and the calls whose captions are kept, as the tray shows them.
static TRAY_RECORDING: AtomicBool = AtomicBool::new(false);
static TRAY_CAPTIONS: AtomicUsize = AtomicUsize::new(0);

/// Redraws the tray's menu and tooltip on the main thread, in the language and the recording state
/// of that moment. Nobody waits for it and no lock is held across it (the recorder calls its
/// indicator under its own lock, while the main thread may be relabelling), and the last redraw
/// always shows the latest state.
fn refresh_tray<R: tauri::Runtime>(app: &AppHandle<R>) {
    let handle = app.clone();
    // ponytail: a menu or tooltip that fails to change keeps the old one until the next change.
    let _ = app.run_on_main_thread(move || {
        let (lang, recording, captions) = (i18n::current(), TRAY_RECORDING.load(Ordering::SeqCst), TRAY_CAPTIONS.load(Ordering::SeqCst));
        if let (Some(tray), Ok(menu)) = (handle.tray_by_id(TRAY), tray_menu(&handle, lang, recording, captions)) {
            let _ = tray.set_menu(Some(menu));
            let _ = tray.set_tooltip(Some(tray_tooltip(lang, recording, captions)));
        }
    });
}

fn tray(app: &tauri::App, profile: PathBuf) -> tauri::Result<()> {
    let menu = tray_menu(app, i18n::current(), false, 0)?;
    let on_click = profile.clone();
    let mut tray = TrayIconBuilder::with_id(TRAY)
        .tooltip("open_mess")
        .menu(&menu)
        .show_menu_on_left_click(false)
        // ponytail: a window the tray fails to open is reported once a log sink exists; `om config`
        // reports it now.
        .on_menu_event(move |app, event| match event.id().as_ref() {
            "open" => drop(open_window(app, &profile, false)),
            "stop_recording" => {
                if let Some(recorder) = &app.state::<UiState>().recorder {
                    recorder.stop(crate::recording::recorder::By::Owner, false, None);
                }
            }
            "stop_captions" => {
                if let Some(archiver) = &app.state::<UiState>().captions {
                    archiver.stop_all_soon();
                }
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(move |tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                drop(open_window(tray.app_handle(), &on_click, false));
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    if let Some(recorder) = &app.state::<UiState>().recorder {
        let handle = app.handle().clone();
        recorder.set_indicator(Box::new(move |recording| {
            TRAY_RECORDING.store(recording, Ordering::SeqCst);
            refresh_tray(&handle);
        }));
    }
    if let Some(archiver) = &app.state::<UiState>().captions {
        let handle = app.handle().clone();
        archiver.set_indicator(Box::new(move |captions| {
            TRAY_CAPTIONS.store(captions, Ordering::SeqCst);
            refresh_tray(&handle);
        }));
    }
    Ok(())
}

/// Opens the window, or brings the open one to the front. On the main thread, so two requests
/// never make two windows.
/// Opens the window, or raises the open one; `waiting`: on the list of actions waiting for
/// approval. (A new window starts on that list anyway while any wait.)
fn open_window<R: tauri::Runtime>(app: &AppHandle<R>, profile: &Path, waiting: bool) -> Result<(), String> {
    // Windows's language may have changed since the daemon started (spec 2026-10-30-ui-languages, 4.5).
    let lang = match app.try_state::<UiState>() {
        Some(state) => {
            let (lang, changed) = i18n::apply_language(&state.accounts.store());
            if changed {
                relabel(app, lang);
            }
            lang
        }
        None => i18n::current(),
    };
    if let Some(window) = app.get_webview_window(LABEL) {
        // A window that cannot be raised is still open.
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        if waiting {
            dispatch(app, "show-waiting");
        }
        return Ok(());
    }
    let generation = NEXT_WINDOW.fetch_add(1, Ordering::SeqCst);
    let window = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("index.html".into()))
        .title(title(lang))
        .inner_size(960.0, 680.0)
        .min_inner_size(640.0, 420.0)
        .data_directory(profile.to_path_buf())
        .initialization_script(generation_script(generation))
        .on_navigation(own_page)
        .build()
        .map_err(|err| format!("the window did not open: {err}"))?;
    if let Some(state) = app.try_state::<UiState>() {
        // The WAM dialog of a sign-in opens over this window.
        state.sign_ins.window_opened(generation, window.hwnd().ok().map(|hwnd| hwnd.0 as isize));
        // Nobody can answer what the closed window showed. The handler is this window's own: the
        // event of a window closed earlier never closes the one opened since.
        let sign_ins = state.sign_ins.clone();
        window.on_window_event(move |event| {
            if let WindowEvent::Destroyed = event {
                sign_ins.window_closed(generation);
            }
        });
    }
    Ok(())
}

/// Tells the page its window's number, which it sends back when it starts a sign-in (app.js).
fn generation_script(generation: u64) -> String {
    format!("window.__OPEN_MESS_WINDOW__ = \"{generation}\";")
}

/// The embedded pages only: the window never goes to a remote address.
fn own_page(url: &Url) -> bool {
    match url.scheme() {
        "tauri" => true,
        "http" | "https" => url.host_str() == Some("tauri.localhost"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_open_focuses() {
        let app = tauri::test::mock_app();
        let profile = tempfile::tempdir().unwrap();
        open_window(app.handle(), profile.path(), false).unwrap();
        // Raised on the list of waiting actions, as the notice that several wait asks.
        open_window(app.handle(), profile.path(), true).unwrap();
        assert_eq!(app.webview_windows().len(), 1);
        assert!(app.get_webview_window(LABEL).is_some());
    }

    #[test]
    fn tray_and_window_follow_the_language() {
        let app = tauri::test::mock_app();
        for (lang, open, quit) in [(Lang::Pl, "Otwórz ustawienia", "Zakończ"), (Lang::En, "Open settings", "Quit")] {
            let menu = tray_menu(app.handle(), lang, false, 0).unwrap();
            let items: Vec<(String, String)> =
                menu.items().unwrap().iter().filter_map(|item| item.as_menuitem().map(|item| (item.id().0.clone(), item.text().unwrap()))).collect();
            assert_eq!(items, [("open".to_string(), open.to_string()), ("quit".to_string(), quit.to_string())]);
        }
        // While a call is recorded the menu can stop it, in the language too.
        for (lang, stop) in [(Lang::Pl, "Zatrzymaj nagrywanie"), (Lang::En, "Stop recording")] {
            let menu = tray_menu(app.handle(), lang, true, 0).unwrap();
            let items: Vec<String> = menu.items().unwrap().iter().filter_map(|item| item.as_menuitem().map(|item| item.text().unwrap())).collect();
            assert_eq!(items.get(1).map(String::as_str), Some(stop));
        }
        assert_eq!((tray_tooltip(Lang::Pl, true, 0), tray_tooltip(Lang::En, true, 0)), ("open_mess - nagrywanie", "open_mess - recording"));
        // While calls' captions are kept, also without a recording, the menu says how many and
        // stops them all (spec 2026-11-04-captions-archive, 4.7).
        let menu = tray_menu(app.handle(), Lang::Pl, false, 2).unwrap();
        let items: Vec<(String, String, bool)> = menu
            .items()
            .unwrap()
            .iter()
            .filter_map(|item| item.as_menuitem().map(|item| (item.id().0.clone(), item.text().unwrap(), item.is_enabled().unwrap())))
            .collect();
        assert_eq!(
            items,
            [
                ("open".to_string(), "Otwórz ustawienia".to_string(), true),
                ("captions".to_string(), "Zapisuję napisy: 2 rozmowy".to_string(), false),
                ("stop_captions".to_string(), "Zatrzymaj wszystkie".to_string(), true),
                ("quit".to_string(), "Zakończ".to_string(), true),
            ]
        );
        assert_eq!(tray_tooltip(Lang::En, false, 1), "open_mess - keeping captions");
        assert_eq!((title(Lang::Pl), title(Lang::En)), ("open_mess - ustawienia", "open_mess - settings"));
        // With the window open (no tray in the mock): its title and its page are told.
        let profile = tempfile::tempdir().unwrap();
        open_window(app.handle(), profile.path(), false).unwrap();
        relabel(app.handle(), Lang::En);
        assert_eq!(app.webview_windows().len(), 1);
    }

    #[test]
    fn every_window_has_its_own_number() {
        // A decimal string, as `SignIns::begin_in_window` reads it and app.js sends it.
        assert_eq!(generation_script(7), "window.__OPEN_MESS_WINDOW__ = \"7\";");
        assert!(include_str!("../../ui/app.js").contains("window_generation: window.__OPEN_MESS_WINDOW__"));
        let app = tauri::test::mock_app();
        let profile = tempfile::tempdir().unwrap();
        // A window built with the script takes a number (other tests' windows take theirs too).
        let before = NEXT_WINDOW.load(Ordering::SeqCst);
        open_window(app.handle(), profile.path(), false).unwrap();
        assert!(NEXT_WINDOW.load(Ordering::SeqCst) > before);
    }

    #[test]
    fn window_stays_on_its_own_pages() {
        let page = |url: &str| own_page(&Url::parse(url).unwrap());
        assert!(page("http://tauri.localhost/index.html"));
        assert!(page("https://tauri.localhost/app.js"));
        assert!(page("tauri://localhost/index.html"));
        assert!(!page("https://login.microsoftonline.com/"));
        assert!(!page("http://tauri.localhost.example.com/"));
        assert!(!page("file:///C:/Windows/win.ini"));
    }
}
