//! Свой relay: код для друзей, установка на сервер и запасной переход на публичные серверы.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use data_encoding::BASE32_NOPAD;
use iroh::{
    Endpoint, RelayConfig, RelayMap, RelayMode, RelayUrl, SecretKey, Watcher, endpoint::presets,
};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use tokio::time::{Instant, sleep};

use crate::{
    net::{INVITE_ALPN, Node, PEER_ALPN, RelayState},
    say,
    state::{seal, unseal},
    t,
};

const CODE_PREFIX: &str = "TSR1-";
const IMAGE: &str = "n0computer/iroh-relay:v1.7.0";
/// Сколько ждать свой relay, прежде чем включить публичные.
const PATIENCE: Duration = Duration::from_secs(15);
const RETRY_OWN: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Relay {
    pub url: RelayUrl,
    /// Токен хранится отдельно от адреса: адрес relay публикуется в открытом DNS.
    pub token: String,
}

pub fn is_code(text: &str) -> bool {
    text.to_ascii_uppercase().contains(CODE_PREFIX)
}

impl Relay {
    /// Новый сервер со случайным токеном.
    pub fn create(host: &str) -> Result<Self> {
        let host = host.trim();
        let mut token = [0u8; 20];
        getrandom::fill(&mut token)
            .map_err(|e| anyhow::anyhow!(t!("нет случайных чисел: {e}", e)))?;
        let url = relay_url(&format!("https://{host}/"))?;
        ensure!(
            url.port().is_none()
                && url.domain().is_some_and(|d| d.contains('.'))
                // Имя попадает в скрипт для сервера, поэтому лишние символы недопустимы.
                && host.bytes().all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c)),
            t!("нужно имя вида myrelay.duckdns.org, без порта: сертификат выдаётся через порт 443")
        );
        Ok(Self {
            url,
            token: BASE32_NOPAD.encode(&token).to_ascii_lowercase(),
        })
    }

    pub fn encode(&self) -> String {
        seal(CODE_PREFIX, &self.to_bytes())
    }

    pub fn decode(code: &str) -> Result<Self> {
        Self::from_bytes(&unseal(CODE_PREFIX, code)?)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut b = vec![self.token.len() as u8];
        b.extend_from_slice(self.token.as_bytes());
        b.extend_from_slice(self.url.as_str().as_bytes());
        b
    }

    pub fn from_bytes(b: &[u8]) -> Result<Self> {
        let (len, rest) = b.split_first().context(t!("код пустой"))?;
        let (token, url) = rest
            .split_at_checked(*len as usize)
            .context(t!("код повреждён"))?;
        let token = String::from_utf8(token.to_vec())?;
        ensure!(
            !token.is_empty() && token.bytes().all(|c| c.is_ascii_graphic()),
            t!("в коде неверный токен")
        );
        Ok(Self {
            url: relay_url(std::str::from_utf8(url)?)?,
            token,
        })
    }

    pub fn host(&self) -> String {
        self.url.host_str().unwrap_or_default().into()
    }

    fn config(&self) -> RelayConfig {
        RelayConfig::new(self.url.clone(), Some(Default::default())).with_auth_token(&self.token)
    }

    /// Скрипт для сервера. Секрет лежит в файле, а не в командной строке.
    /// `again`: пересоздать контейнер, даже если на сервере всё уже так и настроено.
    pub fn setup_script(&self, email: &str, again: bool) -> Result<String> {
        ensure!(
            email
                .split_once('@')
                .is_some_and(|(a, d)| !a.is_empty() && d.contains('.'))
                && email
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"@.+-_".contains(&c)),
            t!("неверный адрес почты")
        );
        let host = self.url.domain().context(t!("нужно имя домена"))?;
        Ok(include_str!("relay-setup.sh")
            .replace('\r', "")
            .replace("{{HOST}}", host)
            .replace("{{EMAIL}}", email)
            .replace("{{TOKEN}}", &self.token)
            .replace("{{AGAIN}}", if again { "yes" } else { "no" })
            .replace("{{IMAGE}}", IMAGE))
    }
}

