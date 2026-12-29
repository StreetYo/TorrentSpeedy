//! Связь с торрент-клиентом на этом же компьютере.

use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use tokio::{net::TcpStream, time::timeout};

use crate::{
    loader::{Loader, Source},
    state::ClientConfig,
    t,
    utorrent::Utorrent,
};

pub const PASSWORD_ENV: &str = "TORRENTSPEEDY_QB_PASSWORD";

/// Пароль лежит в хранилище паролей Windows, а не в папке данных.
fn password_entry(url: &str) -> Result<keyring::Entry> {
    Ok(keyring::Entry::new("TorrentSpeedy", url)?)
}

pub fn save_password(url: &str, password: &str) -> Result<()> {
    password_entry(url)?
        .set_password(password)
        .context(t!("не сохранить пароль в хранилище Windows"))
}

fn stored_password(url: &str) -> Option<String> {
    std::env::var(PASSWORD_ENV)
        .ok()
        .or_else(|| password_entry(url).ok()?.get_password().ok())
}

/// Повторять вход с тем же паролем нельзя: после пяти ошибок qBittorrent блокирует адрес.
#[derive(Debug)]
pub struct WrongPassword;

impl std::fmt::Display for WrongPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        t!("qBittorrent не принял логин или пароль").fmt(f)
    }
}

impl std::error::Error for WrongPassword {}

/// Клиент закрыт или ещё не успел запуститься. Внутри текст для пользователя.
#[derive(Debug)]
pub struct NotRunning(pub String);

impl std::fmt::Display for NotRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotRunning {}

/// Что программа знает о клиенте прямо сейчас.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Snapshot {
    /// Куда подключаться к клиенту: его адрес на этом компьютере и порт раздачи.
    pub listen: Option<SocketAddrV4>,
    /// info_hash активных и точно не приватных раздач.
    pub hashes: BTreeSet<String>,
    /// Вся загрузка клиента, байт в секунду, если он её сообщает.
    pub down: Option<u64>,
}

/// Раздача в клиенте, как её показать в окне.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct LocalTorrent {
    pub hash: String,
    /// Пусто, если клиент не сообщает названий.
    pub name: String,
    /// От 0 до 1, если клиент это сообщает.
    pub progress: Option<f64>,
    pub size: Option<u64>,
    /// Сколько всего скачал и отдал сам клиент, вместе с обменом через программу.
    pub down: Option<u64>,
    pub up: Option<u64>,
    /// Байт в секунду.
    pub speed: Option<u64>,
    /// Сколько секунд осталось.
    pub eta: Option<u64>,
}

#[derive(Clone)]
pub enum TorrentClient {
    Qbittorrent(Arc<Qbittorrent>),
    Utorrent(Arc<Utorrent>),
    Manual { port: u16, hashes: BTreeSet<String> },
    Loader(Arc<Loader>),
}

impl TorrentClient {
    pub fn new(config: &ClientConfig) -> Result<Self> {
        Ok(match config {
            ClientConfig::Qbittorrent { url, user } => {
                Self::Qbittorrent(Arc::new(Qbittorrent::new(url, user, stored_password(url))?))
            }
            ClientConfig::Utorrent { dir } => Self::Utorrent(Arc::new(Utorrent::new(dir))),
            ClientConfig::Manual { port, hashes } => Self::Manual {
                port: *port,
                hashes: hashes.iter().cloned().collect(),
            },
            ClientConfig::Loader { dir } => Self::Loader(Arc::new(Loader::open(dir)?)),
        })
    }

    pub fn can_add_peers(&self) -> bool {
        matches!(self, Self::Qbittorrent(_) | Self::Loader(_))
    }

