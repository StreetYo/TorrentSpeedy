//! Установка своего relay и загрузчика на сервер по SSH. Пароль и ключ живут в памяти, пока идёт установка.

use std::{
    net::Ipv4Addr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use iroh::EndpointId;
use russh::{
    ChannelMsg, Disconnect,
    client::{self, AuthResult, Handle},
    keys::{
        HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate, check_known_hosts,
        load_secret_key,
    },
};
use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use crate::{engine::LoaderSetup, i18n::foreign, relay::Relay, t};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// На слабом сервере установка Docker занимает несколько минут.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Программа для сервера, сжатая gzip. Пусто в сборке без неё, см. `build.rs`.
const LOADER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/loader.gz"));
const MAX_ERROR_OUTPUT: usize = 16 * 1024;

#[derive(Deserialize)]
pub struct Server {
    pub address: String,
    pub port: u16,
    pub user: String,
    pub auth: Auth,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Auth {
    Password { password: String },
    Key { path: PathBuf, passphrase: String },
}

#[derive(Debug, Serialize)]
pub struct HostKey {
    pub fingerprint: String,
    /// Этот ключ уже записан в `known_hosts`, переспрашивать не нужно.
    pub known: bool,
}

/// Пускает дальше только сервер с ожидаемым ключом.
struct Verify {
    expected: Option<String>,
    seen: Arc<Mutex<Option<PublicKey>>>,
}

impl client::Handler for Verify {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return Ok(false);
        };
        *self.seen.lock().unwrap() = Some(key.clone());
        Ok(self.expected.as_ref() == Some(&fingerprint(key)))
    }
}

fn fingerprint(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

fn clean_address(address: &str) -> Result<String> {
    let a = address.trim();
    ensure!(
        !a.is_empty()
            && a.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".:-".contains(&c)),
        t!("неверный адрес сервера")
    );
    Ok(a.into())
}

async fn connect(address: &str, port: u16, verify: Verify) -> Result<Handle<Verify>> {
    let config = client::Config {
        keepalive_interval: Some(Duration::from_secs(15)),
        nodelay: true,
        ..Default::default()
    };
    let connecting = client::connect(Arc::new(config), (address, port), verify);
    // VPN может «открыть» соединение и к выключенному серверу, поэтому ограничиваем всё вместе.
    let Ok(result) = timeout(CONNECT_TIMEOUT, connecting).await else {
        bail!(t!("сервер не отвечает по SSH, проверьте адрес и порт"));
    };
    match result {
        Err(russh::Error::UnknownKey) => bail!(t!("ключ сервера изменился, вход отменён")),
        result => result.context(t!("не подключиться к серверу по SSH")),
    }
}

/// Узнаёт ключ сервера, ничего ему не сообщая.
pub async fn host_key(address: &str, port: u16) -> Result<HostKey> {
    let address = clean_address(address)?;
    let seen = Arc::new(Mutex::new(None));
    let verify = Verify {
        expected: None,
        seen: seen.clone(),
    };
    let result = connect(&address, port, verify).await;
    let Some(key) = seen.lock().unwrap().take() else {
        return Err(result.err().context(t!("сервер не показал свой ключ"))?);
    };
    let known = match check_known_hosts(&address, port, &key) {
        Ok(known) => known,
        Err(russh::keys::Error::KeyChanged { .. }) => bail!(t!(
            "ключ сервера не такой, как в прошлый раз. Если сервер переустановили, \
             выполните ssh-keygen -R {address}. Если нет, не продолжайте",
            address
        )),
        // Файла known_hosts может не быть.
        Err(_) => false,
    };
    Ok(HostKey {
        fingerprint: fingerprint(&key),
        known,
    })
}

/// Ключи пользователя из папки `.ssh`.
pub fn find_keys() -> Vec<PathBuf> {
    let Some(dir) = std::env::home_dir().map(|h| h.join(".ssh")) else {
        return vec![];
    };
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .map(|n| dir.join(n))
        .into_iter()
        .filter(|p| p.is_file())
        .collect()
}

