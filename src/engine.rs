//! Включение и выключение ускорения. Этим пользуются и окно, и консольная программа.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use iroh::{EndpointId, SecretKey};
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

use crate::{
    client::{
        LocalTorrent, NotRunning, Qbittorrent, TorrentClient, WrongPassword, parse_hash,
        save_password,
    },
    deploy, i18n,
    loader::{Ask, Report},
    net::{FriendStatus, Node, RelayState},
    relay::{self, NetOptions, Relay},
    say,
    setup::{QbHome, utorrent_dir, utorrent_exe},
    state::{ClientConfig, DEFAULT_NAME, Friend, InviteCode, State, Store, clean_name, now},
    stats::{Ledger, Share, Sum, Total},
    t,
};

/// Настройки загрузчика, которые программа владельца передаёт на сервер.
#[derive(Serialize, Deserialize)]
pub struct LoaderSetup {
    pub owner: EndpointId,
    pub relay: Relay,
}

/// Второй запуск, пока первый ещё стартует, только показал бы лишнее окно.
const LAUNCH_PAUSE: Duration = Duration::from_secs(20);

pub struct Engine {
    pub store: Store,
    ledger: Arc<Ledger>,
    key: SecretKey,
    opts: NetOptions,
    running: Mutex<Option<Running>>,
    /// Включение, выключение и перезапуск идут строго по очереди.
    switch: tokio::sync::Mutex<()>,
    installing_server: tokio::sync::Mutex<()>,
    error: Mutex<Option<String>>,
    launched: Mutex<Option<Instant>>,
    /// Чтобы узел мог попросить о перезапуске.
    me: Weak<Engine>,
    /// Новости самой программы. Остальные приходят из `Node`.
    notices: Mutex<Vec<String>>,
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
    /// Новые раздачи не ускоряются, пока их не включат.
    only_chosen: bool,
    /// Сколько получено и отдано через программу за всё время.
    total: Total,
    friends: Vec<FriendView>,
    /// Свои серверы, по имени.
    servers: Vec<String>,
    /// Какие из них получены от друзей и от кого.
    server_from: BTreeMap<String, String>,
    server_state: RelayState,
    /// Серверы, через которые можно качать.
    loaders: Vec<LoaderView>,
    notices: Vec<String>,
}

/// Что поставить на сервер.
#[derive(Deserialize)]
pub struct InstallRequest {
    host: String,
    email: String,
    /// Качать торренты через этот сервер.
    loader: bool,
    /// Пересоздать и то, что уже работает.
    again: bool,
}

/// Что программа нашла на сервере, на который её попросили зайти. Токена здесь нет, он нужен только ядру.
#[derive(Serialize)]
pub struct FoundServer {
    host: String,
    email: String,
    running: bool,
    loader: FoundLoader,
}

/// Сервер подключён.
#[derive(Serialize)]
pub struct Connected {
    host: String,
    /// Почему не включилась загрузка торрентов, хотя её просили. Связь при этом работает.
    problem: Option<String>,
}

#[derive(Serialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum FoundLoader {
    None,
    Stopped,
    Mine,
    /// Им управляет другая копия программы.
    Other,
}

impl FoundLoader {
    fn of(server: &deploy::Installed, me: EndpointId) -> Self {
        match &server.loader {
            None => Self::None,
            Some(l) if l.id.is_none() => Self::Stopped,
            Some(l) if l.owner == Some(me) => Self::Mine,
            Some(_) => Self::Other,
        }
    }
}

#[derive(Serialize)]
struct ClientView {
    kind: &'static str,
    /// Для клиента без API: порт и раздачи, которые указал пользователь.
    port: u16,
    hashes: Vec<String>,
    torrents: Option<usize>,
    /// Сколько из них ускоряется.
    active: Option<usize>,
    /// Вся загрузка, байт в секунду.
    down: Option<u64>,
    error: Option<String>,
    /// Клиент закрыт, и программа может запустить его сама.
    can_launch: bool,
}

#[derive(Serialize)]
pub struct TorrentView {
    #[serde(flatten)]
    torrent: LocalTorrent,
    chosen: bool,
    by: Vec<Share>,
}