    pub async fn snapshot(&self) -> Result<Snapshot> {
        match self {
            Self::Qbittorrent(q) => q.snapshot().await,
            Self::Utorrent(u) => {
                let u = u.clone();
                let snapshot = tokio::task::spawn_blocking(move || u.snapshot()).await??;
                // В Windows порт уже проверен, а чужая сетевая программа могла бы ответить и за него.
                if cfg!(windows) {
                    return Ok(snapshot);
                }
                probe(snapshot).await
            }
            Self::Manual { port, hashes } => {
                probe(Snapshot {
                    listen: Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, *port)),
                    hashes: hashes.clone(),
                    down: None,
                })
                .await
            }
            Self::Loader(l) => l.snapshot().await,
        }
    }

    /// Названия и готовность раздач. Среди них есть приватные и остановленные, их отсеивает снимок.
    pub async fn torrents(&self) -> Result<Vec<LocalTorrent>> {
        Ok(match self {
            Self::Qbittorrent(q) => q.torrents().await?,
            Self::Utorrent(u) => u.torrents(),
            Self::Manual { hashes, .. } => hashes
                .iter()
                .map(|h| LocalTorrent {
                    hash: h.clone(),
                    ..Default::default()
                })
                .collect(),
            Self::Loader(_) => vec![],
        })
    }

    /// Описание раздачи для сервера: torrent-файл, а если его нет, magnet-ссылка.
    pub async fn source(&self, hash: &str) -> Result<Source> {
        let file = match self {
            Self::Qbittorrent(q) => q.export(hash).await,
            Self::Utorrent(u) => u.export(hash),
            _ => None,
        };
        match file {
            Some(file) => Source::torrent(&file),
            None => Ok(Source::Magnet(format!("magnet:?xt=urn:btih:{hash}"))),
        }
    }

    /// Добавляет `peer` в раздачу, если его там ещё нет.
    pub async fn ensure_peer(&self, hash: &str, peer: SocketAddr) -> Result<()> {
        match self {
            Self::Qbittorrent(q) => q.ensure_peer(hash, peer).await,
            Self::Loader(l) => l.ensure_peer(hash, peer).await,
            _ => Ok(()),
        }
    }
}

/// У таких клиентов нет API, поэтому проверяем, что порт раздачи вообще отвечает.
async fn probe(snapshot: Snapshot) -> Result<Snapshot> {
    let addr = snapshot.listen.context(t!("порт раздачи неизвестен"))?;
    let open = timeout(Duration::from_secs(2), TcpStream::connect(addr)).await;
    if !matches!(open, Ok(Ok(_))) {
        let port = addr.port();
        bail!(NotRunning(t!(
            "торрент-клиент не запущен: порт {port} не отвечает",
            port
        )));
    }
    Ok(snapshot)
}

pub struct Qbittorrent {
    http: reqwest::Client,
    base: Url,
    user: String,
    password: Option<String>,
    denied: AtomicBool,
    version_ok: AtomicBool,
}

#[derive(Deserialize)]
struct Preferences {
    listen_port: u16,
    #[serde(default)]
    random_port: bool,
    /// Пусто: клиент работает через все интерфейсы.
    #[serde(default)]
    current_network_interface: String,
    #[serde(default)]
    current_interface_name: String,
    #[serde(default)]
    current_interface_address: String,
}

#[derive(Deserialize)]
struct Torrent {
    hash: String,
    state: String,
    /// Поле есть в qBittorrent 5.0 и новее; пока метаданных нет, приходит null.
    #[serde(default)]
    private: Option<bool>,
    name: String,
    progress: f64,
    #[serde(default)]
    dlspeed: i64,
    #[serde(default)]
    size: i64,
    #[serde(default)]
    downloaded: i64,
    #[serde(default)]
    uploaded: i64,
    #[serde(default)]
    eta: i64,
}

/// Так qBittorrent обозначает «неизвестно когда».
const NEVER: i64 = 8_640_000;

#[derive(Deserialize)]
struct Peers {
    #[serde(default)]
    peers: std::collections::HashMap<String, serde::de::IgnoredAny>,
}

impl Qbittorrent {
    pub fn new(url: &str, user: &str, password: Option<String>) -> Result<Self> {
        // iroh собирает reqwest без криптопровайдера, без этой строки Client::build паникует.
        // Ошибка означает, что провайдер уже задан. Сам TLS здесь не нужен: адрес всегда http://127.0.0.1.
        let _ = Arc::unwrap_or_clone(iroh::tls::default_provider()).install_default();
        Ok(Self {
            http: reqwest::Client::builder()
                .cookie_store(true)
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .build()?,
            base: local_url(url)?,
            user: user.into(),
            password,
            denied: AtomicBool::new(false),
            version_ok: AtomicBool::new(false),
        })
    }