/// Только https. Исключение для http есть на этом компьютере, чтобы проверять без сертификата.
fn relay_url(s: &str) -> Result<RelayUrl> {
    let url = Url::parse(s).ok().context(t!("неверный адрес relay"))?;
    let local = matches!(url.host_str(), Some("127.0.0.1" | "localhost"));
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && local),
        t!("адрес relay должен начинаться с https://")
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/",
        t!("в адресе relay должно быть только имя сервера")
    );
    Ok(url.into())
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NetOptions {
    /// Сетевой адрес этого компьютера, через который работать.
    pub bind: Option<IpAddr>,
    pub relay_only: bool,
}

/// `spare`: убранные серверы. Домашними они не нужны, но без их токена не дозвониться до друга,
/// который ещё не узнал о замене.
pub async fn bind_endpoint(
    key: SecretKey,
    relays: &[Relay],
    spare: &[Relay],
    opts: NetOptions,
) -> Result<Endpoint> {
    let mut b = Endpoint::builder(presets::N0)
        .secret_key(key)
        .alpns(vec![PEER_ALPN.to_vec(), INVITE_ALPN.to_vec()]);
    if !relays.is_empty() || !spare.is_empty() {
        let map = if relays.is_empty() {
            RelayMode::Default.relay_map()
        } else {
            RelayMap::empty()
        };
        for r in relays.iter().chain(spare) {
            map.insert(r.url.clone(), r.config().into());
        }
        b = b.relay_mode(RelayMode::Custom(map));
    }
    // На стенде так связь с relay идёт мимо VPN или обрывается, как у некоторых провайдеров.
    if cfg!(debug_assertions) {
        b = b.proxy_from_env();
    }
    if opts.relay_only {
        b = b.clear_ip_transports();
    } else if let Some(ip) = opts.bind {
        b = b.clear_ip_transports().bind_addr(SocketAddr::new(ip, 0))?;
    }
    b.bind().await.context(t!("не открыть сетевой порт"))
}

/// Столько обрывов подряд уже не случайность.
const DROPS: usize = 2;
const DROPS_WITHIN: Duration = Duration::from_secs(180);

/// Замечает, что связь с общими серверами постоянно рвётся, и пишет об обрывах в отчёт.
/// Некоторые провайдеры замораживают соединение с ними после первых килобайт.
async fn watch_public(node: &Node) {
    let mut drops: Vec<Instant> = vec![];
    let mut was: Option<RelayUrl> = None;
    let mut since = Instant::now();
    loop {
        sleep(Duration::from_secs(1)).await;
        let status = node.endpoint.home_relay_status().get();
        let on = status.iter().find(|s| s.is_connected());
        match (&was, on) {
            (None, Some(s)) => {
                since = Instant::now();
                if drops.is_empty() {
                    say!(t!("Сервер {host}: на связи", host = name(s.url())));
                }
                was = Some(s.url().clone());
            }
            (Some(url), None) => {
                if drops.len() < DROPS {
                    say!(t!("Сервер {host}: связь оборвалась", host = name(url)));
                }
                drops.push(Instant::now());
                (was, since) = (None, Instant::now());
            }
            _ => {}
        }
        drops.retain(|t| t.elapsed() < DROPS_WITHIN);
        let lost = was.is_none() && since.elapsed() > PATIENCE * 2;
        let state = if lost || drops.len() >= DROPS {
            RelayState::Unstable
        } else {
            RelayState::Connecting
        };
        if node.relay_state() != state {
            node.set_relay_state(state);
            if state == RelayState::Unstable {
                say!(t!(
                    "Общие серверы здесь не работают, нужен VPN или свой сервер."
                ));
            }
        }
    }
}

fn name(url: &RelayUrl) -> &str {
    url.host_str().unwrap_or_default().trim_end_matches('.')
}