#[derive(Serialize)]
pub struct TorrentsView {
    list: Vec<TorrentView>,
    /// Сколько ещё раздач в клиенте: остановленные и с закрытых трекеров.
    others: usize,
}

#[derive(Serialize)]
struct FriendView {
    id: String,
    name: String,
    pending: bool,
    /// Друг знает о наших нынешних серверах.
    knows_servers: bool,
    total: Sum,
    #[serde(flatten)]
    status: FriendStatus,
}

#[derive(Serialize)]
struct LoaderView {
    id: String,
    host: String,
    /// Кто открыл доступ. Пусто, если сервер наш.
    from: Option<String>,
    /// Кому из друзей можно качать через наш сервер.
    allowed: BTreeSet<EndpointId>,
    /// Сервер уже знает об этих правах.
    applied: bool,
    report: Option<Report>,
    total: Sum,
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
    pub fn new(store: Store, opts: NetOptions) -> Result<Arc<Self>> {
        let key = store.secret_key()?;
        Ok(Arc::new_cyclic(|me| Self {
            me: me.clone(),
            key,
            ledger: Ledger::open(store.clone()),
            store,
            opts,
            running: Mutex::default(),
            switch: Default::default(),
            installing_server: Default::default(),
            error: Mutex::default(),
            launched: Mutex::default(),
            notices: Mutex::default(),
        }))
    }