/// Что поставить на сервер.
pub struct Install<'a> {
    pub host: &'a str,
    pub email: &'a str,
    /// Этот же relay из настроек, чтобы у друзей не перестали работать старые коды.
    pub known: Option<Relay>,
    /// Кто управляет загрузчиком. `None`: загрузчик не нужен.
    pub owner: Option<EndpointId>,
    /// Пересоздать контейнер relay, даже если он уже работает с такими же настройками.
    pub again: bool,
}

/// Relay, который уже стоит на сервере.
#[derive(Debug, PartialEq)]
pub struct Installed {
    pub relay: Relay,
    pub email: String,
    pub running: bool,
    pub loader: Option<InstalledLoader>,
}

#[derive(Debug, PartialEq)]
pub struct InstalledLoader {
    /// Пусто, если загрузчик установлен, но не работает.
    pub id: Option<EndpointId>,
    pub owner: Option<EndpointId>,
}

/// Смотрит, что уже стоит на сервере. Ничего на нём не меняет.
pub async fn look(server: &Server, host_fingerprint: &str) -> Result<Option<Installed>> {
    let session = login(server, host_fingerprint).await?;
    let root = Root::new(&session, server).await?;
    let facts = root.run(&inspect_script(""), |_| {}).await?;
    let _ = session.disconnect(Disconnect::ByApplication, "", "").await;
    Ok(Facts::parse(&facts).installed())
}

/// Передаёт работающий загрузчик программе `setup.owner`, у прежней доступ пропадает.
pub async fn adopt_loader(
    server: &Server,
    host_fingerprint: &str,
    setup: &LoaderSetup,
) -> Result<()> {
    let session = login(server, host_fingerprint).await?;
    let root = Root::new(&session, server).await?;
    let script = include_str!("loader-adopt.sh")
        .replace('\r', "")
        .replace("{{SETUP}}", &serde_json::to_string(setup)?);
    root.run(&script, |_| {}).await?;
    let _ = session.disconnect(Disconnect::ByApplication, "", "").await;
    Ok(())
}

/// Ставит relay и, если просили, загрузчик. Возвращает адрес relay с токеном и ключ загрузчика.
/// Без загрузчика relay тоже полезен, поэтому неудача с ним не отменяет остального.
pub async fn install(
    server: &Server,
    host_fingerprint: &str,
    job: Install<'_>,
    progress: impl Fn(String),
) -> Result<(Relay, Result<Option<EndpointId>>)> {
    let Install { host, email, .. } = job;
    let mut relay = Relay::create(host)?;
    // Проверяем почту до входа на сервер.
    relay.setup_script(email, job.again)?;
    ensure!(
        job.owner.is_none() || !LOADER.is_empty(),
        t!("в этой сборке программы нет загрузчика для сервера, установите выпущенную версию")
    );
    let host = relay.host();

    progress(t!("Подключаюсь к серверу...").to_string());
    let session = login(server, host_fingerprint).await?;
    let root = Root::new(&session, server).await?;

    progress(t!("Проверяю домен...").to_string());
    let facts = root.run(&inspect_script(&host), |_| {}).await?;
    let facts = Facts::parse(&facts);
    facts.check_domain(&host, server.address.trim())?;
    if let Some(old) = facts.token(&host) {
        relay.token = old;
    } else if let Some(known) = job.known {
        relay = known;
    }

    let script = relay.setup_script(email, job.again)?;
    let installing = root.run(&script, |line| progress(foreign(line)));
    timeout(INSTALL_TIMEOUT, installing)
        .await
        .context(t!("установка идёт слишком долго"))??;

    let loader = match job.owner {
        Some(owner) => {
            let setup = LoaderSetup {
                owner,
                relay: relay.clone(),
            };
            install_loader(&root, &setup, &progress).await.map(Some)
        }
        None => Ok(None),
    };
    let _ = session.disconnect(Disconnect::ByApplication, "", "").await;
    Ok((relay, loader))
}

async fn install_loader(
    root: &Root<'_>,
    setup: &LoaderSetup,
    progress: impl Fn(String),
) -> Result<EndpointId> {
    progress(t!("Передаю загрузчик на сервер...").to_string());
    let program = root.upload(LOADER).await?;
    let script = loader_script(&program, setup)?;
    let installing = root.run(&script, |line| {
        if !line.starts_with(LOADER_ID) {
            progress(foreign(line));
        }
    });
    let output = timeout(INSTALL_TIMEOUT, installing)
        .await
        .context(t!("установка идёт слишком долго"))??;
    let id = output.lines().find_map(|l| l.strip_prefix(LOADER_ID));
    let id = id.and_then(|id| id.trim().parse().ok());
    id.context(t!("сервер не сообщил ключ загрузчика"))
}

