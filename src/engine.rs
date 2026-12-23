//! Включение и выключение ускорения. Этим пользуются и окно, и консольная программа.

use std::{
    fs::File,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use iroh::{EndpointId, SecretKey};
use serde::Serialize;
use tokio::task::JoinHandle;

use crate::{
    client::{NotRunning, Qbittorrent, TorrentClient, WrongPassword, save_password},
    deploy,
    net::{FriendStatus, Node, RelayState},
    relay::{self, NetOptions, Relay},
    say,
    setup::{QbHome, utorrent_dir},
    state::{ClientConfig, DEFAULT_NAME, InviteCode, State, Store, clean_name, now},
};

/// Второй запуск, пока первый ещё стартует, только показал бы лишнее окно.
const LAUNCH_PAUSE: Duration = Duration::from_secs(20);

pub struct Engine {
    pub store: Store,
    key: SecretKey,
    opts: NetOptions,
    running: Mutex<Option<Running>>,
    /// Включение, выключение и перезапуск идут строго по очереди.
    switch: tokio::sync::Mutex<()>,
    installing_server: tokio::sync::Mutex<()>,
    error: Mutex<Option<String>>,
    launched: Mutex<Option<Instant>>,
}

struct Running {
    node: Arc<Node>,
    task: JoinHandle<()>,
    _lock: File,
}

#[derive(Serialize)]
pub struct View {
    name: String,
    running: bool,
    error: Option<String>,
    client: Option<ClientView>,
    friends: Vec<FriendView>,
    /// Свои серверы, по имени.
    servers: Vec<String>,
    server_state: RelayState,
    notices: Vec<String>,
}

#[derive(Serialize)]
struct ClientView {
    kind: &'static str,
    /// Для клиента без API: порт и раздачи, которые указал пользователь.
    port: u16,
    hashes: Vec<String>,
    torrents: Option<usize>,
    error: Option<String>,
}

#[derive(Serialize)]
struct FriendView {
    id: String,
    name: String,
    pending: bool,
    #[serde(flatten)]
    status: FriendStatus,
}

#[derive(Serialize)]
pub struct Found {
    kind: &'static str,
    running: bool,
}

/// Что делать пользователю дальше при подключении qBittorrent.
#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QbStep {
    /// Нужно закрыть qBittorrent, чтобы изменить его настройки.
    Close,
    /// qBittorrent запускается.
    Starting,
    /// Web API уже включён, нужен его пароль.
    Password,
    Ready,
}

impl Engine {
    pub fn new(store: Store, opts: NetOptions) -> Result<Self> {
        Ok(Self {
            key: store.secret_key()?,
            store,
            opts,
            running: Mutex::default(),
            switch: Default::default(),
            installing_server: Default::default(),
            error: Mutex::default(),
            launched: Mutex::default(),
        })
    }

    pub fn id(&self) -> EndpointId {
        self.key.public()
    }

    fn node(&self) -> Option<Arc<Node>> {
        self.running
            .lock()
            .unwrap()
            .as_ref()
            .map(|r| r.node.clone())
    }

    pub async fn start(&self) -> Result<()> {
        let _switch = self.switch.lock().await;
        let result = self.start_inner().await;
        *self.error.lock().unwrap() = result.as_ref().err().map(|e| format!("{e:#}"));
        result
    }

    async fn start_inner(&self) -> Result<()> {
        if self.node().is_some() {
            return Ok(());
        }
        let lock = self.store.lock_run()?;
        let state = self.store.load()?;
        let config = state.client.context("сначала выберите торрент-клиент")?;
        let client = TorrentClient::new(&config)?;
        let endpoint = relay::bind_endpoint(self.key.clone(), &state.relays, self.opts).await?;
        let node = Node::new(endpoint, self.store.clone(), client);
        let task = tokio::spawn({
            let node = node.clone();
            async move {
                tokio::join!(node.clone().run(), relay::guard(&node, &state.relays));
            }
        });
        say!("Ускорение включено.");
        *self.running.lock().unwrap() = Some(Running {
            node,
            task,
            _lock: lock,
        });
        Ok(())
    }

    pub async fn stop(&self) {
        let _switch = self.switch.lock().await;
        self.stop_inner().await;
        *self.error.lock().unwrap() = None;
    }

    async fn stop_inner(&self) {
        let running = self.running.lock().unwrap().take();
        if let Some(r) = running {
            r.task.abort();
            let _ = r.task.await;
            r.node.shutdown().await;
            say!("Ускорение выключено.");
        }
    }

    /// Применяет новый клиент или relay, если ускорение включено.
    pub async fn restart(&self) -> Result<()> {
        let _switch = self.switch.lock().await;
        if self.node().is_none() && self.error.lock().unwrap().is_none() {
            return Ok(());
        }
        self.stop_inner().await;
        let result = self.start_inner().await;
        *self.error.lock().unwrap() = result.as_ref().err().map(|e| format!("{e:#}"));
        result
    }

    /// Переключатель в окне: запоминается до следующего запуска.
    pub async fn set_enabled(&self, on: bool) -> Result<()> {
        self.store.update(|s| {
            s.enabled = on;
            Ok(())
        })?;
        if on {
            self.start().await
        } else {
            self.stop().await;
            Ok(())
        }
    }

