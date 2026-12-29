//! Соединения с друзьями через iroh: приглашения, сверка раздач и туннель.

use std::{
    collections::{BTreeSet, HashMap, HashSet, hash_map::Entry},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, TransportAddr,
    endpoint::{Connection, ConnectionError, RecvStream, SendStream, Side},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
    sync::{Notify, watch},
    task::JoinSet,
    time::{Instant, MissedTickBehavior, interval, sleep, timeout},
};

use serde::Serialize;

use crate::{
    client::{LocalTorrent, NotRunning, Snapshot, TorrentClient, parse_hash},
    i18n::{self, foreign},
    loader::{Ask, Loader, MAX_ANSWER, MAX_ASK, Report},
    relay::Relay,
    say,
    state::{
        DEFAULT_NAME, Friend, INVITE_SECRET_LEN, Offer, RelayCard, State, Store, clean_name, now,
    },
    stats::{Ledger, Meter, Sum},
    t,
};

pub const PEER_ALPN: &[u8] = b"torrentspeedy/peer/1";
pub const INVITE_ALPN: &[u8] = b"torrentspeedy/invite/1";

const STREAM_TUNNEL: u8 = 0;
const STREAM_SYNC: u8 = 1;
/// Просьба к серверу, который качает раздачи.
const STREAM_LOADER: u8 = 2;
/// Вопрос другу: через какие твои серверы мне можно качать.
const STREAM_OFFERS: u8 = 3;
/// Какая раздача идёт по туннелю: номер потока и info_hash. Он и так есть у обоих, нужен для статистики.
/// Старые версии незнакомый поток просто закрывают.
const STREAM_LABEL: u8 = 4;
/// Рассказ о своих relay. В ответ друг называет те, которыми пользуется сам.
const STREAM_RELAYS: u8 = 5;

const TAG_LEN: usize = 16;
type Tag = [u8; TAG_LEN];
const MAX_TORRENTS: usize = 20_000;
/// Имя до 32 символов, в UTF-8 это не больше 128 байт.
const MAX_NAME_BYTES: usize = 128;

const STEP_TIMEOUT: Duration = Duration::from_secs(15);
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
const REDIAL_DELAY: Duration = Duration::from_secs(3);
/// Друг удалил нас: звонить часто незачем.
const DENIED_DELAY: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_secs(2);
const SYNC_EVERY: Duration = Duration::from_secs(10);
/// Сколько ждать друзей перед переходом на другой сервер.
const TELL_TIMEOUT: Duration = Duration::from_secs(4);
const SAVE_EVERY: Duration = Duration::from_secs(30);
/// Как часто спрашивать у сервера, что он скачал.
const REPORT_EVERY: Duration = Duration::from_secs(3);
/// Сервер отвечает после того, как освободит место и примет раздачу.
const LOADER_TIMEOUT: Duration = Duration::from_secs(60);
/// Сколько ждать прямого пути, прежде чем пустить торрент через relay.
const SETTLE: Duration = Duration::from_secs(10);

const CODE_BYE: u32 = 0;
const CODE_DENIED: u32 = 1;
const CODE_REPLACED: u32 = 2;

struct Session {
    conn: Connection,
    since: Instant,
    /// Звонило устройство с меньшим ключом. Из двух встречных соединений остаётся это.
    preferred: bool,
}

/// Обмен с одним другом. Не сбрасывается при переподключении.
#[derive(Default)]
struct Traffic {
    tunnels: AtomicUsize,
    common: AtomicUsize,
    /// Общая раздача, если она одна.
    only: Mutex<Option<String>>,
    down: AtomicU64,
    up: AtomicU64,
    /// Есть общие раздачи, но ни один из двух клиентов не умеет добавлять пиров.
    nobody_adds: AtomicBool,
    /// Друг удалил нас из своего списка.
    denied: AtomicBool,
    /// Почему не вышло соединиться в прошлый раз.
    failure: Mutex<String>,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct FriendStatus {
    pub online: bool,
    /// `direct`, `relay` или `choosing`.
    pub path: &'static str,
    pub relay: String,
    pub common: usize,
    pub tunnels: usize,
    pub down: u64,
    pub up: u64,
    pub nobody_adds: bool,
    pub denied: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RelayState {
    #[default]
    Connecting,
    Own,
    /// Свой не отвечает, временно работают публичные.
    Fallback,
    Denied,
    /// Общие серверы то и дело обрывают связь: так бывает у некоторых провайдеров.
    Unstable,
}

/// Почему торрент-клиент недоступен.
#[derive(Debug, Clone, PartialEq)]
pub struct ClientError {
    pub text: String,
    /// Он просто закрыт, его можно запустить.
    pub stopped: bool,
}

pub struct Node {
    pub endpoint: Endpoint,
    store: Store,
    ledger: Arc<Ledger>,
    client: TorrentClient,
    client_error: Mutex<Option<ClientError>>,
    relay_state: Mutex<RelayState>,
    traffic: Mutex<HashMap<EndpointId, Arc<Traffic>>>,
    /// Новости для окна программы, каждая показывается один раз.
    notices: Mutex<Vec<String>>,
    /// Клиент и те его раздачи, которые нужно ускорять.
    snapshot: watch::Sender<Snapshot>,
    /// Все раздачи клиента, из которых пользователь выбирает.
    available: Mutex<BTreeSet<String>>,
    /// Вся загрузка клиента, байт в секунду. В снимке её нет: она меняется всё время, а сверку начинает любая перемена.
    client_down: Mutex<Option<u64>>,
    sessions: Mutex<HashMap<EndpointId, Session>>,
    dialing: Mutex<HashSet<EndpointId>>,
    /// Последний ответ каждого сервера, который качает раздачи.
    reports: Mutex<HashMap<EndpointId, Report>>,
    /// Друг прислал другие серверы, пора подключиться заново.
    pub relays_changed: Notify,
}

impl Node {
    pub fn new(
        endpoint: Endpoint,
        store: Store,
        ledger: Arc<Ledger>,
        client: TorrentClient,
    ) -> Arc<Self> {
        Arc::new(Self {
            endpoint,
            store,
            ledger,
            client,
            client_error: Mutex::new(Some(ClientError {
                text: t!("подключаюсь к торрент-клиенту").to_string(),
                stopped: false,
            })),
            relay_state: Mutex::default(),
            traffic: Mutex::default(),
            notices: Mutex::default(),
            snapshot: watch::Sender::new(Snapshot::default()),
            available: Mutex::default(),
            client_down: Mutex::default(),
            sessions: Mutex::default(),
            dialing: Mutex::default(),
            reports: Mutex::default(),
            relays_changed: Notify::new(),
        })
    }

    /// Работает, пока его не отменят.
    pub async fn run(self: Arc<Self>) {
        tokio::join!(
            self.clone().accept_loop(),
            self.clone().dial_loop(),
            self.poll_client(),
            self.save_stats()
        );
    }

    async fn save_stats(&self) {
        loop {
            sleep(SAVE_EVERY).await;
            if let Err(e) = self.ledger.save() {
                say!(format!("{e:#}"));
            }
        }
    }

    /// Сервер, который качает раздачи, статистику не ведёт: она нужна людям, а не ему.
    fn meter(&self, who: EndpointId, hash: Arc<OnceLock<String>>) -> Option<Meter> {
        let person = self.loader().is_none();
        person.then(|| Meter::new(self.ledger.clone(), who, hash))
    }

    pub async fn shutdown(&self) {
        let sessions: Vec<_> = self.sessions.lock().unwrap().drain().collect();
        for (_, s) in sessions {
            s.conn.close(CODE_BYE.into(), b"bye");
        }
        self.endpoint.close().await;
        if let Err(e) = self.ledger.save() {
            say!(format!("{e:#}"));
        }
    }

    /// Почему клиент недоступен или сколько в нём подходящих раздач и сколько из них ускоряется.
    pub fn client_status(&self) -> std::result::Result<(usize, usize), ClientError> {
        match &*self.client_error.lock().unwrap() {
            Some(e) => Err(e.clone()),
            None => Ok((
                self.available.lock().unwrap().len(),
                self.snapshot.borrow().hashes.len(),
            )),
        }
    }

    pub fn client_down(&self) -> Option<u64> {
        *self.client_down.lock().unwrap()
    }

    /// Раздачи клиента, которые можно ускорять, и сколько в нём остальных.
    pub async fn torrents(&self) -> Result<(Vec<LocalTorrent>, usize)> {
        let mut all = self.client.torrents().await?;
        let total = all.len();
        let available = self.available.lock().unwrap();
        all.retain(|t| available.contains(&t.hash));
        let others = total - all.len();
        Ok((all, others))
    }

    pub fn available(&self) -> BTreeSet<String> {
        self.available.lock().unwrap().clone()
    }

    /// Применяет новый выбор раздач, не дожидаясь следующего опроса клиента.
    pub fn apply_choice(&self) -> Result<()> {
        let hashes = self.store.load()?.pick(&self.available.lock().unwrap());
        self.snapshot.send_if_modified(|s| {
            let changed = s.hashes != hashes;
            s.hashes = hashes;
            changed
        });
        Ok(())
    }

    pub fn friend_status(&self, id: EndpointId) -> FriendStatus {
        let mut status = FriendStatus::default();
        if let Some(t) = self.traffic.lock().unwrap().get(&id) {
            status.common = t.common.load(Ordering::Relaxed);
            status.tunnels = t.tunnels.load(Ordering::Relaxed);
            status.down = t.down.load(Ordering::Relaxed);
            status.up = t.up.load(Ordering::Relaxed);
            status.nobody_adds = t.nobody_adds.load(Ordering::Relaxed);
            status.denied = t.denied.load(Ordering::Relaxed);
        }
        if let Some(s) = self.sessions.lock().unwrap().get(&id) {
            status.online = true;
            (status.path, status.relay) = match selected_path(&s.conn) {
                Some(TransportAddr::Relay(u)) => ("relay", u.host_str().unwrap_or_default().into()),
                Some(_) => ("direct", String::new()),
                None => ("choosing", String::new()),
            };
        }
        status
    }

    fn traffic(&self, id: EndpointId) -> Arc<Traffic> {
        self.traffic.lock().unwrap().entry(id).or_default().clone()
    }

    pub fn relay_state(&self) -> RelayState {
        *self.relay_state.lock().unwrap()
    }

    pub fn set_relay_state(&self, state: RelayState) {
        *self.relay_state.lock().unwrap() = state;
    }

    pub fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut *self.notices.lock().unwrap())
    }

