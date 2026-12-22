// Без этого вместе с окном открывалась бы консоль.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Arc;

use tauri::{
    AppHandle, Manager, State, WindowEvent,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
use tauri_plugin_autostart::ManagerExt;
use torrentspeedy::{
    client::parse_hash,
    engine::{Engine, Found, QbStep, View, data_dir},
    log,
    relay::NetOptions,
    state::{ClientConfig, Store},
};

/// С этим ключом программу запускает Windows при входе: окно сразу не показываем.
const HIDDEN: &str = "--hidden";
const INVITE_MINUTES: u64 = 60;

type App<'a> = State<'a, Arc<Engine>>;
type Answer<T> = Result<T, String>;

fn text(e: anyhow::Error) -> String {
    format!("{e:#}")
}

#[tauri::command(async)]
fn status(app: App) -> Answer<View> {
    app.view().map_err(text)
}

#[tauri::command]
async fn set_enabled(app: App<'_>, on: bool) -> Answer<()> {
    app.set_enabled(on).await.map_err(text)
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
async fn invite(app: App<'_>) -> Answer<String> {
    app.set_enabled(true).await.map_err(text)?;
    app.invite(INVITE_MINUTES).map_err(text)
}

#[tauri::command]
async fn join(app: App<'_>, code: String) -> Answer<()> {
    app.join(&code, None).await.map_err(text)?;
    app.set_enabled(true).await.map_err(text)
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
        return Err("укажите порт от 1 до 65535".into());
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
fn autostart(handle: AppHandle, on: Option<bool>) -> Answer<bool> {
    let auto = handle.autolaunch();
    match on {
        Some(true) => auto.enable(),
        Some(false) => auto.disable(),
        None => Ok(()),
    }
    .and_then(|()| auto.is_enabled())
    .map_err(|e| e.to_string())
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
    let engine = Arc::new(Engine::new(
        Store::open(data_dir()?)?,
        NetOptions::default(),
    )?);
    let state = engine.store.load()?;
    if state.enabled && state.client.is_some() {
        let engine = engine.clone();
        // Ошибку запуска покажет окно, она остаётся в состоянии.
        tauri::async_runtime::spawn(async move { engine.start().await });
    }
    app.manage(engine);

    let open = MenuItem::with_id(app, "open", "Открыть", true, None::<&str>)?;
    let exit = MenuItem::with_id(app, "quit", "Выйти", true, None::<&str>)?;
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

    if !std::env::args().any(|a| a == HIDDEN) {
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
            set_enabled,
            set_name,
            suggested_name,
            invite,
            join,
            rename_friend,
            remove_friend,
            find_clients,
            connect_qbittorrent,
            use_utorrent,
            use_manual,
            autostart,
            report
        ])
        .run(tauri::generate_context!())
        .expect("не запустить окно программы");
}