    async fn login(&self) -> Result<()> {
        let Some(password) = &self.password else {
            bail!(WrongPassword);
        };
        if self.denied.load(Ordering::Relaxed) {
            bail!(WrongPassword);
        }
        let r = self
            .http
            .post(self.base.join("api/v2/auth/login")?)
            .form(&[("username", &self.user), ("password", password)])
            .send()
            .await?;
        let ok = r.status().is_success() && r.text().await?.trim() != "Fails.";
        if !ok {
            self.denied.store(true, Ordering::Relaxed);
            bail!(WrongPassword);
        }
        Ok(())
    }

    /// Выполняет запрос; если сессии нет или она истекла, входит и повторяет один раз.
    async fn call(
        &self,
        path: &str,
        query: &[(&str, &str)],
        form: Option<&[(&str, &str)]>,
    ) -> Result<reqwest::Response> {
        let mut url = self.base.join(path)?;
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        for attempt in 0..2 {
            let req = match form {
                Some(f) => self.http.post(url.clone()).form(f),
                None => self.http.get(url.clone()),
            };
            let r = match req.send().await {
                Ok(r) => r,
                Err(e) if e.is_connect() => {
                    bail!(NotRunning(t!("qBittorrent не запущен").to_string()))
                }
                Err(e) => return Err(e).context(t!("qBittorrent не отвечает")),
            };
            if r.status() == StatusCode::FORBIDDEN && attempt == 0 {
                self.login().await?;
                continue;
            }
            return r
                .error_for_status()
                .context(t!("qBittorrent вернул ошибку"));
        }
        unreachable!("вторая попытка всегда возвращает результат")
    }