    fn notice(&self, text: String) {
        say!(text);
        self.notices.lock().unwrap().push(text);
    }

    fn my_name(&self) -> String {
        clean_name(&self.store.load().unwrap_or_default().name)
    }

    /// Переподключает друзей, с которыми связь идёт через чужой relay.
    pub fn leave_other_relays(&self, own: &[Relay]) {
        for Session { conn, .. } in self.sessions.lock().unwrap().values() {
            if let Some(TransportAddr::Relay(url)) = selected_path(conn)
                && own.iter().all(|r| r.url != url)
            {
                conn.close(CODE_REPLACED.into(), b"relay changed");
            }
        }
    }

    async fn poll_client(&self) {
        loop {
            // При ошибке снимок пустой: без сведений о клиенте ничего не сверяем и не пускаем.
            let read = async {
                let snap = self.client.snapshot().await?;
                anyhow::Ok((snap, self.store.load()?))
            };
            let (mut snap, state, error) = match read.await {
                Ok((snap, state)) => (snap, state, None),
                Err(e) => {
                    let error = ClientError {
                        text: format!("{e:#}"),
                        stopped: e.is::<NotRunning>(),
                    };
                    (Default::default(), State::default(), Some(error))
                }
            };
            *self.client_down.lock().unwrap() = snap.down.take();
            let picked = state.pick(&snap.hashes);
            *self.available.lock().unwrap() = std::mem::replace(&mut snap.hashes, picked);
            let old = std::mem::replace(&mut *self.client_error.lock().unwrap(), error.clone());
            if old != error {
                let ok = t!("отвечает").to_string();
                let text = error.as_ref().map_or(&ok, |e| &e.text);
                say!(t!("Клиент: {text}", text));
            }
            self.snapshot.send_if_modified(|old| {
                let changed = *old != snap;
                *old = snap;
                changed
            });
            sleep(SYNC_EVERY / 2).await;
        }
    }

    async fn accept_loop(self: Arc<Self>) {
        while let Some(incoming) = self.endpoint.accept().await {
            let node = self.clone();
            tokio::spawn(async move {
                let Ok(Ok(conn)) = timeout(STEP_TIMEOUT, async { incoming.await }).await else {
                    return;
                };
                if let Err(e) = node.handle_incoming(conn).await {
                    say!(t!(
                        "Входящее соединение отклонено: {e}",
                        e = format!("{e:#}")
                    ));
                }
            });
        }
    }

    async fn handle_incoming(self: Arc<Self>, conn: Connection) -> Result<()> {
        let id = conn.remote_id();
        if conn.alpn() == INVITE_ALPN {
            return self.accept_invite(conn).await;
        }
        // Проверка по списку друзей стоит до любых данных в обе стороны.
        let Some(friend) = self.store.load()?.friend(id).cloned() else {
            conn.close(CODE_DENIED.into(), b"denied");
            bail!(t!("ключа {key} нет среди друзей", key = id.fmt_short()));
        };
        self.session(conn, friend).await;
        Ok(())
    }

    // ---- приглашения ----

    async fn accept_invite(&self, conn: Connection) -> Result<()> {
        let id = conn.remote_id();
        let (mut send, mut recv) = timeout(STEP_TIMEOUT, conn.accept_bi()).await??;
        let msg = timeout(STEP_TIMEOUT, recv.read_to_end(INVITE_SECRET_LEN + 256)).await??;
        ensure!(msg.len() >= INVITE_SECRET_LEN, t!("неверное приглашение"));
        let (secret, name) = msg.split_at(INVITE_SECRET_LEN);
        let secret = secret.try_into()?;
        let name = clean_name(&String::from_utf8_lossy(name));

        // Уже друг: наш прошлый ответ не дошёл, подтверждаем ещё раз.
        let friend = |s: &State| s.friend(id).is_some_and(|f| f.pending.is_none());
        let known = friend(&self.store.load()?);
        let accepted = self.store.update(|s| {
            if friend(s) {
                return Ok(true);
            }
            let Some(loader) = s.redeem_invite(&secret, now()) else {
                return Ok(false);
            };
            s.add_friend(id, &name, None)?;
            // Наши relay были в самом приглашении.
            let mark = s.relays_mark();
            s.told(id, &mark, s.relays_in_use(), now());
            if loader {
                s.allow_loaders(id);
            }
            Ok(true)
        })?;
        // Ответ может и не дойти, а друг уже в списке.
        if accepted && !known {
            self.notice(t!("Новый друг: {name}", name));
        }
        send.write_all(&[accepted as u8]).await?;
        if accepted {
            send.write_all(self.my_name().as_bytes()).await?;
        }
        send.finish()?;
        let _ = timeout(STEP_TIMEOUT, conn.closed()).await;
        ensure!(
            accepted,
            t!("приглашение неверное, использованное или просроченное")
        );
        Ok(())
    }

    /// Имя друга, если он принял. `None`: явно отказал. Ошибка: связи не было, можно повторить.
    async fn use_invite(&self, friend: &Friend) -> Result<Option<String>> {
        let secret = friend.pending.context(t!("нет приглашения"))?;
        let conn = self.connect(friend.id, INVITE_ALPN).await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        send.write_all(&secret).await?;
        send.write_all(self.my_name().as_bytes()).await?;
        send.finish()?;
        let reply = timeout(STEP_TIMEOUT, recv.read_to_end(1 + MAX_NAME_BYTES)).await??;
        conn.close(CODE_BYE.into(), b"done");
        match &reply[..] {
            [1, name @ ..] => Ok(Some(clean_name(&String::from_utf8_lossy(name)))),
            [0] => Ok(None),
            _ => bail!(t!("непонятный ответ на приглашение")),
        }
    }

    // ---- исходящие соединения ----