    /// Новость для окна программы, она покажется один раз.
    pub fn notice(&self, text: String) {
        self.notices.lock().unwrap().push(text);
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
        let mut state = self.store.load()?;
        if state.forget_retired(now()) {
            self.store.update(|s| Ok(s.forget_retired(now())))?;
        }
        let config = state.client.as_ref();
        let config = config.context(t!("сначала выберите торрент-клиент"))?;
        let client = TorrentClient::new(config)?;
        let relays = state.active_relays();
        let spare = state.retired_relays();
        let endpoint = relay::bind_endpoint(self.key.clone(), &relays, &spare, self.opts).await?;
        let node = Node::new(endpoint, self.store.clone(), self.ledger.clone(), client);
        let task = tokio::spawn({
            let (node, me) = (node.clone(), self.me.clone());
            async move {
                let follow = async {
                    node.relays_changed.notified().await;
                    Engine::restart_later(me);
                };
                tokio::join!(node.clone().run(), relay::guard(&node, &relays), follow);
            }
        });
        say!(t!("Ускорение включено."));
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
            say!(t!("Ускорение выключено."));
        }
    }

    /// Перезапуск останавливает задачу, которая о нём попросила, поэтому идёт отдельно от неё.
    fn restart_later(me: Weak<Self>) {
        tokio::spawn(async move {
            if let Some(engine) = me.upgrade() {
                say!(t!("Серверы изменились, подключаюсь заново."));
                let _ = engine.restart().await;
            }
        });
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

    /// `loader`: другу сразу можно качать через наши серверы.
    pub fn invite(&self, minutes: u64, loader: bool) -> Result<String> {
        self.store
            .update(|s| s.create_invite(self.id(), minutes * 60, now(), loader))
    }

    pub async fn join(&self, code: &str, name: Option<&str>) -> Result<()> {
        let code = InviteCode::decode(code)?;
        // Друг удалил нас и теперь зовёт снова: начинаем с чистой записи.
        let again = self.node().is_some_and(|n| n.friend_status(code.id).denied);
        let new_relay = self.store.update(|s| {
            if again {
                s.remove_friend(&code.id.to_string());
            }
            s.join(
                code,
                self.id(),
                name.unwrap_or(&DEFAULT_NAME.to_string()),
                now(),
            )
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
            t!("это не код от друга, он начинается с TS2- или TSR1-")
        );
        if relay::is_code(text) {
            return self.add_server(text).await.map(Some);
        }
        self.join(text, None).await.map(|()| None)
    }

    pub async fn add_server(&self, code: &str) -> Result<String> {
        let relay = Relay::decode(code)?;
        let host = relay.host();
        self.save_server(relay, false).await?;
        Ok(host)
    }

    async fn save_server(&self, relay: Relay, mine: bool) -> Result<()> {
        if self.store.update(|s| Ok(s.add_relay(relay, None, mine)))? {
            self.move_to_new_relays().await?;
        }
        Ok(())
    }

    /// Сначала рассказываем друзьям, потом переходим сами: после перехода прежнего пути может не быть.
    async fn move_to_new_relays(&self) -> Result<()> {
        if let Some(node) = self.node() {
            node.tell_everyone().await;
        }
        self.restart().await
    }

    fn server(&self, host: &str) -> Result<Relay> {
        let relays = self.store.load()?.active_relays();
        let found = relays.into_iter().find(|r| r.host() == host);
        found.context(t!("такого сервера нет"))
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

    /// Забывает сервер. Всё, что на нём установлено, остаётся, только доступ друзей закрывается.
    pub async fn remove_server(&self, host: &str) -> Result<()> {
        self.server(host)?;
        let own = |f: &Friend| matches!(&f.loader, Some(l) if l.from.is_none() && l.host == host);
        let loader = self.store.load()?.friends.into_iter().find(own);
        if let (Some(node), Some(loader)) = (self.node(), loader)
            && let Err(e) = node.tell_loader(loader.id, &Ask::Members(vec![])).await
        {
            say!(t!(
                "{host}: не закрыть доступ друзей к загрузке: {e}",
                host,
                e = format!("{e:#}")
            ));
        }
        self.store.update(|s| {
            s.remove_relay(host, now());
            s.friends.retain(|f| !own(f));
            Ok(())
        })?;
        self.move_to_new_relays().await
    }

    /// Узнаёт, не стоит ли на сервере уже всё, что нужно. Ничего не меняет.
    pub async fn look_at_server(
        &self,
        server: &deploy::Server,
        fingerprint: &str,
    ) -> Result<Option<FoundServer>> {
        let found = deploy::look(server, fingerprint).await?;
        Ok(found.map(|s| FoundServer {
            host: s.relay.host(),
            loader: FoundLoader::of(&s, self.id()),
            email: s.email,
            running: s.running,
        }))
    }

    /// Подключает уже настроенный сервер, ничего на нём не переустанавливая.
    /// `take_loader`: забрать себе загрузчик, которым управляет другая копия программы.
    pub async fn connect_server(
        &self,
        server: &deploy::Server,
        fingerprint: &str,
        take_loader: bool,
        progress: impl Fn(String),
    ) -> Result<Connected> {
        let _busy = self.installing_server.lock().await;
        progress(t!("Читаю настройки сервера...").to_string());
        let found = deploy::look(server, fingerprint).await?;
        let found = found.context(t!("на этом сервере TorrentSpeedy не установлен"))?;
        let state = FoundLoader::of(&found, self.id());
        let deploy::Installed { relay, loader, .. } = found;
        progress(t!("Проверяю связь с этого компьютера...").to_string());
        relay::check(&relay).await.context(t!(
            "на сервере всё установлено, но отсюда он недоступен. Проверьте, что в панели хостера \
             открыты порты 443/tcp и 7842/udp, или переустановите"
        ))?;
        let mine = state == FoundLoader::Mine || (state == FoundLoader::Other && take_loader);
        if mine && state == FoundLoader::Other {
            progress(t!("Переключаю загрузку торрентов на эту программу...").to_string());
            let setup = LoaderSetup {
                owner: self.id(),
                relay: relay.clone(),
            };
            deploy::adopt_loader(server, fingerprint, &setup).await?;
        }
        let loader = loader.and_then(|l| l.id).filter(|_| mine);
        say!(t!("{host}: подключён готовый сервер.", host = relay.host()));
        self.keep_server(relay, Ok(loader)).await
    }

    async fn keep_server(
        &self,
        relay: Relay,
        loader: Result<Option<EndpointId>>,
    ) -> Result<Connected> {
        let host = relay.host();
        let (loader, problem) = match loader {
            Ok(id) => (id, None),
            Err(e) => {
                let e = format!("{e:#}");
                say!(t!("{host}: загрузка торрентов не включилась: {e}", host, e));
                (None, Some(e))
            }
        };
        if let Some(id) = loader {
            self.store.update(|s| s.add_own_loader(id, &host))?;
        }
        self.save_server(relay, true).await?;
        Ok(Connected { host, problem })
    }

    /// Ставит relay на сервер пользователя. Доступ к серверу нигде не сохраняется.
    pub async fn install_server(
        &self,
        server: &deploy::Server,
        fingerprint: &str,
        what: &InstallRequest,
        progress: impl Fn(String),
    ) -> Result<Connected> {
        let _busy = self.installing_server.lock().await;
        let host = what.host.trim();
        let known = self.server(&host.to_ascii_lowercase()).ok();
        let owner = what.loader.then(|| self.id());
        let job = deploy::Install {
            host,
            email: what.email.trim(),
            known,
            owner,
            again: what.again,
        };
        let (relay, loader) = deploy::install(server, fingerprint, job, &progress).await?;
        progress(t!("Проверяю связь с этого компьютера...").to_string());
        relay::check(&relay).await.context(t!(
            "сервер установлен, но отсюда недоступен. Проверьте, что в панели хостера \
             открыты порты 443/tcp и 7842/udp, и попробуйте ещё раз"
        ))?;
        say!(t!("{host}: сервер установлен.", host = relay.host()));
        self.keep_server(relay, loader).await
    }

    // ---- выбор раздач ----

    /// Раздачи торрент-клиента, которые можно ускорять и отдавать серверу.
    pub async fn torrents(&self) -> Result<TorrentsView> {
        let node = self.working_node()?;
        let (all, others) = node.torrents().await?;
        let picked = self.store.load()?.pick(&node.available());
        let view = |torrent: LocalTorrent| TorrentView {
            chosen: picked.contains(&torrent.hash),
            by: self.ledger.torrent(&torrent.hash),
            torrent,
        };
        Ok(TorrentsView {
            list: all.into_iter().map(view).collect(),
            others,
        })
    }

    /// Ускорять ли новые раздачи сразу. Нынешние остаются как были, поэтому их список должен быть известен.
    pub fn set_only_chosen(&self, on: bool) -> Result<()> {
        if self.store.load()?.only_chosen == on {
            return Ok(());
        }
        let all = self.working_node()?.available();
        self.change_choice(|s| s.set_only_chosen(on, &all))
    }

    pub fn choose_torrent(&self, hash: &str, on: bool) -> Result<()> {
        let hash = parse_hash(hash)?;
        self.change_choice(|s| s.choose(&hash, on))
    }

    fn change_choice(&self, change: impl FnOnce(&mut State)) -> Result<()> {
        self.store.update(|s| {
            change(s);
            Ok(())
        })?;
        self.node().map_or(Ok(()), |n| n.apply_choice())
    }

    // ---- загрузка через сервер ----

    /// Готовит папку данных на самом сервере. Скачанное и ключ при повторной установке остаются.
    pub fn init_loader(&self, setup: LoaderSetup, dir: PathBuf) -> Result<()> {
        self.store.update(|s| {
            s.name = clean_name(&setup.relay.host());
            s.client = Some(ClientConfig::Loader { dir });
            s.relays.clear();
            s.add_relay(setup.relay, None, true);
            if s.owner.replace(setup.owner) != Some(setup.owner) {
                // Сервером управляет другой человек, прежние права больше не действуют.
                s.friends.clear();
            }
            s.add_friend(setup.owner, "Владелец", None)
        })
    }

    fn working_node(&self) -> Result<Arc<Node>> {
        self.node().context(t!("сначала включите программу"))
    }

    pub async fn load_through(&self, loader: &str, hash: &str) -> Result<()> {
        self.working_node()?
            .load_through(parse_id(loader)?, hash)
            .await?;
        // Иначе сервер скачает раздачу, а забрать её будет нельзя.
        self.choose_torrent(hash, true)
    }

    pub async fn unload(&self, loader: &str, hash: &str) -> Result<()> {
        let ask = Ask::Remove { hash: hash.into() };
        self.working_node()?
            .tell_loader(parse_id(loader)?, &ask)
            .await
    }

    /// Разрешает другу качать через наш сервер или запрещает.
    /// Если сервер сейчас не в сети, он узнает об этом при подключении.
    pub async fn set_access(&self, loader: &str, friend: &str, on: bool) -> Result<()> {
        let (loader, friend) = (parse_id(loader)?, parse_id(friend)?);
        let wanted = self.store.update(|s| {
            s.set_access(loader, friend, on)?;
            Ok(s.wanted_members(loader))
        })?;
        if let (Some(node), Some(wanted)) = (self.node(), wanted)
            && node.friend_status(loader).online
        {
            node.tell_loader(loader, &Ask::Members(wanted)).await?;
        }
        Ok(())
    }

    pub fn remove_friend(&self, who: &str) -> Result<String> {
        let removed = self.store.update(|s| Ok(s.remove_friend(who)))?;
        Ok(removed.context(t!("такого друга нет"))?.name)
    }

    pub fn rename_friend(&self, id: &str, name: &str) -> Result<()> {
        let id = parse_id(id)?;
        self.store
            .update(|s| {
                s.rename_friend(id, name);
                Ok(s.friend(id).map(|f| f.name.clone()))
            })
            .map(|name| self.ledger.meet(id, &name.unwrap_or_default(), false))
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
        let dir = utorrent_dir().context(t!("µTorrent на этом компьютере не найден"))?;
        self.set_client(ClientConfig::Utorrent { dir }).await
    }

    /// Один шаг подключения qBittorrent. Окно повторяет вызов, пока не получит `Ready`.
    /// `reset`: заново включить Web API, даже если он уже настроен.
    pub async fn connect_qbittorrent(
        &self,
        password: Option<String>,
        reset: bool,
    ) -> Result<QbStep> {
        let home = QbHome::find().context(t!(
            "qBittorrent не найден. Если он только что установлен, запустите его один раз"
        ))?;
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
            say!(t!(
                "qBittorrent: Web API включён только для этого компьютера."
            ));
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

    /// Запускает закрытый торрент-клиент.
    pub fn launch_client(&self) -> Result<()> {
        let client = self.store.load()?.client;
        match client.context(t!("сначала выберите торрент-клиент"))? {
            ClientConfig::Qbittorrent { .. } => {
                let home =
                    QbHome::find().context(t!("qBittorrent не найден на этом компьютере"))?;
                ensure!(
                    !home.running(),
                    t!(
                        "qBittorrent уже открыт, но не отвечает программе. Если он только что \
                     запустился, подождите. Иначе нажмите «Сменить» и выберите его ещё раз"
                    )
                );
                self.launch(&home)
            }
            ClientConfig::Utorrent { dir } => {
                let exe =
                    utorrent_exe(&dir).context(t!("не найден файл µTorrent, откройте его сами"))?;
                let started = std::process::Command::new(exe).spawn();
                started.map(|_| ()).context(t!("не запустить µTorrent"))
            }
            _ => bail!(t!("эту программу нужно открыть самому")),
        }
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

    /// Включает язык из настроек. Раньше программа была только на русском, и тем, кто её уже
    /// настроил, язык не меняем. При первом запуске берём язык Windows.
    pub fn start_language(&self) -> Result<()> {
        let state = self.store.load()?;
        let known = state.lang.as_deref().is_some_and(i18n::set);
        if !known {
            let used = state.client.is_some() || !state.name.is_empty();
            self.set_language(if used { "ru" } else { i18n::of_system() })?;
        }
        Ok(())
    }

    pub fn set_language(&self, code: &str) -> Result<()> {
        ensure!(i18n::set(code), t!("такого языка нет"));
        self.store.update(|s| {
            s.lang = Some(code.into());
            Ok(())
        })
    }

    /// Запоминает, что с автозапуском уже решено.
    pub fn autostart_set(&self) -> Result<()> {
        self.store.update(|s| {
            s.autostart_set = true;
            Ok(())
        })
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

    /// Новости отдаём, только когда окно открыто (`visible`), иначе их никто не увидит.
    pub fn view(&self, visible: bool) -> Result<View> {
        let state = self.store.load()?;
        let known = state.friends.iter().filter(|f| state.knows_relays(f));
        let known: BTreeSet<_> = known.map(|f| f.id).collect();
        let State {
            name,
            client,
            friends,
            relays,
            only_chosen,
            ..
        } = state;
        let node = self.node();
        let friend_status = |id| {
            node.as_ref()
                .map(|n| n.friend_status(id))
                .unwrap_or_default()
        };
        let (loaders, friends): (Vec<_>, Vec<_>) =
            friends.into_iter().partition(|f| f.loader.is_some());
        let friend_name = |id| friends.iter().find(|f| f.id == id).map(|f| f.name.clone());
        let active = || relays.iter().filter(|r| r.retired.is_none());
        let loaders = loaders
            .into_iter()
            .filter_map(|f| {
                let status = friend_status(f.id);
                let access = f.loader?;
                let report = node.as_ref().and_then(|n| n.loader_report(f.id));
                let members = report.as_ref().and_then(|r| r.members.as_ref());
                Some(LoaderView {
                    id: f.id.to_string(),
                    total: self.ledger.server(&f.name),
                    host: access.host,
                    from: access.from.map(|id| friend_name(id).unwrap_or_default()),
                    applied: status.online && members == Some(&access.allowed),
                    allowed: access.allowed,
                    report: report.filter(|_| status.online),
                    status,
                })
            })
            .collect();
        let server_from = active()
            .filter_map(|r| Some((r.relay.host(), friend_name(r.from?).unwrap_or_default())))
            .collect();
        let status = node.as_ref().map(|n| n.client_status());
        let counts = status.as_ref().and_then(|s| s.as_ref().ok().copied());
        Ok(View {
            name,
            running: node.is_some(),
            only_chosen,
            total: self.ledger.total(),
            error: self.error.lock().unwrap().clone(),
            client: client.map(|c| {
                let stopped = matches!(&status, Some(Err(e)) if e.stopped);
                let can_launch = stopped
                    && match &c {
                        ClientConfig::Qbittorrent { .. } => true,
                        ClientConfig::Utorrent { dir } => utorrent_exe(dir).is_some(),
                        _ => false,
                    };
                let (kind, port, hashes) = match c {
                    ClientConfig::Qbittorrent { .. } => ("qbittorrent", 0, vec![]),
                    ClientConfig::Utorrent { .. } => ("utorrent", 0, vec![]),
                    ClientConfig::Manual { port, hashes } => ("manual", port, hashes),
                    ClientConfig::Loader { .. } => ("loader", 0, vec![]),
                };
                ClientView {
                    kind,
                    port,
                    hashes,
                    torrents: counts.map(|(all, _)| all),
                    active: counts.map(|(_, active)| active),
                    down: node.as_ref().and_then(|n| n.client_down()),
                    error: status.and_then(|s| s.err()).map(|e| e.text),
                    can_launch,
                }
            }),
            friends: friends
                .into_iter()
                .map(|f| FriendView {
                    id: f.id.to_string(),
                    name: f.name,
                    pending: f.pending.is_some(),
                    knows_servers: known.contains(&f.id),
                    total: self.ledger.person(f.id),
                    status: friend_status(f.id),
                })
                .collect(),
            servers: active().map(|r| r.relay.host()).collect(),
            server_from,
            loaders,
            server_state: node.as_ref().map(|n| n.relay_state()).unwrap_or_default(),
            notices: if visible {
                let mut all = std::mem::take(&mut *self.notices.lock().unwrap());
                all.extend(node.iter().flat_map(|n| n.take_notices()));
                all
            } else {
                vec![]
            },
        })
    }
}

fn parse_id(id: &str) -> Result<EndpointId> {
    id.parse().ok().context(t!("неверный ключ"))
}

/// Папка данных: `%APPDATA%\TorrentSpeedy`, для проверок её можно сменить.
pub fn data_dir() -> Result<PathBuf> {
    if let Some(d) = std::env::var_os("TORRENTSPEEDY_DATA_DIR") {
        ensure!(!d.is_empty(), t!("TORRENTSPEEDY_DATA_DIR пустая"));
        return Ok(d.into());
    }
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .context(t!("не найти папку пользователя"))?;
    Ok(base.join("TorrentSpeedy"))
}