    async fn check_version(&self) -> Result<()> {
        if !self.version_ok.load(Ordering::Relaxed) {
            let r = self.call("api/v2/app/version", &[], None).await?;
            let version = r.text().await?;
            let major = version.trim_start_matches('v').split('.').next();
            ensure!(
                major.and_then(|m| m.parse().ok()).unwrap_or(0) >= 5,
                t!(
                    "нужен qBittorrent 5.0 или новее, сейчас {version}",
                    version = version.trim()
                )
            );
            self.version_ok.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    pub async fn snapshot(&self) -> Result<Snapshot> {
        self.check_version().await?;
        let prefs: Preferences = self
            .call("api/v2/app/preferences", &[], None)
            .await?
            .json()
            .await?;
        let torrents = self.info().await?;
        ensure!(
            !prefs.random_port && prefs.listen_port != 0,
            t!("в qBittorrent включён случайный порт, задайте постоянный")
        );
        ensure!(
            Some(prefs.listen_port) != self.base.port_or_known_default(),
            t!("порт раздачи совпадает с портом Web API")
        );
        Ok(Snapshot {
            listen: Some(SocketAddrV4::new(
                self.listen_ip(&prefs).await?,
                prefs.listen_port,
            )),
            down: Some(torrents.iter().map(|t| t.dlspeed.max(0) as u64).sum()),
            hashes: torrents
                .into_iter()
                // Если признак приватности неизвестен, считаем раздачу приватной.
                .filter(|t| t.private == Some(false) && is_active(&t.state))
                .filter_map(|t| parse_hash(&t.hash).ok())
                .collect(),
        })
    }

    async fn info(&self) -> Result<Vec<Torrent>> {
        let r = self.call("api/v2/torrents/info", &[], None).await?;
        Ok(r.json().await?)
    }

    async fn torrents(&self) -> Result<Vec<LocalTorrent>> {
        let all = self.info().await?.into_iter();
        Ok(all
            .map(|t| LocalTorrent {
                hash: t.hash.to_ascii_lowercase(),
                name: t.name,
                progress: Some(t.progress),
                size: Some(t.size.max(0) as u64),
                down: Some(t.downloaded.max(0) as u64),
                up: Some(t.uploaded.max(0) as u64),
                speed: Some(t.dlspeed.max(0) as u64),
                eta: (1..NEVER).contains(&t.eta).then_some(t.eta as u64),
            })
            .collect())
    }

    /// Torrent-файла ещё нет, пока qBittorrent сам не получил описание раздачи.
    async fn export(&self, hash: &str) -> Option<Vec<u8>> {
        let query = [("hash", hash)];
        let r = self.call("api/v2/torrents/export", &query, None).await;
        Some(r.ok()?.bytes().await.ok()?.to_vec())
    }

    /// Клиент, привязанный к интерфейсу (обычно VPN), доступен только по его адресу.
    async fn listen_ip(&self, prefs: &Preferences) -> Result<Ipv4Addr> {
        if let Ok(ip) = prefs.current_interface_address.parse::<Ipv4Addr>()
            && !ip.is_unspecified()
        {
            return Ok(ip);
        }
        if prefs.current_network_interface.is_empty() {
            return Ok(Ipv4Addr::LOCALHOST);
        }
        let query = [("iface", prefs.current_network_interface.as_str())];
        let addrs: Vec<String> = self
            .call("api/v2/app/networkInterfaceAddressList", &query, None)
            .await?
            .json()
            .await?;
        addrs.iter().find_map(|a| a.parse().ok()).with_context(|| {
            let name = &prefs.current_interface_name;
            t!(
                "в qBittorrent выбран интерфейс {name}, но он выключен (VPN не подключён?)",
                name
            )
        })
    }

    async fn ensure_peer(&self, hash: &str, peer: SocketAddr) -> Result<()> {
        let query = [("hash", hash), ("rid", "0")];
        let peers = self.call("api/v2/sync/torrentPeers", &query, None).await?;
        let peers: Peers = peers.json().await?;
        let peer = peer.to_string();
        if !peers.peers.contains_key(&peer) {
            let form = [("hashes", hash), ("peers", &peer)];
            self.call("api/v2/torrents/addPeers", &[], Some(&form))
                .await?;
        }
        Ok(())
    }
}

fn is_active(state: &str) -> bool {
    !(state.starts_with("paused")
        || state.starts_with("stopped")
        || matches!(state, "error" | "missingFiles" | "unknown"))
}

/// Web API разрешён только на этом компьютере.
pub fn local_url(url: &str) -> Result<Url> {
    let mut url = Url::parse(url).context(t!("неверный адрес Web API"))?;
    ensure!(
        url.scheme() == "http"
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")),
        t!("Web API должен быть на этом компьютере, например http://127.0.0.1:8080")
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        t!("не указывайте пароль в адресе")
    );
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok(url)
}

/// Принимает info_hash (40 шестнадцатеричных символов) или magnet-ссылку с ним.
pub fn parse_hash(s: &str) -> Result<String> {
    let s = s.trim().to_ascii_lowercase();
    let h = match s.split_once("btih:") {
        Some((_, rest)) => rest.split('&').next().unwrap_or_default(),
        None => &s,
    };
    ensure!(
        h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit()),
        t!("нужен info_hash из 40 символов 0-9 a-f или magnet-ссылка с ним")
    );
    Ok(h.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_api_must_be_local() {
        assert!(local_url("http://127.0.0.1:8080").is_ok());
        assert!(local_url("http://localhost:8080/qb").is_ok());
        for bad in [
            "http://192.168.1.5:8080",
            "http://127.0.0.1.evil.com",
            "http://a:b@127.0.0.1",
            "x",
        ] {
            assert!(local_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn http_client_can_be_built() {
        assert!(Qbittorrent::new("http://127.0.0.1:8080", "admin", None).is_ok());
    }

    #[test]
    fn hashes() {
        let h = "ABCDEF0123456789abcdef0123456789abcdef01";
        assert_eq!(parse_hash(h).unwrap(), h.to_lowercase());
        assert_eq!(
            parse_hash(&format!("magnet:?xt=urn:btih:{h}&dn=x")).unwrap(),
            h.to_lowercase()
        );
        assert!(parse_hash("abc").is_err());
    }

    #[test]
    fn stopped_torrents_are_inactive() {
        for s in ["pausedDL", "stoppedUP", "error", "missingFiles"] {
            assert!(!is_active(s));
        }
        for s in ["downloading", "stalledUP", "uploading", "forcedDL"] {
            assert!(is_active(s));
        }
    }
}