    async fn dial_loop(self: Arc<Self>) {
        loop {
            match self.store.load() {
                Ok(state) => {
                    for f in state.friends {
                        // Звонят обе стороны: после перезапуска друга не нужно ждать, пока
                        // вторая сторона заметит обрыв.
                        // Приглашение подтверждаем, даже если друг дозвонился до нас первым.
                        if f.id != self.endpoint.id()
                            && (f.pending.is_some() || self.connection(f.id).is_none())
                            && self.dialing.lock().unwrap().insert(f.id)
                        {
                            let node = self.clone();
                            tokio::spawn(async move {
                                let id = f.id;
                                node.clone().dial(f).await;
                                let denied = node.traffic(id).denied.load(Ordering::Relaxed);
                                sleep(if denied { DENIED_DELAY } else { REDIAL_DELAY }).await;
                                node.dialing.lock().unwrap().remove(&id);
                            });
                        }
                    }
                }
                Err(e) => say!(t!("Не прочитать список друзей: {e}", e = format!("{e:#}"))),
            }
            sleep(POLL).await;
        }
    }

    /// Подсказываем свои серверы сразу: так друга можно найти и без общего поиска.
    async fn connect(&self, id: EndpointId, alpn: &[u8]) -> Result<Connection> {
        let relays = self.store.load()?.relays.into_iter();
        let relays = relays.map(|r| TransportAddr::Relay(r.relay.url));
        let addr = EndpointAddr::from_parts(id, relays);
        let conn = timeout(DIAL_TIMEOUT, self.endpoint.connect(addr, alpn)).await;
        Ok(conn.context(t!("нет ответа"))??)
    }

    /// Пишет в отчёт, почему друга нет в сети. Одну и ту же причину не повторяет.
    fn not_connected(&self, friend: &Friend, why: &anyhow::Error) {
        // Остальные строки: подробности о каждом способе поиска, в отчёте они лишние.
        let why = format!("{why:#}");
        let why = why.lines().next().unwrap_or_default().to_string();
        let old = std::mem::replace(
            &mut *self.traffic(friend.id).failure.lock().unwrap(),
            why.clone(),
        );
        if old != why {
            say!(t!(
                "{name}: не соединиться: {e}",
                name = friend.name,
                e = why
            ));
        }
    }

    async fn dial(self: Arc<Self>, mut friend: Friend) {
        if friend.pending.is_some() {
            match self.use_invite(&friend).await {
                Ok(Some(name)) => {
                    let saved = self.store.update(|s| {
                        // Имя, которое пользователь дал другу сам, не меняем.
                        let rest = |own| friend.name.strip_prefix(own);
                        let ours = i18n::in_all(DEFAULT_NAME).filter_map(rest);
                        if { ours }.any(|r| r.is_empty() || r.starts_with('-')) {
                            s.rename_friend(friend.id, &name);
                        }
                        let f = s.friends.iter_mut().find(|f| f.id == friend.id);
                        let f = f.context(t!("друг уже удалён"))?;
                        f.pending = None;
                        Ok(f.clone())
                    });
                    match saved {
                        Ok(f) => friend = f,
                        Err(e) => return say!(t!("Не сохранить друга: {e}", e = format!("{e:#}"))),
                    }
                    self.notice(t!("Новый друг: {name}", name = friend.name));
                }
                Ok(None) => {
                    self.notice(
                        t!("Приглашение уже не действует, попросите у друга новое").to_string(),
                    );
                    let _ = self
                        .store
                        .update(|s| Ok(s.remove_friend(&friend.id.to_string())));
                    return;
                }
                // Друг пока не в сети, приглашение подождёт.
                Err(e) => return self.not_connected(&friend, &e),
            }
            if self.connection(friend.id).is_some() {
                return;
            }
        }
        // Друг не в сети: обычное дело, повторим позже.
        let conn = match self.connect(friend.id, PEER_ALPN).await {
            Ok(conn) => conn,
            Err(e) => return self.not_connected(&friend, &e),
        };
        // Отказ приходит уже после соединения, поэтому сначала ждём первый ответ.
        let hello = timeout(STEP_TIMEOUT, self.ask_sync(&conn, &BTreeSet::new())).await;
        let denied = matches!(
            conn.close_reason(),
            Some(ConnectionError::ApplicationClosed(c)) if c.error_code == CODE_DENIED.into()
        );
        let before = self
            .traffic(friend.id)
            .denied
            .swap(denied, Ordering::Relaxed);
        if denied && !before {
            say!(t!("{name}: удалил нас из друзей", name = friend.name));
        }
        if matches!(hello, Ok(Ok(_))) {
            self.session(conn, friend).await;
        }
    }

    // ---- сессия с другом ----

    async fn session(self: &Arc<Self>, conn: Connection, friend: Friend) {
        let i_dialed = conn.side() == Side::Client;
        let preferred = i_dialed == (self.endpoint.id() < friend.id);
        let old = {
            let mut sessions = self.sessions.lock().unwrap();
            // Встречный звонок в ту же минуту лишний, а позже он значит, что друг перезапустился.
            let duplicate = sessions
                .get(&friend.id)
                .is_some_and(|s| s.preferred && !preferred && s.since.elapsed() < STEP_TIMEOUT);
            if duplicate {
                conn.close(CODE_REPLACED.into(), b"duplicate");
                return;
            }
            sessions.insert(
                friend.id,
                Session {
                    conn: conn.clone(),
                    since: Instant::now(),
                    preferred,
                },
            )
        };
        match old {
            Some(old) => old.conn.close(CODE_REPLACED.into(), b"replaced"),
            None => say!(t!("{name}: на связи", name = friend.name)),
        }
        self.traffic(friend.id).failure.lock().unwrap().clear();
        let reason = match self.serve(&conn, &friend).await {
            Ok(()) => t!("соединение закрыто").to_string(),
            Err(e) => format!("{e:#}"),
        };
        conn.close(CODE_BYE.into(), b"bye");
        let mut sessions = self.sessions.lock().unwrap();
        if sessions
            .get(&friend.id)
            .is_some_and(|c| c.conn.stable_id() == conn.stable_id())
        {
            sessions.remove(&friend.id);
            say!(t!(
                "{name}: не в сети ({reason})",
                name = friend.name,
                reason
            ));
        }
    }

    async fn serve(self: &Arc<Self>, conn: &Connection, friend: &Friend) -> Result<()> {
        let mut snapshot = self.snapshot.subscribe();
        let ip = friend_ip(&snapshot.borrow_and_update(), friend.slot);
        let client_moved = async {
            loop {
                snapshot.changed().await?;
                let now = friend_ip(&snapshot.borrow_and_update(), friend.slot);
                ensure!(now == ip, t!("у торрент-клиента сменился сетевой адрес"));
            }
        };
        let traffic = self.traffic(friend.id);
        self.ledger
            .meet(friend.id, &friend.name, friend.loader.is_some());
        tokio::select! {
            r = self.accept_streams(conn, friend.id, ip, &traffic) => r,
            r = self.watch_friend(friend) => r,
            r = client_moved => r,
            r = self.sync_loop(conn, friend, ip, &traffic) => r,
            r = self.loader_loop(conn, friend) => r,
            r = self.tell_once(conn, friend) => r,
        }
    }

    // ---- серверы друзей ----

    /// При каждой встрече рассказывает другу о наших relay: он мог пропустить перемены.
    async fn tell_once(&self, conn: &Connection, friend: &Friend) -> Result<()> {
        // Старые версии этого рассказа не понимают и молчат.
        let _ = self.tell_relays(conn, friend.id).await;
        std::future::pending().await
    }

    /// Рассказывает о перемене всем, кто на связи, пока работает прежний путь.
    pub async fn tell_everyone(&self) {
        let all: Vec<_> = {
            let sessions = self.sessions.lock().unwrap();
            sessions
                .iter()
                .map(|(id, s)| (*id, s.conn.clone()))
                .collect()
        };
        let mut tasks = JoinSet::new();
        for (id, conn) in all {
            let (Ok(ask), store) = (self.card_for(id), self.store.clone()) else {
                continue;
            };
            tasks.spawn(async move { ask_card(&conn, &store, id, ask).await });
        }
        let _ = timeout(TELL_TIMEOUT, tasks.join_all()).await;
    }

    /// Отпечаток набора relay и рассказ о нём.
    fn card_for(&self, id: EndpointId) -> Result<(String, Vec<u8>)> {
        let state = self.store.load()?;
        let friend = state.friend(id).context(t!("такого друга нет"))?;
        // Серверу, который качает раздачи, relay задают при установке.
        ensure!(
            friend.loader.is_none() && self.loader().is_none(),
            t!("такого друга нет")
        );
        let card = serde_json::to_vec(&state.card_for(friend))?;
        Ok((state.relays_mark(), card))
    }