    pub fn set_name(&self, name: &str) -> Result<()> {
        self.store.update(|s| {
            s.name = clean_name(name);
            Ok(())
        })
    }

    pub fn invite(&self, minutes: u64) -> Result<String> {
        self.store
            .update(|s| s.create_invite(self.id(), minutes * 60, now()))
    }

    pub async fn join(&self, code: &str, name: Option<&str>) -> Result<()> {
        let code = InviteCode::decode(code)?;
        // Друг удалил нас и теперь зовёт снова: начинаем с чистой записи.
        let again = self.node().is_some_and(|n| n.friend_status(code.id).denied);
        let new_relay = self.store.update(|s| {
            if again {
                s.remove_friend(&code.id.to_string());
            }
            s.join(code, self.id(), name.unwrap_or(DEFAULT_NAME), now())
        })?;
        if new_relay || again {
            self.restart().await?;
        }
        Ok(())
    }

    /// Код от друга: приглашение или сервер. Возвращает имя сервера, если это был он.
    pub async fn enter_code(&self, text: &str) -> Result<Option<String>> {
        ensure!(
            relay::is_code(text) || InviteCode::is_code(text),
            "это не код от друга, он начинается с TS2- или TSR1-"
        );
        if relay::is_code(text) {
            return self.add_server(text).await.map(Some);
        }
        self.join(text, None).await.map(|()| None)
    }

    pub async fn add_server(&self, code: &str) -> Result<String> {
        let relay = Relay::decode(code)?;
        let host = relay.host();
        self.save_server(relay).await?;
        Ok(host)
    }

    async fn save_server(&self, relay: Relay) -> Result<()> {
        let changed = self.store.update(|s| {
            let changed = !s.relays.contains(&relay);
            s.add_relay(relay);
            Ok(changed)
        })?;
        if changed {
            self.restart().await?;
        }
        Ok(())
    }

    fn server(&self, host: &str) -> Result<Relay> {
        let relays = self.store.load()?.relays;
        let found = relays.into_iter().find(|r| r.host() == host);
        found.context("такого сервера нет")
    }

    pub fn is_installing_server(&self) -> bool {
        self.installing_server.try_lock().is_err()
    }

    pub fn server_code(&self, host: &str) -> Result<String> {
        Ok(self.server(host)?.encode())
    }

    pub async fn check_server(&self, host: &str) -> Result<()> {
        relay::check(&self.server(host)?).await
    }

    /// Только забывает сервер, на самом сервере ничего не меняется.
    pub async fn remove_server(&self, host: &str) -> Result<()> {
        self.server(host)?;
        self.store.update(|s| {
            s.relays.retain(|r| r.host() != host);
            Ok(())
        })?;
        self.restart().await
    }

    /// Ставит relay на сервер пользователя. Доступ к серверу нигде не сохраняется.
    pub async fn install_server(
        &self,
        server: &deploy::Server,
        fingerprint: &str,
        host: &str,
        email: &str,
        progress: impl Fn(&str),
    ) -> Result<String> {
        let _busy = self.installing_server.lock().await;
        let known = self.server(&host.trim().to_ascii_lowercase()).ok();
        let relay =
            deploy::install(server, fingerprint, host, email.trim(), known, &progress).await?;
        progress("Проверяю связь с этого компьютера...");
        relay::check(&relay).await.context(
            "сервер установлен, но отсюда недоступен. Проверьте, что в панели хостера \
             открыты порты 443/tcp и 7842/udp, и попробуйте ещё раз",
        )?;
        let host = relay.host();
        say!("{host}: сервер установлен.");
        self.save_server(relay).await?;
        Ok(host)
    }

    pub fn remove_friend(&self, who: &str) -> Result<String> {
        let removed = self.store.update(|s| Ok(s.remove_friend(who)))?;
        Ok(removed.context("такого друга нет")?.name)
    }

    pub fn rename_friend(&self, id: &str, name: &str) -> Result<()> {
        let id = id.parse().ok().context("неверный ключ друга")?;
        self.store.update(|s| {
            s.rename_friend(id, name);
            Ok(())
        })
    }

    pub async fn set_client(&self, config: ClientConfig) -> Result<()> {
        TorrentClient::new(&config)?;
        self.store.update(|s| {
            s.client = Some(config);
            Ok(())
        })?;
        // Даже если адрес тот же, мог смениться пароль, а он читается при запуске.
        self.restart().await
    }

    pub fn find_clients(&self) -> Vec<Found> {
        let mut found = vec![];
        if let Some(home) = QbHome::find() {
            found.push(Found {
                kind: "qbittorrent",
                running: home.running(),
            });
        }
        if utorrent_dir().is_some() {
            found.push(Found {
                kind: "utorrent",
                running: false,
            });
        }
        found
    }

    pub async fn use_utorrent(&self) -> Result<()> {
        let dir = utorrent_dir().context("µTorrent на этом компьютере не найден")?;
        self.set_client(ClientConfig::Utorrent { dir }).await
    }