/// Следит за своими relay. Пока они недоступны, работают публичные.
pub async fn guard(node: &Node, relays: &[Relay]) {
    let endpoint = &node.endpoint;
    if relays.is_empty() {
        return watch_public(node).await;
    }
    let public = RelayMode::Default.relay_map();
    let mut on_public = false;
    let mut denied = false;
    let mut returning = false;
    let mut since = Instant::now();
    loop {
        sleep(Duration::from_secs(1)).await;
        let mut connected = false;
        for s in endpoint.home_relay_status().get() {
            if !relays.iter().any(|r| r.url == *s.url()) {
                continue;
            }
            connected |= s.is_connected();
            if s.auth_denied_reason().is_some() && !denied {
                denied = true;
                node.set_relay_state(RelayState::Denied);
                say!(t!(
                    "{url}: токен не подходит, попросите новый код",
                    url = s.url()
                ));
            }
        }
        if !on_public {
            if connected {
                node.set_relay_state(RelayState::Own);
                since = Instant::now();
                if std::mem::take(&mut returning) {
                    node.leave_other_relays(relays);
                }
            } else if since.elapsed() > PATIENCE {
                say!(t!("Свой relay не отвечает, временно работают публичные."));
                if !denied {
                    node.set_relay_state(RelayState::Fallback);
                }
                for r in public.relays::<Vec<_>>() {
                    endpoint.insert_relay(r.url.clone(), r).await;
                }
                (on_public, since) = (true, Instant::now());
            }
        } else if !denied && since.elapsed() > RETRY_OWN {
            since = Instant::now();
            if any_alive(endpoint, relays).await {
                say!(t!("Свой relay снова отвечает, возвращаюсь на него."));
                for url in public.urls::<Vec<_>>() {
                    endpoint.remove_relay(&url).await;
                }
                (on_public, returning, since) = (false, true, Instant::now());
            }
        }
    }
}

/// Одного TCP-соединения мало: некоторые VPN «открывают» его к любому адресу.
async fn any_alive(endpoint: &Endpoint, relays: &[Relay]) -> bool {
    let http = reqwest::Client::builder()
        .tls_backend_preconfigured(endpoint.tls_config().clone())
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build();
    let Ok(http) = http else { return false };
    for r in relays {
        let Ok(url) = r.url.join("ping") else {
            continue;
        };
        if http
            .get(url)
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            return true;
        }
    }
    false
}

/// Подключается только к этому relay случайным ключом, чтобы не мешать работающей программе.
pub async fn check(relay: &Relay) -> Result<()> {
    let opts = NetOptions {
        bind: Some(Ipv4Addr::UNSPECIFIED.into()),
        relay_only: false,
    };
    let ep = bind_endpoint(
        SecretKey::generate(),
        std::slice::from_ref(relay),
        &[],
        opts,
    )
    .await?;
    let start = Instant::now();
    let result = loop {
        let status = ep.home_relay_status().get();
        if status.iter().any(|s| s.is_connected()) {
            break Ok(());
        }
        if status.iter().any(|s| s.auth_denied_reason().is_some()) {
            break Err(anyhow::anyhow!(t!("сервер отвечает, но токен не подходит")));
        }
        if start.elapsed() > PATIENCE {
            let why = status
                .iter()
                .find_map(|s| s.last_error().map(|e| format!("{e:#}")));
            break Err(anyhow::anyhow!(t!(
                "нет связи: {why}",
                why = why.unwrap_or(t!("сервер не отвечает").to_string())
            )));
        }
        sleep(Duration::from_millis(100)).await;
    };
    ep.close().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_round_trip() {
        let r = Relay::create("myrelay.duckdns.org").unwrap();
        assert_eq!(Relay::decode(&r.encode()).unwrap(), r);
        assert_eq!(Relay::decode(&r.encode().to_lowercase()).unwrap(), r);
        assert!(Relay::decode(&r.encode()[..40]).is_err());
        assert!(Relay::decode("TSR1-").is_err());
        assert!(!r.url.as_str().contains(&r.token));
    }

    #[test]
    fn only_plain_https_hosts() {
        assert!(relay_url("http://127.0.0.1:3340").is_ok());
        for bad in [
            "http://a.org",
            "https://u:p@a.org",
            "https://a.org/?token=x",
            "https://a.org/x",
        ] {
            assert!(relay_url(bad).is_err(), "{bad}");
        }
        for bad in [
            "203.0.113.5",
            "localhost",
            "a.org:8443",
            "a.org/x",
            "a b.org",
            "$(id).org",
        ] {
            assert!(Relay::create(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn script_is_filled_in() {
        let r = Relay::create("myrelay.duckdns.org").unwrap();
        let s = r.setup_script("me@example.org", false).unwrap();
        assert!(!s.contains('\r') && s.contains(&r.token));
        for key in ["{{HOST", "{{EMAIL", "{{TOKEN", "{{IMAGE", "{{AGAIN"] {
            assert!(!s.contains(key), "{key}");
        }
        for bad in [
            "me",
            "me@x",
            "a\"b@example.org",
            "$(id)@example.org",
            "a@b.c\nx",
        ] {
            assert!(r.setup_script(bad, false).is_err(), "{bad}");
        }
    }
}