    async fn tell_relays(&self, conn: &Connection, id: EndpointId) -> Result<()> {
        let ask = self.card_for(id)?;
        timeout(STEP_TIMEOUT, ask_card(conn, &self.store, id, ask)).await?
    }

    async fn hear_relays(
        &self,
        id: EndpointId,
        mut send: SendStream,
        mut recv: RecvStream,
    ) -> Result<()> {
        ensure!(self.loader().is_none(), t!("это не сервер"));
        let card = timeout(STEP_TIMEOUT, recv.read_to_end(MAX_CARD)).await??;
        let card: RelayCard = serde_json::from_slice(&card)?;
        let denied = self.relay_state() == RelayState::Denied;
        // Обычно ничего не меняется, тогда и файл не переписываем.
        let mut state = self.store.load()?;
        let before = state.relays.clone();
        let mut news = state.take_card(id, &card, denied);
        if state.relays != before {
            (news, state) = self
                .store
                .update(|s| Ok((s.take_card(id, &card, denied), s.clone())))?;
        }
        let name = state.friend(id).map(|f| f.name.clone()).unwrap_or_default();
        for host in &news.added {
            self.notice(t!("{name}: подключён его сервер {host}", name, host));
        }
        for host in &news.removed {
            self.notice(t!("{name}: сервер {host} больше не работает", name, host));
        }
        send.write_all(&serde_json::to_vec(&state.relays_in_use())?)
            .await?;
        send.finish()?;
        if news.changed {
            // Ответ должен успеть дойти до переподключения.
            let _ = timeout(TELL_TIMEOUT, send.stopped()).await;
            self.relays_changed.notify_one();
        }
        Ok(())
    }

    async fn watch_friend(&self, friend: &Friend) -> Result<()> {
        loop {
            sleep(POLL).await;
            ensure!(
                self.store.load()?.friend(friend.id).is_some(),
                t!("удалён из друзей")
            );
        }
    }

    async fn accept_streams(
        self: &Arc<Self>,
        conn: &Connection,
        id: EndpointId,
        ip: Ipv4Addr,
        traffic: &Arc<Traffic>,
    ) -> Result<()> {
        let labels = Arc::new(Labels::default());
        loop {
            let (send, mut recv) = conn.accept_bi().await?;
            let (node, traffic, labels) = (self.clone(), traffic.clone(), labels.clone());
            tokio::spawn(async move {
                let mut kind = [0u8];
                if !matches!(
                    timeout(STEP_TIMEOUT, recv.read_exact(&mut kind)).await,
                    Ok(Ok(()))
                ) {
                    return;
                }
                let _ = match kind[0] {
                    STREAM_TUNNEL => {
                        let stream = send.id().into();
                        let link = Link {
                            traffic,
                            meter: node.meter(id, labels.of(stream)),
                        };
                        let result = node.tunnel_to_client(send, recv, ip, &link).await;
                        labels.forget(stream);
                        result
                    }
                    STREAM_LABEL => node.take_label(recv, &labels).await,
                    STREAM_SYNC => node.answer_sync(send, recv).await,
                    STREAM_LOADER => node.answer_loader(id, send, recv).await,
                    STREAM_OFFERS => node.answer_offers(id, send).await,
                    STREAM_RELAYS => node.hear_relays(id, send, recv).await,
                    _ => Ok(()),
                };
            });
        }
    }

    /// Адрес назначения друг не передаёт: это всегда порт раздачи нашего клиента.
    async fn tunnel_to_client(
        &self,
        send: SendStream,
        recv: RecvStream,
        ip: Ipv4Addr,
        link: &Link,
    ) -> Result<()> {
        let listen = self.snapshot.borrow().listen;
        let target = SocketAddr::V4(listen.context(t!("порт раздачи неизвестен"))?);
        // Свой исходящий адрес на каждого друга: клиент видит разные IP.
        let socket = TcpSocket::new_v4()?;
        let tcp = match socket.bind((ip, 0).into()) {
            Ok(()) => timeout(STEP_TIMEOUT, socket.connect(target)).await??,
            Err(_) => timeout(STEP_TIMEOUT, TcpStream::connect(target)).await??,
        };
        pipe(tcp, send, recv, link).await;
        Ok(())
    }

    async fn take_label(&self, mut recv: RecvStream, labels: &Labels) -> Result<()> {
        let msg = timeout(STEP_TIMEOUT, recv.read_to_end(LABEL_LEN)).await??;
        ensure!(msg.len() == LABEL_LEN, t!("короткий запрос"));
        let (stream, hash) = msg.split_at(8);
        let hash = parse_hash(std::str::from_utf8(hash)?)?;
        // Чужие раздачи в статистику не попадут.
        if self.snapshot.borrow().hashes.contains(&hash) {
            let _ = labels.of(u64::from_be_bytes(stream.try_into()?)).set(hash);
        }
        Ok(())
    }

    // ---- сверка раздач ----

    async fn sync_loop(
        &self,
        conn: &Connection,
        friend: &Friend,
        ip: Ipv4Addr,
        traffic: &Arc<Traffic>,
    ) -> Result<()> {
        let mut snapshot = self.snapshot.subscribe();
        let mut tick = interval(SYNC_EVERY);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut last = String::new();
        let mut doors = HashMap::new();
        let started = Instant::now();
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                r = snapshot.changed() => r?,
            }
            let mine = snapshot.borrow_and_update().hashes.clone();
            let (common, friend_adds) = timeout(STEP_TIMEOUT, self.ask_sync(conn, &mine))
                .await
                .context(t!("друг не отвечает"))??;

            // Раздачу остановили, удалили или перестали ускорять: обмен по ней сразу прекращается.
            doors.retain(|hash, _| common.contains(hash));
            // Пира добавляет одна сторона: два встречных соединения клиенты всё равно закроют.
            let me = self.adds();
            let i_add = me.goes_before(friend_adds, self.endpoint.id() < friend.id);
            // Соединение, начатое через медленный relay, остаётся медленным и на прямом пути.
            let on_relay = !matches!(selected_path(conn), Some(p) if p.is_ip());
            let settling = on_relay && started.elapsed() < SETTLE;
            if settling {
                tick.reset_after(Duration::from_secs(1));
            }
            if i_add
                && !settling
                && let Err(e) = self
                    .add_friend_to(&common, &mut doors, conn, friend, ip, traffic)
                    .await
            {
                say!(t!(
                    "{name}: не добавить пира: {e}",
                    name = friend.name,
                    e = format!("{e:#}")
                ));
            }
            let nobody = !common.is_empty() && me == Adds::No && friend_adds == Adds::No;
            traffic.nobody_adds.store(nobody, Ordering::Relaxed);
            traffic.common.store(common.len(), Ordering::Relaxed);
            *traffic.only.lock().unwrap() = common.first().filter(|_| common.len() == 1).cloned();