const LOADER_ID: &str = "loader=";

fn loader_script(program: &str, setup: &LoaderSetup) -> Result<String> {
    Ok(include_str!("loader-setup.sh")
        .replace('\r', "")
        .replace("{{PROGRAM}}", program)
        .replace("{{SETUP}}", &serde_json::to_string(setup)?))
}

async fn login(server: &Server, host_fingerprint: &str) -> Result<Handle<Verify>> {
    let verify = Verify {
        expected: Some(host_fingerprint.into()),
        seen: Arc::default(),
    };
    let address = clean_address(&server.address)?;
    let mut session = connect(&address, server.port, verify).await?;
    let user = server.user.trim();
    let (result, hint) = match &server.auth {
        Auth::Password { password } => (
            session.authenticate_password(user, password).await?,
            t!(
                "сервер не принял пароль. Возможно, вход по паролю на нём запрещён, тогда нужен ключ"
            ),
        ),
        Auth::Key { path, passphrase } => {
            let passphrase = Some(passphrase.as_str()).filter(|p| !p.is_empty());
            let key = match load_secret_key(path, passphrase) {
                Err(russh::keys::Error::KeyIsEncrypted) => {
                    bail!(t!("ключ защищён паролем, введите его"))
                }
                Err(russh::keys::Error::SshKey(_)) if passphrase.is_some() => {
                    bail!(t!("не открыть ключ, проверьте его пароль"))
                }
                key => {
                    key.with_context(|| t!("не прочитать ключ {path}", path = path.display()))?
                }
            };
            let hash = session.best_supported_rsa_hash().await?.flatten();
            let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
            (
                session.authenticate_publickey(user, key).await?,
                t!(
                    "сервер не принял ключ. Проверьте имя пользователя и то, что ключ добавлен на сервер"
                ),
            )
        }
    };
    ensure!(matches!(result, AuthResult::Success), "{hint}");
    Ok(session)
}

/// Запускает скрипты от root: сразу или через sudo.
struct Root<'a> {
    session: &'a Handle<Verify>,
    command: &'static str,
    /// Строка для sudo. В аргументы команды пароль не попадает.
    stdin: String,
}

impl<'a> Root<'a> {
    async fn new(session: &'a Handle<Verify>, server: &Server) -> Result<Self> {
        let id = exec(session, "id -u", b"", |_| {}).await?.success()?;
        let (command, stdin) = match &server.auth {
            _ if id.trim() == "0" => ("bash", String::new()),
            Auth::Password { password } => ("sudo -S -p '' bash", format!("{password}\n")),
            Auth::Key { .. } => ("sudo -n bash", String::new()),
        };
        Ok(Self {
            session,
            command,
            stdin,
        })
    }

    /// Кладёт данные во временный файл, доступный только владельцу, и возвращает его имя.
    async fn upload(&self, data: &[u8]) -> Result<String> {
        let upload = "umask 077; f=$(mktemp) && cat > \"$f\" && echo \"$f\"";
        let file = exec(self.session, upload, data, |_| {}).await?.success()?;
        let file = file.trim();
        ensure!(
            file.starts_with('/')
                && file
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"/._-".contains(&c)),
            t!("сервер вернул неверное имя файла")
        );
        Ok(file.into())
    }

    /// Скрипт содержит токен, поэтому после запуска удаляется.
    async fn run(&self, script: &str, on_line: impl Fn(&str)) -> Result<String> {
        let file = self.upload(script.as_bytes()).await?;
        let command = format!("{} {file}; c=$?; rm -f {file}; exit $c", self.command);
        exec(self.session, &command, self.stdin.as_bytes(), on_line)
            .await?
            .success()
    }
}

struct Output {
    status: Option<u32>,
    stdout: String,
    stderr: String,
}