    /// Один шаг подключения qBittorrent. Окно повторяет вызов, пока не получит `Ready`.
    /// `reset`: заново включить Web API, даже если он уже настроен.
    pub async fn connect_qbittorrent(
        &self,
        password: Option<String>,
        reset: bool,
    ) -> Result<QbStep> {
        let home = QbHome::find().context(
            "qBittorrent не найден. Если он только что установлен, запустите его один раз",
        )?;
        let ui = home.web_ui()?;
        if reset || !ui.enabled || ui.https {
            if home.running() {
                return Ok(QbStep::Close);
            }
            // Файл настроек qBittorrent дописывает в самом конце работы.
            tokio::time::sleep(Duration::from_secs(1)).await;
            let (config, password) = home.enable_web_ui()?;
            let ClientConfig::Qbittorrent { url, .. } = &config else {
                unreachable!("enable_web_ui настраивает только qBittorrent");
            };
            save_password(url, &password)?;
            say!("qBittorrent: Web API включён только для этого компьютера.");
            self.launch(&home)?;
            return Ok(QbStep::Starting);
        }
        if !home.running() {
            self.launch(&home)?;
            return Ok(QbStep::Starting);
        }
        let url = format!("http://127.0.0.1:{}/", ui.port);
        let config = ClientConfig::Qbittorrent {
            url: url.clone(),
            user: ui.user.clone(),
        };
        let result = match &password {
            Some(p) => {
                let qb = Qbittorrent::new(&url, &ui.user, Some(p.clone()))?;
                qb.snapshot().await.map(|_| ())
            }
            None => TorrentClient::new(&config)?.snapshot().await.map(|_| ()),
        };
        match result {
            Ok(()) => {}
            Err(e) if e.is::<WrongPassword>() => return Ok(QbStep::Password),
            Err(e) if e.is::<NotRunning>() => return Ok(QbStep::Starting),
            Err(e) => return Err(e),
        }
        if let Some(p) = password {
            save_password(&url, &p)?;
        }
        self.set_client(config).await?;
        Ok(QbStep::Ready)
    }

    fn launch(&self, home: &QbHome) -> Result<()> {
        let mut launched = self.launched.lock().unwrap();
        if launched.is_none_or(|t| t.elapsed() > LAUNCH_PAUSE) {
            home.launch()?;
            *launched = Some(Instant::now());
        }
        Ok(())
    }

    pub fn is_running(&self) -> bool {
        self.node().is_some()
    }

    /// Сколько байт прошло через соединения с друзьями с момента включения.
    pub fn traffic(&self) -> u64 {
        let friends = self.store.load().map(|s| s.friends).unwrap_or_default();
        let Some(node) = self.node() else { return 0 };
        let status = friends.iter().map(|f| node.friend_status(f.id));
        status.map(|s| s.down + s.up).sum()
    }

    /// Возвращает, ставить ли новые версии самостоятельно. `on` меняет настройку.
    pub fn auto_update(&self, on: Option<bool>) -> Result<bool> {
        if let Some(on) = on {
            self.store.update(|s| {
                s.manual_update = !on;
                Ok(())
            })?;
        }
        Ok(!self.store.load()?.manual_update)
    }

    pub fn view(&self) -> Result<View> {
        let State {
            name,
            client,
            friends,
            relays,
            ..
        } = self.store.load()?;
        let node = self.node();
        let status = node.as_ref().map(|n| n.client_status());
        Ok(View {
            name,
            running: node.is_some(),
            error: self.error.lock().unwrap().clone(),
            client: client.map(|c| {
                let (kind, port, hashes) = match c {
                    ClientConfig::Qbittorrent { .. } => ("qbittorrent", 0, vec![]),
                    ClientConfig::Utorrent { .. } => ("utorrent", 0, vec![]),
                    ClientConfig::Manual { port, hashes } => ("manual", port, hashes),
                };
                ClientView {
                    kind,
                    port,
                    hashes,
                    torrents: status.as_ref().and_then(|s| s.as_ref().ok().copied()),
                    error: status.and_then(|s| s.err()),
                }
            }),
            friends: friends
                .into_iter()
                .map(|f| FriendView {
                    id: f.id.to_string(),
                    name: f.name,
                    pending: f.pending.is_some(),
                    status: node
                        .as_ref()
                        .map(|n| n.friend_status(f.id))
                        .unwrap_or_default(),
                })
                .collect(),
            servers: relays.iter().map(Relay::host).collect(),
            server_state: node.as_ref().map(|n| n.relay_state()).unwrap_or_default(),
            notices: node.map(|n| n.take_notices()).unwrap_or_default(),
        })
    }
}

/// Папка данных: `%APPDATA%\TorrentSpeedy`, для проверок её можно сменить.
pub fn data_dir() -> Result<PathBuf> {
    if let Some(d) = std::env::var_os("TORRENTSPEEDY_DATA_DIR") {
        ensure!(!d.is_empty(), "TORRENTSPEEDY_DATA_DIR пустая");
        return Ok(d.into());
    }
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .context("не найти папку пользователя")?;
    Ok(base.join("TorrentSpeedy"))
}