            let mb = |n: &AtomicU64| format!("{:.1}", n.load(Ordering::Relaxed) as f64 / 1e6);
            let line = t!(
                "{name}: {path}, общих раздач {common}, соединений {links}, от друга {down} МБ, другу {up} МБ",
                name = friend.name,
                path = path_name(conn),
                common = common.len(),
                links = traffic.tunnels.load(Ordering::Relaxed),
                down = mb(&traffic.down),
                up = mb(&traffic.up),
            );
            if line != last {
                say!(line);
                last = line;
            }
        }
    }

    /// Подсказывает клиенту адрес друга в каждой общей раздаче.
    async fn add_friend_to(
        &self,
        common: &BTreeSet<String>,
        doors: &mut HashMap<String, Door>,
        conn: &Connection,
        friend: &Friend,
        ip: Ipv4Addr,
        traffic: &Arc<Traffic>,
    ) -> Result<()> {
        for hash in common {
            let door = match doors.entry(hash.clone()) {
                Entry::Occupied(e) => e.into_mut(),
                Entry::Vacant(e) => {
                    let addr = (door_ip(ip), door_port(friend.slot, hash));
                    let hash = Arc::new(OnceLock::from(hash.clone()));
                    let link = Link {
                        traffic: traffic.clone(),
                        meter: self.meter(friend.id, hash.clone()),
                    };
                    e.insert(Door::open(conn, addr.into(), hash, link).await?)
                }
            };
            self.client.ensure_peer(hash, door.addr).await?;
        }
        Ok(())
    }

    fn adds(&self) -> Adds {
        let bound = |a: SocketAddrV4| !a.ip().is_loopback();
        if !self.client.can_add_peers() {
            Adds::No
        } else if self.snapshot.borrow().listen.is_some_and(bound) {
            Adds::Reluctantly
        } else {
            Adds::Yes
        }
    }

    /// Отправляет не сами info_hash, а метки с одноразовым ключом:
    /// друг узнаёт только те раздачи, которые есть и у него.
    async fn ask_sync(
        &self,
        conn: &Connection,
        mine: &BTreeSet<String>,
    ) -> Result<(BTreeSet<String>, Adds)> {
        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce)
            .map_err(|e| anyhow::anyhow!(t!("нет случайных чисел: {e}", e)))?;
        let tags = tag_all(&nonce, mine);
        let mut msg = vec![STREAM_SYNC];
        msg.extend_from_slice(&nonce);
        tags.keys().for_each(|t| msg.extend_from_slice(t));

        let (mut send, mut recv) = conn.open_bi().await?;
        send.write_all(&msg).await?;
        send.finish()?;
        let reply = recv.read_to_end(1 + MAX_TORRENTS * TAG_LEN).await?;
        let (adds, matched) = reply.split_first().context(t!("пустой ответ"))?;
        let common = parse_tags(matched)?
            .iter()
            .filter_map(|t| tags.get(t).cloned())
            .collect();
        Ok((common, Adds::from_byte(*adds)))
    }

    async fn answer_sync(&self, mut send: SendStream, mut recv: RecvStream) -> Result<()> {
        let msg = timeout(STEP_TIMEOUT, recv.read_to_end(32 + MAX_TORRENTS * TAG_LEN)).await??;
        ensure!(msg.len() >= 32, t!("короткий запрос"));
        let (nonce, theirs) = msg.split_at(32);
        let mine = self.snapshot.borrow().hashes.clone();
        let mine = tag_all(nonce.try_into()?, &mine);
        let mut reply = vec![self.adds() as u8];
        for t in parse_tags(theirs)?.iter().filter(|t| mine.contains_key(*t)) {
            reply.extend_from_slice(t);
        }
        send.write_all(&reply).await?;
        send.finish()?;
        Ok(())
    }

    // ---- загрузка через сервер ----

    /// У сервера спрашивает, что он качает, а у человека, какие серверы он нам открыл.
    async fn loader_loop(&self, conn: &Connection, friend: &Friend) -> Result<()> {
        if self.loader().is_some() {
            return std::future::pending().await;
        }
        loop {
            if friend.loader.is_some() {
                self.watch_loader(conn, friend.id).await;
                sleep(REPORT_EVERY).await;
            } else {
                // У старых версий программы этого вопроса нет, они молчат.
                if let Ok(offers) = self.ask_offers(conn).await {
                    self.take_offers(friend, offers)?;
                }
                sleep(SYNC_EVERY).await;
            }
        }
    }

    async fn watch_loader(&self, conn: &Connection, id: EndpointId) {
        let mut report = self.ask_loader(conn, &Ask::List).await;
        // Права меняют и без связи с сервером, поэтому сверяем их при каждом ответе.
        let wanted = self.store.load().ok().and_then(|s| s.wanted_members(id));
        if let (Ok(r), Some(wanted)) = (&report, wanted)
            && r.members != Some(wanted.iter().map(|m| m.id).collect())
        {
            report = self.ask_loader(conn, &Ask::Members(wanted)).await;
        }
        match report {
            Ok(report) => drop(self.reports.lock().unwrap().insert(id, report)),
            Err(e) => say!(t!("Сервер не ответил: {e}", e = format!("{e:#}"))),
        }
    }

    pub fn loader_report(&self, id: EndpointId) -> Option<Report> {
        self.reports.lock().unwrap().get(&id).cloned()
    }

    fn connection(&self, id: EndpointId) -> Option<Connection> {
        let sessions = self.sessions.lock().unwrap();
        sessions.get(&id).map(|s| s.conn.clone())
    }

    /// Передаёт просьбу серверу, если он на связи.
    pub async fn tell_loader(&self, id: EndpointId, ask: &Ask) -> Result<()> {
        let conn = self.connection(id).context(t!("сервер не в сети"))?;
        let report = self.ask_loader(&conn, ask).await?;
        self.reports.lock().unwrap().insert(id, report);
        Ok(())
    }

    async fn ask_loader(&self, conn: &Connection, ask: &Ask) -> Result<Report> {
        let reply = timeout(LOADER_TIMEOUT, async {
            let (mut send, mut recv) = conn.open_bi().await?;
            send.write_all(&[STREAM_LOADER]).await?;
            send.write_all(&serde_json::to_vec(ask)?).await?;
            send.finish()?;
            anyhow::Ok(recv.read_to_end(MAX_ANSWER).await?)
        });
        let reply = reply.await.context(t!("сервер не отвечает"))??;
        let answer: std::result::Result<Report, String> = serde_json::from_slice(&reply)?;
        // Сервер отвечает по-русски, переводим у себя.
        let mut report = answer.map_err(|e| anyhow::Error::msg(foreign(&e)))?;
        for job in &mut report.jobs {
            job.error = job.error.as_deref().map(foreign);
        }
        Ok(report)
    }

    fn loader(&self) -> Option<&Loader> {
        match &self.client {
            TorrentClient::Loader(l) => Some(l),
            _ => None,
        }
    }

    async fn answer_loader(
        &self,
        id: EndpointId,
        mut send: SendStream,
        mut recv: RecvStream,
    ) -> Result<()> {
        let ask = timeout(LOADER_TIMEOUT, recv.read_to_end(MAX_ASK)).await??;
        let answer = match serde_json::from_slice(&ask) {
            Ok(ask) => self.obey(id, ask).await.map_err(|e| format!("{e:#}")),
            Err(_) => Err(t!("сервер не понял просьбу, обновите его").to_string()),
        };
        send.write_all(&serde_json::to_vec(&answer)?).await?;
        send.finish()?;
        Ok(())
    }

    /// Сюда попадают только те, кого владелец пустил: остальным соединение закрывается сразу.
    async fn obey(&self, id: EndpointId, ask: Ask) -> Result<Report> {
        let loader = self.loader().context(t!("это не сервер"))?;
        // Право могли забрать уже после того, как соединение открылось.
        let state = self.store.load()?;
        ensure!(state.friend(id).is_some(), t!("доступ закрыт"));
        let owner = state.owner == Some(id);
        match ask {
            Ask::List => {}
            Ask::Add { hash, source } => loader.add(id, &hash, source).await?,
            Ask::Remove { hash } => loader.remove(id, owner, &hash).await?,
            Ask::Members(members) => {
                ensure!(owner, t!("права меняет только владелец сервера"));
                let gone = self.store.update(|s| s.set_members(&members))?;
                self.cut_off(&gone);
                loader.forget(&gone).await?;
            }
        }
        let mut report = loader.report(id, owner).await;
        if owner {
            let friends = self.store.load()?.friends.into_iter().map(|f| f.id);
            report.members = Some(friends.filter(|f| *f != id).collect());
        }
        Ok(report)
    }

    fn cut_off(&self, people: &BTreeSet<EndpointId>) {
        let sessions = self.sessions.lock().unwrap();
        for s in people.iter().filter_map(|id| sessions.get(id)) {
            s.conn.close(CODE_DENIED.into(), b"denied");
        }
    }

    async fn ask_offers(&self, conn: &Connection) -> Result<Vec<Offer>> {
        let reply = timeout(STEP_TIMEOUT, async {
            let (mut send, mut recv) = conn.open_bi().await?;
            send.write_all(&[STREAM_OFFERS]).await?;
            send.finish()?;
            anyhow::Ok(recv.read_to_end(MAX_ANSWER).await?)
        });
        Ok(serde_json::from_slice(&reply.await??)?)
    }

    async fn answer_offers(&self, id: EndpointId, mut send: SendStream) -> Result<()> {
        let offers = self.store.load()?.offers_for(id);
        send.write_all(&serde_json::to_vec(&offers)?).await?;
        send.finish()?;
        Ok(())
    }

    fn take_offers(&self, friend: &Friend, offers: Vec<Offer>) -> Result<()> {
        let me = self.endpoint.id();
        let news = |s: &mut State| s.take_offers(friend.id, me, &offers);
        // Обычно ничего не меняется, тогда и файл не переписываем.
        let (added, removed) = news(&mut self.store.load()?)?;
        if added.is_empty() && removed.is_empty() {
            return Ok(());
        }
        self.store.update(news)?;
        for host in added {
            self.notice(t!(
                "{name}: теперь можно качать через сервер {host}",
                name = friend.name,
                host
            ));
        }
        for host in removed {
            self.notice(t!(
                "{name}: доступ к серверу {host} закрыт",
                name = friend.name,
                host
            ));
        }
        Ok(())
    }

    /// Просит сервер скачать раздачу из нашего клиента.
    pub async fn load_through(&self, id: EndpointId, hash: &str) -> Result<()> {
        // Приватных раздач здесь нет, поэтому на сервер они не попадут.
        let known = self.available.lock().unwrap().contains(hash);
        ensure!(known, t!("эту раздачу нельзя качать через сервер"));
        let ask = Ask::Add {
            hash: hash.into(),
            source: self.client.source(hash).await?,
        };
        self.tell_loader(id, &ask).await
    }
}

