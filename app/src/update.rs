//! Обновление программы с GitHub. Подпись проверяет `tauri-plugin-updater`, без неё установка не начнётся.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use serde::Serialize;
use tauri::{AppHandle, Manager};
use tauri_plugin_updater::{Update, UpdaterExt};
use torrentspeedy::{engine::Engine, say, t};

use crate::{HIDDEN, SHOW};

const FIRST_CHECK: Duration = Duration::from_secs(15);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
const IDLE_CHECK: Duration = Duration::from_secs(60);
/// Служебные сообщения идут и без обмена, их не считаем.
const IDLE_BYTES: u64 = 1024 * 1024;

#[derive(Default)]
pub struct Updates {
    found: Mutex<Option<Update>>,
    /// Скачано процентов, если обновление уже началось.
    progress: Mutex<Option<u8>>,
    installing: tokio::sync::Mutex<()>,
}

#[derive(Serialize)]
pub struct UpdateView {
    current: String,
    available: Option<String>,
    progress: Option<u8>,
}

impl Updates {
    pub fn view(&self, app: &AppHandle) -> UpdateView {
        UpdateView {
            current: app.package_info().version.to_string(),
            available: self.version(),
            progress: *self.progress.lock().unwrap(),
        }
    }

    fn version(&self) -> Option<String> {
        self.found
            .lock()
            .unwrap()
            .as_ref()
            .map(|u| u.version.clone())
    }
}

/// Возвращает новую версию, если она вышла.
pub async fn check(app: &AppHandle) -> Result<Option<String>> {
    find(app, SHOW)
        .await
        .context(t!("не проверить обновления"))?;
    Ok(app.state::<Updates>().version())
}

async fn find(app: &AppHandle, start_with: &str) -> Result<()> {
    let updater = app
        .updater_builder()
        // Установщик передаст этот ключ новой версии.
        .installer_arg(start_with)
        .configure_client(|c| {
            c.connect_timeout(Duration::from_secs(20))
                .read_timeout(Duration::from_secs(30))
        })
        .build()?;
    let found = updater.check().await?;
    *app.state::<Updates>().found.lock().unwrap() = found;
    Ok(())
}

/// Скачивает новую версию и перезапускает программу. При успехе не возвращается.
pub async fn install(app: &AppHandle, start_with: &str) -> Result<()> {
    let updates = app.state::<Updates>();
    let _one = updates
        .installing
        .try_lock()
        .context(t!("обновление уже идёт"))?;
    *updates.progress.lock().unwrap() = Some(0);
    let result = download_and_install(app, start_with).await;
    *updates.progress.lock().unwrap() = None;
    result.context(t!("не обновить программу"))
}

async fn download_and_install(app: &AppHandle, start_with: &str) -> Result<()> {
    let updates = app.state::<Updates>();
    // За это время могла выйти версия новее.
    find(app, start_with).await?;
    let update = updates.found.lock().unwrap().clone();
    let update = update.context(t!("новой версии уже нет"))?;
    let mut done = 0;
    let on_chunk = |size: usize, total: Option<u64>| {
        done += size as u64;
        if let Some(total) = total.filter(|t| *t > 0) {
            *updates.progress.lock().unwrap() = Some((done * 100 / total).min(100) as u8);
        }
    };
    let installer = update.download(on_chunk, || {}).await?;

    say!(t!(
        "Обновляю программу до версии {version}.",
        version = update.version
    ));
    let engine = app.state::<Arc<Engine>>();
    let was_running = engine.is_running();
    engine.stop().await;
    let result = update.install(installer);
    if was_running {
        // Ошибку запуска покажет окно.
        let _ = engine.start().await;
    }
    Ok(result?)
}

/// Проверяет обновления, пока программа работает. Сам ставит их, только когда никому не мешает.
pub async fn watch(app: AppHandle) {
    tokio::time::sleep(FIRST_CHECK).await;
    loop {
        match check(&app).await {
            Ok(Some(version)) => say!(t!("Вышла версия {version}.", version)),
            Ok(None) => {}
            Err(e) => say!(format!("{e:#}")),
        }
        let next = tokio::time::Instant::now() + CHECK_EVERY;
        while tokio::time::Instant::now() < next {
            let before = app.state::<Arc<Engine>>().traffic();
            tokio::time::sleep(IDLE_CHECK).await;
            let ready = app.state::<Updates>().version().is_some() && may_restart(&app, before);
            if ready && let Err(e) = install(&app, HIDDEN).await {
                say!(format!("{e:#}"));
                break;
            }
        }
        tokio::time::sleep_until(next).await;
    }
}

fn may_restart(app: &AppHandle, traffic_before: u64) -> bool {
    let engine = app.state::<Arc<Engine>>();
    let auto = engine.store.load().is_ok_and(|s| !s.manual_update);
    let window = app.get_webview_window("main");
    let hidden = window.is_some_and(|w| !w.is_visible().unwrap_or(true));
    let idle = engine.traffic().saturating_sub(traffic_before) < IDLE_BYTES;
    auto && hidden && idle && !engine.is_installing_server()
}