impl Output {
    fn success(self) -> Result<String> {
        if self.status == Some(0) {
            return Ok(self.stdout);
        }
        // Наш скрипт пишет понятную причину, для остального показываем конец вывода.
        if let Some((_, why)) = self.stderr.rsplit_once("ОШИБКА: ") {
            bail!(foreign(why.trim()));
        }
        if self.stderr.contains("sudo:") {
            bail!(t!(
                "нет прав root: sudo не принял пароль или требует его. Войдите как root"
            ));
        }
        let tail: Vec<_> = self.stderr.trim().lines().rev().take(3).collect();
        let tail: Vec<_> = tail.into_iter().rev().collect();
        match (self.status, tail.is_empty()) {
            (None, _) => bail!(t!("связь с сервером оборвалась, попробуйте ещё раз")),
            (Some(code), true) => bail!(t!("команда на сервере завершилась с кодом {code}", code)),
            (_, false) => bail!(t!("ошибка на сервере: {text}", text = tail.join("; "))),
        }
    }
}

async fn exec(
    session: &Handle<Verify>,
    command: &str,
    stdin: &[u8],
    on_line: impl Fn(&str),
) -> Result<Output> {
    let mut channel = session.channel_open_session().await?;
    channel.exec(true, command).await?;
    if !stdin.is_empty() {
        channel.data(stdin).await?;
    }
    channel.eof().await?;
    let (mut stdout, mut stderr, mut status) = (vec![], vec![], None);
    let mut shown = 0;
    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Data { data } => {
                stdout.extend_from_slice(&data);
                while let Some(n) = stdout[shown..].iter().position(|b| *b == b'\n') {
                    on_line(String::from_utf8_lossy(&stdout[shown..shown + n]).trim());
                    shown += n + 1;
                }
            }
            ChannelMsg::ExtendedData { data, .. } => {
                stderr.extend_from_slice(&data);
                let extra = stderr.len().saturating_sub(MAX_ERROR_OUTPUT);
                stderr.drain(..extra);
            }
            ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
            _ => {}
        }
    }
    Ok(Output {
        status,
        stdout: String::from_utf8_lossy(&stdout).into(),
        stderr: String::from_utf8_lossy(&stderr).into(),
    })
}

/// Только читает: что уже установлено и куда указывает домен. Имя уже проверено в `Relay::create`,
/// пустое имя: домен ещё не известен.
fn inspect_script(host: &str) -> String {
    include_str!("relay-inspect.sh")
        .replace('\r', "")
        .replace("{{HOST}}", host)
}

#[derive(Debug, Default, PartialEq)]
struct Facts {
    installed_host: String,
    installed_token: String,
    installed_email: String,
    running: bool,
    /// Ключ загрузчика, пустой, если тот не работает. `None`: загрузчик не установлен.
    loader: Option<String>,
    loader_owner: Option<EndpointId>,
    domain: Vec<Ipv4Addr>,
    own: Vec<Ipv4Addr>,
}

impl Facts {
    fn parse(text: &str) -> Self {
        let mut f = Self::default();
        for (key, value) in text.lines().filter_map(|l| l.split_once('=')) {
            match key {
                "host" => f.installed_host = value.into(),
                "token" => f.installed_token = value.into(),
                "email" => f.installed_email = value.into(),
                "relay" => f.running = value == "on",
                "loader" => f.loader = Some(value.into()),
                "owner" => f.loader_owner = value.parse().ok(),
                "dns" => f.domain.extend(value.parse::<Ipv4Addr>()),
                "ip" => f.own.extend(value.parse::<Ipv4Addr>()),
                _ => {}
            }
        }
        f
    }

    /// Токен уже работающего relay с этим же именем: с новым старые коды у друзей перестали бы работать.
    fn token(&self, host: &str) -> Option<String> {
        let t = &self.installed_token;
        let ok = !t.is_empty() && t.len() <= 200 && t.bytes().all(|c| c.is_ascii_alphanumeric());
        (ok && self.installed_host == host).then(|| t.clone())
    }

    fn installed(&self) -> Option<Installed> {
        let mut relay = Relay::create(&self.installed_host).ok()?;
        relay.token = self.token(&self.installed_host)?;
        Some(Installed {
            relay,
            email: self.installed_email.clone(),
            running: self.running,
            loader: self.loader.as_ref().map(|id| InstalledLoader {
                id: id.parse().ok(),
                owner: self.loader_owner,
            }),
        })
    }