/// Рассказ о нескольких серверах занимает меньше килобайта.
const MAX_CARD: usize = 16 * 1024;

async fn ask_card(
    conn: &Connection,
    store: &Store,
    id: EndpointId,
    (mark, card): (String, Vec<u8>),
) -> Result<()> {
    let (mut send, mut recv) = conn.open_bi().await?;
    send.write_all(&[STREAM_RELAYS]).await?;
    send.write_all(&card).await?;
    send.finish()?;
    let using: BTreeSet<String> = serde_json::from_slice(&recv.read_to_end(MAX_CARD).await?)?;
    if store.load()?.told(id, &mark, using.clone(), now()) {
        store.update(|s| Ok(s.told(id, &mark, using, now())))?;
    }
    Ok(())
}

fn tag_all(nonce: &[u8; 32], hashes: &BTreeSet<String>) -> HashMap<Tag, String> {
    hashes
        .iter()
        .take(MAX_TORRENTS)
        .map(|h| {
            let full = blake3::keyed_hash(nonce, h.as_bytes());
            (
                full.as_bytes()[..TAG_LEN]
                    .try_into()
                    .expect("16 из 32 байт"),
                h.clone(),
            )
        })
        .collect()
}

fn parse_tags(b: &[u8]) -> Result<HashSet<Tag>> {
    ensure!(b.len().is_multiple_of(TAG_LEN), t!("неверная длина списка"));
    Ok(b.as_chunks::<TAG_LEN>().0.iter().copied().collect())
}

/// Может ли сторона подсказать своему клиенту адрес друга. Старые версии понимают только 1 и 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Adds {
    No = 0,
    Yes = 1,
    /// Клиент привязан к VPN: нового адреса для него не взять, см. `door_ip`.
    /// Поэтому пусть лучше подсказывает другая сторона.
    Reluctantly = 2,
}

impl Adds {
    fn from_byte(b: u8) -> Self {
        match b {
            1 => Self::Yes,
            2 => Self::Reluctantly,
            _ => Self::No,
        }
    }

    /// Кому подсказывать, если могут оба. При равенстве решает меньший ключ.
    fn goes_before(self, other: Self, smaller_key: bool) -> bool {
        match (self, other) {
            (Self::No, _) => false,
            (_, Self::No) | (Self::Yes, Self::Reluctantly) => true,
            (Self::Reluctantly, Self::Yes) => false,
            _ => smaller_key,
        }
    }
}

/// Локальный адрес друга в одной раздаче. Вместе с ним закрываются и все соединения через него.
struct Door {
    addr: SocketAddr,
    _tasks: JoinSet<()>,
}

impl Door {
    async fn open(
        conn: &Connection,
        addr: SocketAddr,
        hash: Arc<OnceLock<String>>,
        link: Link,
    ) -> Result<Self> {
        // Постоянный порт удобнее клиенту; если он занят, подойдёт любой.
        let listener = match TcpListener::bind(addr).await {
            Ok(l) => l,
            Err(_) => TcpListener::bind((addr.ip(), 0))
                .await
                .context(t!("не открыть локальный порт"))?,
        };
        let addr = listener.local_addr()?;
        let mut tasks = JoinSet::new();
        tasks.spawn(accept_local(
            conn.clone(),
            listener,
            addr,
            hash,
            link.into(),
        ));
        Ok(Self {
            addr,
            _tasks: tasks,
        })
    }
}

/// После неудачных подключений qBittorrent надолго забывает про адрес, даже если его подсказать снова.
/// Поэтому каждый раз берём новый: 127.77.*.N. С адресом VPN-интерфейса так не получится.
fn door_ip(ip: Ipv4Addr) -> Ipv4Addr {
    let [a, b, _, d] = ip.octets();
    match getrandom::u32() {
        Ok(n) if ip.is_loopback() => Ipv4Addr::new(a, b, n as u8, d),
        _ => ip,
    }
}

/// У каждой раздачи свой порт. Временные порты Windows (с 49152) не занимаем.
fn door_port(slot: u8, hash: &str) -> u16 {
    let h = blake3::hash(format!("{slot} {hash}").as_bytes());
    20_000 + u16::from_le_bytes([h.as_bytes()[0], h.as_bytes()[1]]) % 25_000
}

/// Наш клиент подключился к локальному адресу друга: ведём соединение в туннель.
async fn accept_local(
    conn: Connection,
    listener: TcpListener,
    addr: SocketAddr,
    hash: Arc<OnceLock<String>>,
    link: Arc<Link>,
) {
    let mut open = JoinSet::new();
    loop {
        let accepted = tokio::select! {
            r = listener.accept() => r,
            Some(_) = open.join_next() => continue,
        };
        let Ok((tcp, from)) = accepted else {
            sleep(Duration::from_millis(100)).await;
            continue;
        };
        // Адрес VPN-интерфейса может быть виден снаружи, пускаем только этот компьютер.
        if !from.ip().is_loopback() && from.ip() != addr.ip() {
            continue;
        }
        let (conn, hash, link) = (conn.clone(), hash.clone(), link.clone());
        open.spawn(async move {
            let Ok(Ok((mut send, recv))) = timeout(STEP_TIMEOUT, conn.open_bi()).await else {
                return;
            };
            if send.write_all(&[STREAM_TUNNEL]).await.is_ok() {
                let label = send_label(&conn, send.id().into(), hash.get().map_or("", |h| h));
                let _ = tokio::join!(label, pipe(tcp, send, recv, &link));
            }
        });
    }
}

const LABEL_LEN: usize = 8 + 40;

/// Говорит другу, какая раздача идёт по этому потоку. Без этого обмен тоже работает.
async fn send_label(conn: &Connection, stream: u64, hash: &str) -> Result<()> {
    let (mut send, _recv) = conn.open_bi().await?;
    send.write_all(&[STREAM_LABEL]).await?;
    send.write_all(&stream.to_be_bytes()).await?;
    send.write_all(hash.as_bytes()).await?;
    send.finish()?;
    // Пока друг не прочитал, поток закрывать нельзя.
    let _ = send.stopped().await;
    Ok(())
}

/// Раздачи, которые друг назвал для своих туннелей. Имя и сам туннель приходят в любом порядке.
#[derive(Default)]
struct Labels(Mutex<HashMap<u64, Arc<OnceLock<String>>>>);

impl Labels {
    fn of(&self, stream: u64) -> Arc<OnceLock<String>> {
        let mut all = self.0.lock().unwrap();
        // Имя без туннеля хранить незачем, и копить их другу не даём.
        if all.len() >= MAX_LABELS {
            all.retain(|_, l| Arc::strong_count(l) > 1);
        }
        all.entry(stream).or_default().clone()
    }

    fn forget(&self, stream: u64) {
        self.0.lock().unwrap().remove(&stream);
    }
}

const MAX_LABELS: usize = 1000;

/// Куда записывать байты одного соединения.
struct Link {
    traffic: Arc<Traffic>,
    meter: Option<Meter>,
}

