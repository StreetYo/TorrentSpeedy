// Без этого вместе с окном открывалась бы консоль.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod update;

use std::sync::Arc;

use serde::Serialize;
use tauri::{
    AppHandle, Manager, State, WindowEvent, Wry,
    ipc::Channel,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
use tauri_plugin_autostart::ManagerExt;
use torrentspeedy::{
    client::parse_hash,
    deploy::{self, HostKey, Server},
    engine::{
        Connected, Engine, Found, FoundServer, InstallRequest, QbStep, TorrentsView, View, data_dir,
    },
    i18n, log,
    relay::NetOptions,
    say,
    state::{ClientConfig, Store},
    t,
};
use update::{UpdateView, Updates};

/// С этим ключом программу запускает Windows при входе: окно сразу не показываем.
const HIDDEN: &str = "--hidden";
/// После обновления по кнопке окно нужно вернуть, даже если Windows запускала программу скрытой.
const SHOW: &str = "--show";
const INVITE_MINUTES: u64 = 60;

type App<'a> = State<'a, Arc<Engine>>;
type Answer<T> = Result<T, String>;

fn text(e: anyhow::Error) -> String {
    format!("{e:#}")
}

#[tauri::command(async)]
fn status(handle: AppHandle, app: App, updates: State<Updates>) -> Answer<Status> {
    let window = handle.get_webview_window("main");
    let visible = window.is_some_and(|w| w.is_visible().unwrap_or(false));
    let view = app.view(visible).map_err(text)?;
    let update = updates.view(&handle);
    Ok(Status {
        view,
        update,
        visible,
    })
}

#[derive(Serialize)]
struct Status {
    #[serde(flatten)]
    view: View,
    update: UpdateView,
    /// Окно открыто, есть смысл спрашивать раздачи у клиента.
    visible: bool,
}

#[tauri::command]
async fn check_update(handle: AppHandle) -> Answer<Option<String>> {
    update::check(&handle).await.map_err(|e| {
        say!(format!("{e:#}"));
        t!("не проверить обновления, попробуйте позже").to_string()
    })
}

#[tauri::command]
async fn install_update(handle: AppHandle) -> Answer<()> {
    update::install(&handle, SHOW).await.map_err(|e| {
        say!(format!("{e:#}"));
        t!("не обновить программу, попробуйте позже").to_string()
    })
}

/// Возвращает, ставить ли новые версии самостоятельно. `on` меняет настройку.
#[tauri::command(async)]
fn auto_update(app: App, on: Option<bool>) -> Answer<bool> {
    app.auto_update(on).map_err(text)
}

#[tauri::command]
async fn set_enabled(app: App<'_>, on: bool) -> Answer<()> {
    app.set_enabled(on).await.map_err(text)
}

#[derive(Serialize)]
struct Language {
    code: &'static str,
    all: Vec<(&'static str, &'static str)>,
    texts: &'static i18n::Texts,
}

/// Возвращает язык и переводы для окна. `new` меняет язык.
#[tauri::command(async)]
fn language(handle: AppHandle, app: App, new: Option<String>) -> Answer<Language> {
    if let Some(code) = new {
        app.set_language(&code).map_err(text)?;
        let menu = handle.state::<TrayMenu>();
        menu.translate().map_err(|e| e.to_string())?;
    }
    let (code, all, texts) = i18n::for_window();
    Ok(Language { code, all, texts })
}

struct TrayMenu {
    open: MenuItem<Wry>,
    exit: MenuItem<Wry>,
}

impl TrayMenu {
    fn translate(&self) -> tauri::Result<()> {
        self.open.set_text(t!("Открыть").to_string())?;
        self.exit.set_text(t!("Выйти").to_string())
    }
}

#[tauri::command(async)]
fn set_name(app: App, name: String) -> Answer<()> {
    app.set_name(&name).map_err(text)
}

/// Имя пользователя Windows как подсказка, её видно и можно исправить до сохранения.
#[tauri::command(async)]
fn suggested_name() -> String {
    std::env::var("USERNAME").unwrap_or_default()
}

/// Приглашение бесполезно при выключенной программе, поэтому включаем её.
#[tauri::command]
async fn invite(app: App<'_>, loader: bool) -> Answer<String> {
    app.set_enabled(true).await.map_err(text)?;
    app.invite(INVITE_MINUTES, loader).map_err(text)
}

#[tauri::command]
async fn enter_code(app: App<'_>, code: String) -> Answer<Option<String>> {
    let server = app.enter_code(&code).await.map_err(text)?;
    if server.is_none() {
        app.set_enabled(true).await.map_err(text)?;
    }
    Ok(server)
}

#[tauri::command(async)]
fn server_code(app: App, host: String) -> Answer<String> {
    app.server_code(&host).map_err(text)
}

#[tauri::command]
async fn check_server(app: App<'_>, host: String) -> Answer<()> {
    app.check_server(&host).await.map_err(text)
}

#[tauri::command]
async fn remove_server(app: App<'_>, host: String) -> Answer<()> {
    app.remove_server(&host).await.map_err(text)
}

#[tauri::command(async)]
fn ssh_keys() -> Vec<std::path::PathBuf> {
    deploy::find_keys()
}

#[tauri::command]
async fn server_key(address: String, port: u16) -> Answer<HostKey> {
    deploy::host_key(&address, port).await.map_err(text)
}

#[tauri::command(async)]
fn launch_client(app: App) -> Answer<()> {
    app.launch_client().map_err(text)
}

#[tauri::command]
async fn look_at_server(
    app: App<'_>,
    server: Server,
    fingerprint: String,
) -> Answer<Option<FoundServer>> {
    app.look_at_server(&server, &fingerprint)
        .await
        .map_err(text)
}

#[tauri::command]
async fn connect_server(
    app: App<'_>,
    server: Server,
    fingerprint: String,
    take_loader: bool,
    progress: Channel<String>,
) -> Answer<Connected> {
    let progress = |line| {
        let _ = progress.send(line);
    };
    app.connect_server(&server, &fingerprint, take_loader, progress)
        .await
        .map_err(text)
}

#[tauri::command]
async fn install_server(
    app: App<'_>,
    server: Server,
    fingerprint: String,
    what: InstallRequest,
    progress: Channel<String>,
) -> Answer<Connected> {
    let progress = |line| {
        let _ = progress.send(line);
    };
    app.install_server(&server, &fingerprint, &what, progress)
        .await
        .map_err(text)
}

#[tauri::command]
async fn torrents(app: App<'_>) -> Answer<TorrentsView> {
    app.torrents().await.map_err(text)
}

#[tauri::command(async)]
fn only_chosen(app: App, on: bool) -> Answer<()> {
    app.set_only_chosen(on).map_err(text)
}

#[tauri::command(async)]
fn choose_torrent(app: App, hash: String, on: bool) -> Answer<()> {
    app.choose_torrent(&hash, on).map_err(text)
}

#[tauri::command]
async fn load_through(app: App<'_>, loader: String, hash: String) -> Answer<()> {
    app.load_through(&loader, &hash).await.map_err(text)
}

#[tauri::command]
async fn unload(app: App<'_>, loader: String, hash: String) -> Answer<()> {
    app.unload(&loader, &hash).await.map_err(text)
}

#[tauri::command]
async fn set_access(app: App<'_>, loader: String, friend: String, on: bool) -> Answer<()> {
    app.set_access(&loader, &friend, on).await.map_err(text)
}

#[tauri::command(async)]
fn rename_friend(app: App, id: String, name: String) -> Answer<()> {
    app.rename_friend(&id, &name).map_err(text)
}

#[tauri::command(async)]
fn remove_friend(app: App, id: String) -> Answer<()> {
    app.remove_friend(&id).map(|_| ()).map_err(text)
}

#[tauri::command(async)]
fn find_clients(app: App) -> Vec<Found> {
    app.find_clients()
}

#[tauri::command]
async fn connect_qbittorrent(
    app: App<'_>,
    password: Option<String>,
    reset: bool,
) -> Answer<QbStep> {
    app.connect_qbittorrent(password, reset).await.map_err(text)
}

#[tauri::command]
async fn use_utorrent(app: App<'_>) -> Answer<()> {
    app.use_utorrent().await.map_err(text)
}

#[tauri::command]
async fn use_manual(app: App<'_>, port: u16, links: Vec<String>) -> Answer<()> {
    if port == 0 {
        return Err(t!("укажите порт от 1 до 65535").to_string());
    }
    let hashes = links
        .iter()
        .map(|l| parse_hash(l))
        .collect::<anyhow::Result<_>>()
        .map_err(text)?;
    app.set_client(ClientConfig::Manual { port, hashes })
        .await
        .map_err(text)
}

#[tauri::command(async)]
fn autostart(handle: AppHandle, app: App, on: Option<bool>) -> Answer<bool> {
    let auto = handle.autolaunch();
    if let Some(on) = on {
        if on { auto.enable() } else { auto.disable() }.map_err(|e| e.to_string())?;
        app.autostart_set().map_err(text)?;
    }
    auto.is_enabled().map_err(|e| e.to_string())
}

/// Включает автозапуск тем, кто поставил программу, когда он по умолчанию был выключен.
/// Новых пользователей об этом спрашивает первая настройка.
fn autostart_by_default(handle: &AppHandle, engine: &Engine) -> anyhow::Result<()> {
    // Копии для проверок и сборка разработчика сами себя в автозапуск не вписывают.
    if cfg!(debug_assertions) || std::env::var_os("TORRENTSPEEDY_DATA_DIR").is_some() {
        return Ok(());
    }
    let state = engine.store.load()?;
    if state.autostart_set || state.client.is_none() {
        return Ok(());
    }
    let auto = handle.autolaunch();
    if !auto.is_enabled()? && !autostart_was_touched(&handle.package_info().name) {
        auto.enable()?;
        engine.notice(
            t!("Теперь программа запускается вместе с Windows. Отключить это можно в настройках.")
                .to_string(),
        );
    }
    engine.autostart_set()
}

/// Эта запись остаётся в реестре, если автозапуск уже включали, а потом выключили в программе или в диспетчере задач.
fn autostart_was_touched(name: &str) -> bool {
    const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    let key = windows_registry::CURRENT_USER.open(KEY);
    key.and_then(|k| k.get_value(name)).is_ok()
}

#[tauri::command(async)]
fn report() -> String {
    log::report()
}

fn show(handle: &AppHandle) {
    if let Some(w) = handle.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn quit(handle: &AppHandle) {
    let handle = handle.clone();
    tauri::async_runtime::spawn(async move {
        // Друзья сразу увидят, что мы ушли, а не будут ждать обрыва.
        handle.state::<Arc<Engine>>().stop().await;
        handle.exit(0);
    });
}

fn setup(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::new(Store::open(data_dir()?)?, NetOptions::default())?;
    engine.start_language()?;
    let state = engine.store.load()?;
    if state.enabled && state.client.is_some() {
        let engine = engine.clone();
        // Ошибку запуска покажет окно, она остаётся в состоянии.
        tauri::async_runtime::spawn(async move { engine.start().await });
    }
    if let Err(e) = autostart_by_default(app.handle(), &engine) {
        say!(format!("{e:#}"));
    }
    app.manage(engine);
    app.manage(Updates::default());
    // Сборку разработчика не заменяем выпущенной версией.
    if !cfg!(debug_assertions) {
        tauri::async_runtime::spawn(update::watch(app.handle().clone()));
    }

    let open = MenuItem::with_id(app, "open", "", true, None::<&str>)?;
    let exit = MenuItem::with_id(app, "quit", "", true, None::<&str>)?;
    TrayIconBuilder::new()
        .icon(app.default_window_icon().ok_or("нет значка")?.clone())
        .tooltip("TorrentSpeedy")
        .menu(&Menu::with_items(app, &[&open, &exit])?)
        .show_menu_on_left_click(false)
        .on_menu_event(|handle, event| match event.id.as_ref() {
            "open" => show(handle),
            "quit" => quit(handle),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show(tray.app_handle());
            }
        })
        .build(app)?;
    let menu = TrayMenu { open, exit };
    menu.translate()?;
    app.manage(menu);

    // Обновление дописывает свой ключ в конец, поэтому важен последний.
    let start = std::env::args().rfind(|a| a == HIDDEN || a == SHOW);
    if start.is_none_or(|a| a == SHOW) {
        show(app.handle());
    }
    Ok(())
}

fn main() {
    let mut builder = tauri::Builder::default();
    // Отдельная папка данных бывает только при проверках, там нужны две копии сразу.
    if std::env::var_os("TORRENTSPEEDY_DATA_DIR").is_none() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|handle, _, _| {
            show(handle)
        }));
    }
    builder
        .plugin(tauri_plugin_autostart::init(
            Default::default(),
            Some(vec![HIDDEN]),
        ))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(setup)
        .on_window_event(|window, event| {
            // Закрытое окно не выключает ускорение: программа остаётся в трее.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            status,
            language,
            set_enabled,
            set_name,
            suggested_name,
            invite,
            enter_code,
            server_code,
            check_server,
            remove_server,
            ssh_keys,
            server_key,
            launch_client,
            look_at_server,
            connect_server,
            install_server,
            torrents,
            only_chosen,
            choose_torrent,
            load_through,
            unload,
            set_access,
            rename_friend,
            remove_friend,
            find_clients,
            connect_qbittorrent,
            use_utorrent,
            use_manual,
            autostart,
            check_update,
            install_update,
            auto_update,
            report
        ])
        .run(tauri::generate_context!())
        .expect("не запустить окно программы");
}