    fn check_domain(&self, host: &str, address: &str) -> Result<()> {
        // За NAT у облачного сервера свой адрес не виден, тогда верим тому, по которому подключились.
        let outside = address.parse::<Ipv4Addr>().ok();
        let target = outside
            .or(self.own.first().copied())
            .map_or(t!("адрес этого сервера").to_string(), |a| a.to_string());
        ensure!(
            !self.domain.is_empty(),
            t!(
                "домен {host} пока никуда не указывает. Направьте его на {target}",
                host,
                target
            )
        );
        let ours = |a: &Ipv4Addr| a.is_loopback() || outside == Some(*a) || self.own.contains(a);
        if let Some(other) = self.domain.iter().find(|a| !ours(a)) {
            // Подключались по имени: внешнего адреса не знаем, решит проверка сертификата.
            if outside.is_some() {
                bail!(t!(
                    "домен {host} указывает на {other}, а нужно на {target}",
                    host,
                    other,
                    target
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_must_point_to_server() {
        let facts = |dns: &str| Facts::parse(&format!("{dns}\nip=10.0.0.5\nip=172.17.0.1\n"));
        let check = |dns: &str, address: &str| facts(dns).check_domain("a.org", address);
        assert!(
            check("dns=203.0.113.5", "203.0.113.5").is_ok(),
            "сервер за NAT"
        );
        assert!(check("dns=10.0.0.5", "203.0.113.5").is_ok());
        assert!(check("dns=127.0.1.1", "203.0.113.5").is_ok());
        assert!(check("dns=198.51.100.7", "vps.example.org").is_ok());
        let e = check("dns=198.51.100.7", "203.0.113.5")
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("198.51.100.7") && e.contains("203.0.113.5"),
            "{e}"
        );
        assert!(check("", "203.0.113.5").is_err());
    }

    #[test]
    fn token_is_kept_only_for_same_host() {
        let f = Facts::parse("token=abc123\nhost=a.org\n");
        assert_eq!(f.token("a.org").as_deref(), Some("abc123"));
        assert_eq!(f.token("b.org"), None);
        assert_eq!(Facts::parse("token=a\"b\nhost=a.org").token("a.org"), None);
    }

    #[test]
    fn finds_what_is_already_installed() {
        let look = |text: &str| Facts::parse(text).installed();
        assert_eq!(look("ip=10.0.0.5"), None);
        assert_eq!(look("host=a.org\nip=10.0.0.5"), None, "без токена");
        assert_eq!(look("host=a.org'; id\ntoken=abc123"), None);

        let found = look("token=abc123\nhost=a.org\nemail=me@a.org\nrelay=on").unwrap();
        assert_eq!(found.relay.host(), "a.org");
        assert_eq!(found.relay.token, "abc123");
        assert_eq!((&*found.email, found.running), ("me@a.org", true));
        assert_eq!(found.loader, None);

        let [id, owner] = [(); 2].map(|()| iroh::SecretKey::generate().public());
        let base = "token=abc123\nhost=a.org\n";
        let found = look(&format!("{base}loader={id}\nowner={owner}")).unwrap();
        let loader = |id| {
            let owner = Some(owner);
            Some(InstalledLoader { id, owner })
        };
        assert!(!found.running);
        assert_eq!(found.loader, loader(Some(id)));
        let stopped = look(&format!("{base}loader=\nowner={owner}")).unwrap();
        assert_eq!(stopped.loader, loader(None));
    }

    #[test]
    fn server_errors_are_readable() {
        let fail = |status, stderr: &str| {
            let o = Output {
                status,
                stdout: String::new(),
                stderr: stderr.into(),
            };
            o.success().unwrap_err().to_string()
        };
        assert_eq!(fail(Some(1), "шум\nОШИБКА: порт занят\n"), "порт занят");
        assert!(fail(Some(1), "sudo: a password is required").contains("root"));
        assert!(fail(None, "").contains("оборвалась"));
        assert!(fail(Some(2), "a\nb\nc\nd").ends_with("b; c; d"));
    }
}