impl Link {
    fn count(&self, sum: Sum) {
        self.traffic.down.fetch_add(sum.down, Ordering::Relaxed);
        self.traffic.up.fetch_add(sum.up, Ordering::Relaxed);
        if let Some(meter) = &self.meter {
            meter.count(sum, || self.traffic.only.lock().unwrap().clone());
        }
    }
}

/// Считает открытые соединения. Соединение могут и оборвать, поэтому вычитаем в `drop`.
struct Counted<'a>(&'a AtomicUsize);

impl<'a> Counted<'a> {
    fn new(n: &'a AtomicUsize) -> Self {
        n.fetch_add(1, Ordering::Relaxed);
        Self(n)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn pipe(tcp: TcpStream, send: SendStream, recv: RecvStream, link: &Link) {
    let _ = tcp.set_nodelay(true);
    let _counted = Counted::new(&link.traffic.tunnels);
    let (from_client, to_client) = tcp.into_split();
    let _ = tokio::try_join!(
        copy_counted(from_client, send, |up| link.count(Sum { up, down: 0 })),
        copy_counted(recv, to_client, |down| link.count(Sum { down, up: 0 }))
    );
}

async fn copy_counted(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    count: impl Fn(u64),
) -> std::io::Result<()> {
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = from.read(&mut buf).await?;
        if n == 0 {
            return to.shutdown().await;
        }
        to.write_all(&buf[..n]).await?;
        count(n as u64);
    }
}

fn selected_path(conn: &Connection) -> Option<TransportAddr> {
    let paths = conn.paths();
    paths
        .iter()
        .find(|p| p.is_selected())
        .map(|p| p.remote_addr().clone())
}

fn path_name(conn: &Connection) -> String {
    match selected_path(conn) {
        Some(TransportAddr::Relay(url)) => {
            t!(
                "через relay {host}",
                host = url.host_str().unwrap_or_default()
            )
        }
        Some(_) => t!("напрямую").to_string(),
        None => t!("путь выбирается").to_string(),
    }
}

/// Где ждать подключений нашего клиента к другу и откуда самим подключаться к клиенту.
/// Обычно это отдельный 127.77.0.N, но клиент, привязанный к VPN, до 127.* не достаёт.
fn friend_ip(snapshot: &Snapshot, slot: u8) -> Ipv4Addr {
    match snapshot.listen {
        Some(a) if !a.ip().is_loopback() => *a.ip(),
        _ => Ipv4Addr::new(127, 77, 0, slot),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        loader::Member,
        state::{ClientConfig, InviteCode, State},
    };
    use iroh::{
        EndpointAddr, RelayMode, SecretKey, address_lookup::memory::MemoryLookup, endpoint::presets,
    };

    const HASH: &str = "abcdef0123456789abcdef0123456789abcdef01";
    const OTHER: &str = "0000000000000000000000000000000000000000";

    async fn endpoint(lookup: &MemoryLookup) -> Endpoint {
        let ep = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .secret_key(SecretKey::generate())
            .address_lookup(lookup.clone())
            .alpns(vec![PEER_ALPN.to_vec(), INVITE_ALPN.to_vec()])
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .bind()
            .await
            .unwrap();
        let addrs = ep.bound_sockets().into_iter().filter(|a| a.is_ipv4());
        lookup.add_endpoint_info(addrs.fold(EndpointAddr::new(ep.id()), |a, s| a.with_ip_addr(s)));
        ep
    }

    fn store(ep: &Endpoint) -> Store {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/target/test-data");
        Store::open(std::path::Path::new(dir).join(ep.id().to_string())).unwrap()
    }

    fn node(ep: Endpoint, store: &Store, port: u16) -> Arc<Node> {
        let config = ClientConfig::Manual {
            port,
            hashes: vec![HASH.into()],
        };
        let client = TorrentClient::new(&config).unwrap();
        let node = Node::new(ep, store.clone(), Ledger::open(store.clone()), client);
        tokio::spawn(node.clone().run());
        node
    }

    async fn until(store: &Store, ok: impl Fn(&State) -> bool) {
        timeout(Duration::from_secs(20), async {
            while !ok(&store.load().unwrap()) {
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("состояние не наступило вовремя");
    }

    /// Вместо торрент-клиента: возвращает то, что прислали, и считает соединения.
    async fn echo() -> (u16, Arc<AtomicUsize>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (port, count) = (
            l.local_addr().unwrap().port(),
            Arc::new(AtomicUsize::new(0)),
        );
        let c = count.clone();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                let c = c.clone();
                tokio::spawn(async move {
                    // Пустые соединения это проверка, что клиент запущен.
                    if s.peek(&mut [0]).await.is_ok_and(|n| n > 0) {
                        c.fetch_add(1, Ordering::Relaxed);
                    }
                    let (mut r, mut w) = s.split();
                    let _ = tokio::io::copy(&mut r, &mut w).await;
                });
            }
        });
        (port, count)
    }

    async fn try_tunnel(conn: &Connection) -> Result<Vec<u8>> {
        let (mut send, mut recv) = conn.open_bi().await?;
        send.write_all(&[STREAM_TUNNEL]).await?;
        send.write_all(b"hello").await?;
        send.finish()?;
        Ok(timeout(STEP_TIMEOUT, recv.read_to_end(100)).await??)
    }

    #[test]
    fn exactly_one_side_adds_peers() {
        use Adds::*;
        for me in [No, Yes, Reluctantly] {
            assert_eq!(Adds::from_byte(me as u8), me);
            for friend in [No, Yes, Reluctantly] {
                let sides = [me.goes_before(friend, true), friend.goes_before(me, false)];
                let adding = sides.iter().filter(|s| **s).count();
                assert_eq!(adding, usize::from((me, friend) != (No, No)));
            }
        }
        assert!(Yes.goes_before(Reluctantly, false));
    }

    #[tokio::test]
    async fn stranger_gets_nothing_and_removed_friend_is_cut_off() {
        let lookup = MemoryLookup::new();
        let (port, hits) = echo().await;
        let (host, guest) = (endpoint(&lookup).await, endpoint(&lookup).await);
        let (host_id, st) = (host.id(), store(&host));
        let _node = node(host, &st, port);

        let conn = guest.connect(host_id, PEER_ALPN).await.unwrap();
        assert!(!matches!(try_tunnel(&conn).await, Ok(b) if !b.is_empty()));
        conn.closed().await;
        assert_eq!(hits.load(Ordering::Relaxed), 0);

        // Чужой секрет приглашения тоже не помогает.
        let conn = guest.connect(host_id, INVITE_ALPN).await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        send.write_all(&[7; INVITE_SECRET_LEN]).await.unwrap();
        send.finish().unwrap();
        assert_eq!(recv.read_to_end(1).await.unwrap(), [0]);
        conn.close(CODE_BYE.into(), b"");
        assert!(st.load().unwrap().friends.is_empty());

        st.update(|s| s.add_friend(guest.id(), "guest", None))
            .unwrap();
        let conn = guest.connect(host_id, PEER_ALPN).await.unwrap();
        assert_eq!(try_tunnel(&conn).await.unwrap(), b"hello");
        assert_eq!(hits.load(Ordering::Relaxed), 1);

        st.update(|s| Ok(s.remove_friend("guest"))).unwrap();
        timeout(POLL * 3, conn.closed())
            .await
            .expect("удалённый друг остался на связи");
    }

    #[tokio::test]
    async fn only_owner_changes_access_to_loader() {
        let lookup = MemoryLookup::new();
        let (server, owner) = (endpoint(&lookup).await, endpoint(&lookup).await);
        let (friend, stranger) = (endpoint(&lookup).await, endpoint(&lookup).await);
        let (id, st) = (server.id(), store(&server));
        st.update(|s| {
            s.owner = Some(owner.id());
            s.add_friend(owner.id(), "owner", None)
        })
        .unwrap();
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/target/test-data/loader");
        let config = ClientConfig::Loader { dir: dir.into() };
        let client = TorrentClient::new(&config).unwrap();
        let node = Node::new(server, st.clone(), Ledger::open(st.clone()), client);
        tokio::spawn(node.clone().run());

        let member = |ep: &Endpoint| Member {
            id: ep.id(),
            name: "x".into(),
        };
        let dial = |ep: &Endpoint| {
            let ep = ep.clone();
            async move { ep.connect(id, PEER_ALPN).await.unwrap() }
        };
        // Просьбы отправляет любой узел, здесь важен только ключ соединения.
        let ask = |conn, ask| {
            let node = node.clone();
            async move { node.ask_loader(&conn, &ask).await }
        };

        // Чужому и другу без разрешения не отвечаем вообще.
        for ep in [&stranger, &friend] {
            assert!(ask(dial(ep).await, Ask::List).await.is_err());
        }

        let by_owner = dial(&owner).await;
        let report = ask(by_owner.clone(), Ask::Members(vec![member(&friend)])).await;
        assert_eq!(report.unwrap().members, Some(BTreeSet::from([friend.id()])));

        // Друг видит только своё, списка людей не получает и права не меняет.
        let by_friend = dial(&friend).await;
        let report = ask(by_friend.clone(), Ask::List).await.unwrap();
        assert!(report.members.is_none() && report.jobs.is_empty());
        let grab = Ask::Members(vec![member(&friend), member(&stranger)]);
        let e = ask(by_friend.clone(), grab).await.unwrap_err();
        assert!(e.to_string().contains("только владелец"), "{e}");
        assert!(st.load().unwrap().friend(stranger.id()).is_none());
        assert!(ask(dial(&stranger).await, Ask::List).await.is_err());

        // Право забрали: соединение рвётся сразу, новое не открыть.
        ask(by_owner, Ask::Members(vec![])).await.unwrap();
        timeout(POLL, by_friend.closed())
            .await
            .expect("друг без права остался на связи");
        assert!(ask(dial(&friend).await, Ask::List).await.is_err());
        assert!(st.load().unwrap().friend(owner.id()).is_some());
    }

    /// Ответ на приглашение потерялся, а друг тем временем дозвонился сам.
    #[tokio::test]
    async fn lost_answer_to_invite_is_asked_again() {
        let lookup = MemoryLookup::new();
        let (port, _) = echo().await;
        let (a, b) = (endpoint(&lookup).await, endpoint(&lookup).await);
        let (a_id, b_id, sa, sb) = (a.id(), b.id(), store(&a), store(&b));
        sa.update(|s| s.add_friend(b_id, "b", None)).unwrap();
        sb.update(|s| s.add_friend(a_id, "a", None)).unwrap();
        let (_na, nb) = (node(a, &sa, port), node(b, &sb, port));
        // `b` сам пока не звонит, поэтому связь открывает `a`.
        nb.dialing.lock().unwrap().insert(a_id);
        let online = async {
            while nb.connection(a_id).is_none() {
                sleep(Duration::from_millis(50)).await;
            }
        };
        timeout(Duration::from_secs(30), online).await.unwrap();
        sb.update(|s| s.add_friend(a_id, "a", Some([7; INVITE_SECRET_LEN])))
            .unwrap();
        nb.dialing.lock().unwrap().remove(&a_id);
        until(&sb, |s| s.friend(a_id).is_some_and(|f| f.pending.is_none())).await;
        assert!(nb.connection(a_id).is_some(), "связь не прервалась");
    }

    #[tokio::test]
    async fn friends_learn_about_new_relay_before_we_move() {
        let lookup = MemoryLookup::new();
        let (port, _) = echo().await;
        let (a, b) = (endpoint(&lookup).await, endpoint(&lookup).await);
        let (a_id, b_id, sa, sb) = (a.id(), b.id(), store(&a), store(&b));
        sa.update(|s| s.add_friend(b_id, "b", None)).unwrap();
        sb.update(|s| s.add_friend(a_id, "a", None)).unwrap();
        let (na, nb) = (node(a, &sa, port), node(b, &sb, port));
        // Первый рассказ проходит сам, как только друзья встретились.
        let empty = State::default().relays_mark();
        until(&sa, |s| s.friend(b_id).is_some_and(|f| f.told == empty)).await;

        let relay = Relay::create("relay.example.org").unwrap();
        sa.update(|s| Ok(s.add_relay(relay.clone(), None, true)))
            .unwrap();
        na.tell_everyone().await;
        let (mine, his) = (sa.load().unwrap(), sb.load().unwrap());
        assert_eq!(his.active_relays(), [relay]);
        assert_eq!(his.relays[0].from, Some(a_id));
        assert_eq!(mine.friend(b_id).unwrap().told, mine.relays_mark());
        assert_eq!(mine.friend(b_id).unwrap().relays, mine.relays_in_use());
        timeout(STEP_TIMEOUT, nb.relays_changed.notified())
            .await
            .expect("друг не переподключается");
        assert_eq!(nb.take_notices().len(), 1);
    }

    #[tokio::test]
    async fn invite_then_sync_then_tunnel() {
        let lookup = MemoryLookup::new();
        let (port, _) = echo().await;
        let (a, b) = (endpoint(&lookup).await, endpoint(&lookup).await);
        let (a_id, b_id, sa, sb) = (a.id(), b.id(), store(&a), store(&b));
        let code = sa
            .update(|s| s.create_invite(a_id, 60, now(), false))
            .unwrap();
        let code = InviteCode::decode(&code).unwrap();
        sb.update(|s| s.add_friend(code.id, "a", Some(code.secret)))
            .unwrap();
        let (na, nb) = (node(a, &sa, port), node(b, &sb, port));

        until(&sa, |s| s.friend(b_id).is_some()).await;
        until(&sb, |s| s.friend(a_id).is_some_and(|f| f.pending.is_none())).await;
        assert!(
            sa.update(|s| Ok(s.redeem_invite(&code.secret, now())))
                .unwrap()
                .is_none()
        );

        let conn = timeout(Duration::from_secs(30), async {
            loop {
                let conn = nb
                    .sessions
                    .lock()
                    .unwrap()
                    .get(&a_id)
                    .map(|s| s.conn.clone());
                if let Some(c) = conn {
                    break c;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("сессия не установилась");
        assert!(na.snapshot.borrow().listen.is_some());

        let mine = BTreeSet::from([HASH.to_string(), OTHER.to_string()]);
        let (common, adds) = nb.ask_sync(&conn, &mine).await.unwrap();
        assert_eq!(common, BTreeSet::from([HASH.to_string()]));
        assert_eq!(adds, Adds::No);

        // Раздачу, которую друг не ускоряет, он и не покажет.
        let pick = |on: bool, hash: &str| {
            sa.update(|s| {
                (s.only_chosen, s.chosen) = (on, BTreeSet::from([hash.to_string()]));
                Ok(())
            })
            .unwrap();
            na.apply_choice().unwrap();
        };
        for (on, hash, seen) in [(true, OTHER, 0), (true, HASH, 1), (false, OTHER, 1)] {
            pick(on, hash);
            assert_eq!(nb.ask_sync(&conn, &mine).await.unwrap().0.len(), seen);
            assert_eq!(na.client_status(), Ok((1, seen)));
        }

        // Локальный адрес друга ведёт в его клиент. Номер отдельный от соседних тестов.
        let traffic = Arc::default();
        let addr = (Ipv4Addr::new(127, 77, 0, 77), door_port(77, HASH));
        let hash = Arc::new(OnceLock::from(HASH.to_string()));
        let link = Link {
            traffic: Arc::clone(&traffic),
            meter: nb.meter(na.endpoint.id(), hash.clone()),
        };
        let door = Door::open(&conn, addr.into(), hash, link).await.unwrap();
        let addr = door.addr;
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        tcp.write_all(b"ping").await.unwrap();
        let mut buf = [0; 4];
        timeout(STEP_TIMEOUT, tcp.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf, b"ping");
        // Обе стороны знают, кто и в какой раздаче это передал.
        let four = Sum { down: 4, up: 4 };
        assert_eq!(nb.ledger.person(na.endpoint.id()), four);
        assert_eq!(nb.ledger.torrent(HASH)[0].sum, four);
        tcp.write_all(b"ping").await.unwrap();
        timeout(STEP_TIMEOUT, async {
            while na.ledger.torrent(HASH).is_empty() {
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("друг не узнал, какая это раздача");

        // Раздачу перестали ускорять: обрываются и новые, и уже открытые соединения.
        drop(door);
        let end = timeout(STEP_TIMEOUT, tcp.read(&mut buf)).await.unwrap();
        assert!(!matches!(end, Ok(n) if n > 0));
        assert!(TcpStream::connect(addr).await.is_err());
        assert_eq!(traffic.tunnels.load(Ordering::Relaxed), 0);
    }
}
