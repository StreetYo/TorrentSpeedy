//! Поиск торрент-клиента и настройка qBittorrent без участия пользователя.

use std::{
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use data_encoding::{BASE32_NOPAD, BASE64};
use ring::pbkdf2;

use crate::{
    state::ClientConfig,
    t,
    utorrent::{is_utorrent, running_dir},
};

/// С этой версии формата (qBittorrent 5.3) настройки Web API лежат в своём разделе,
/// а ключи на старом месте молча не действуют.
const OWN_SECTION_SINCE: u32 = 11;
const FIRST_WEB_PORT: u16 = 18085;

/// Папка настроек qBittorrent.
pub struct QbHome {
    config: PathBuf,
    /// Отдельный профиль, нужен для проверок: программа не трогает основной qBittorrent.
    profile: Option<PathBuf>,
}

#[derive(Debug, PartialEq)]
pub struct WebUi {
    pub enabled: bool,
    pub https: bool,
    pub port: u16,
    pub user: String,
}

impl QbHome {
    pub fn find() -> Option<Self> {
        let profile = std::env::var_os("TORRENTSPEEDY_QB_PROFILE").map(PathBuf::from);
        let config = match &profile {
            Some(p) => p.join("qBittorrent/config"),
            None => PathBuf::from(std::env::var_os("APPDATA")?).join("qBittorrent"),
        };
        let home = Self { config, profile };
        home.ini().exists().then_some(home)
    }

    fn ini(&self) -> PathBuf {
        self.config.join("qBittorrent.ini")
    }

    /// Пока qBittorrent работает, он держит этот файл открытым.
    pub fn running(&self) -> bool {
        let mut open = fs::OpenOptions::new();
        open.write(true);
        #[cfg(windows)]
        std::os::windows::fs::OpenOptionsExt::share_mode(&mut open, 0);
        match open.open(self.config.join("lockfile")) {
            Ok(_) => false,
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        }
    }

    pub fn web_ui(&self) -> Result<WebUi> {
        Ok(read_web_ui(&fs::read_to_string(self.ini())?))
    }

    /// Включает Web API только для этого компьютера, с новым случайным паролем.
    /// qBittorrent должен быть закрыт: при выходе он перезаписывает файл настроек.
    pub fn enable_web_ui(&self) -> Result<(ClientConfig, String)> {
        ensure!(!self.running(), t!("сначала закройте qBittorrent"));
        let ini = self.ini();
        let old = fs::read_to_string(&ini).context(t!("не прочитать настройки qBittorrent"))?;
        let mut secret = [0u8; 36];
        getrandom::fill(&mut secret)
            .map_err(|e| anyhow::anyhow!(t!("нет случайных чисел: {e}", e)))?;
        let (salt, password) = secret.split_at(16);
        let password = BASE32_NOPAD.encode(password);
        let port = (FIRST_WEB_PORT..FIRST_WEB_PORT + 100)
            .find(|p| std::net::TcpListener::bind(("127.0.0.1", *p)).is_ok())
            .context(t!("нет свободного порта для Web API"))?;
        let user = "torrentspeedy";
        let new = set_web_ui(
            &old,
            &[
                ("Enabled", "true"),
                ("Address", "127.0.0.1"),
                ("Port", &port.to_string()),
                ("Username", user),
                ("Password_PBKDF2", &password_hash(&password, salt)),
                ("LocalHostAuth", "true"),
                (r"HTTPS\Enabled", "false"),
                ("UseUPnP", "false"),
            ],
        );
        let backup = self.config.join("qBittorrent.ini.before-torrentspeedy");
        if !backup.exists() {
            fs::write(&backup, &old)?;
        }
        let tmp = self.config.join("qBittorrent.ini.torrentspeedy-tmp");
        fs::write(&tmp, new)?;
        fs::rename(&tmp, &ini).context(t!("не записать настройки qBittorrent"))?;
        let config = ClientConfig::Qbittorrent {
            url: format!("http://127.0.0.1:{port}/"),
            user: user.into(),
        };
        Ok((config, password))
    }

    pub fn launch(&self) -> Result<()> {
        let mut cmd =
            std::process::Command::new(qb_exe().context(t!("не найден qbittorrent.exe"))?);
        if let Some(p) = &self.profile {
            cmd.arg(format!("--profile={}", p.display()));
        }
        cmd.spawn().context(t!("не запустить qBittorrent"))?;
        Ok(())
    }
}

#[cfg(windows)]
fn qb_exe() -> Option<PathBuf> {
    [
        "SOFTWARE\\qBittorrent",
        "SOFTWARE\\WOW6432Node\\qBittorrent",
    ]
    .iter()
    .filter_map(|k| {
        let key = windows_registry::LOCAL_MACHINE.open(k).ok()?;
        Some(PathBuf::from(key.get_string("InstallLocation").ok()?))
    })
    .chain([PathBuf::from(r"C:\Program Files\qBittorrent")])
    .map(|d| d.join("qbittorrent.exe"))
    .find(|p| p.exists())
}

#[cfg(not(windows))]
fn qb_exe() -> Option<PathBuf> {
    Some("qbittorrent".into())
}

/// Папка µTorrent или BitTorrent: формат файлов у них общий.
pub fn utorrent_dir() -> Option<PathBuf> {
    if let Some(dir) = running_dir() {
        return Some(dir);
    }
    let base = PathBuf::from(std::env::var_os("APPDATA")?);
    ["uTorrent", "BitTorrent"]
        .map(|d| base.join(d))
        .into_iter()
        .find(|d: &PathBuf| is_utorrent(d))
}

/// Программа обычно лежит рядом со своими настройками.
pub fn utorrent_exe(dir: &Path) -> Option<PathBuf> {
    ["uTorrent.exe", "BitTorrent.exe"]
        .map(|f| dir.join(f))
        .into_iter()
        .find(|p| p.is_file())
}

fn password_hash(password: &str, salt: &[u8]) -> String {
    let mut key = [0u8; 64];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA512,
        NonZeroU32::new(100_000).expect("не ноль"),
        salt,
        password.as_bytes(),
        &mut key,
    );
    format!(
        "\"@ByteArray({}:{})\"",
        BASE64.encode(salt),
        BASE64.encode(&key)
    )
}

fn get(ini: &str, section: &str, key: &str) -> Option<String> {
    let mut inside = false;
    ini.lines().find_map(|l| {
        if l.starts_with('[') {
            inside = l.trim() == format!("[{section}]");
        }
        let (k, v) = l.split_once('=')?;
        (inside && k == key).then(|| v.trim().to_string())
    })
}

/// Раздел с настройками Web API и приставка к именам ключей в нём.
fn web_ui_place(ini: &str) -> (&'static str, &'static str) {
    let version = get(ini, "Meta", "MigrationVersion").and_then(|v| v.parse::<u32>().ok());
    if version.unwrap_or(0) >= OWN_SECTION_SINCE {
        ("WebUI", "")
    } else {
        ("Preferences", r"WebUI\")
    }
}

fn read_web_ui(ini: &str) -> WebUi {
    let (section, prefix) = web_ui_place(ini);
    let get = |key: &str| get(ini, section, &format!("{prefix}{key}"));
    WebUi {
        enabled: get("Enabled").as_deref() == Some("true"),
        https: get(r"HTTPS\Enabled").as_deref() == Some("true"),
        port: get("Port").and_then(|p| p.parse().ok()).unwrap_or(8080),
        user: get("Username").unwrap_or_else(|| "admin".into()),
    }
}

fn set_web_ui(ini: &str, pairs: &[(&str, &str)]) -> String {
    let (section, prefix) = web_ui_place(ini);
    let pairs: Vec<_> = pairs
        .iter()
        .map(|(k, v)| (format!("{prefix}{k}"), *v))
        .collect();
    set_keys(ini, section, &pairs)
}

/// Меняет ключи в одном разделе ini, остальное оставляет как было.
fn set_keys(ini: &str, section: &str, pairs: &[(String, &str)]) -> String {
    let eol = if ini.contains("\r\n") { "\r\n" } else { "\n" };
    let header = format!("[{section}]");
    let new = pairs.iter().map(|(k, v)| format!("{k}={v}"));
    let mut out: Vec<String> = vec![];
    let mut inside = false;
    let mut found = false;
    for line in ini.lines() {
        if line.starts_with('[') {
            inside = line.trim() == header;
        }
        let ours = line
            .split_once('=')
            .is_some_and(|(k, _)| pairs.iter().any(|(p, _)| *p == k));
        if inside && ours {
            continue;
        }
        out.push(line.into());
        if inside && !found && line.starts_with('[') {
            found = true;
            out.extend(new.clone());
        }
    }
    if !found {
        out.push(header);
        out.extend(new);
    }
    out.join(eol) + eol
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ini_edit_keeps_everything_else() {
        let old = "[A]\r\nWebUI\\Port=1\r\n\r\n[Preferences]\r\nX=1\r\nWebUI\\Port=2\r\n\r\n[B]\r\nY=\r\n";
        assert_eq!(read_web_ui(old).port, 2);
        assert!(!read_web_ui(old).enabled);
        let new = set_web_ui(old, &[("Port", "3"), ("Enabled", "true")]);
        assert_eq!(
            new,
            "[A]\r\nWebUI\\Port=1\r\n\r\n[Preferences]\r\nWebUI\\Port=3\r\nWebUI\\Enabled=true\r\nX=1\r\n\r\n[B]\r\nY=\r\n"
        );
        let ui = read_web_ui(&new);
        assert!(ui.enabled && !ui.https && ui.port == 3 && ui.user == "admin");
    }

    #[test]
    fn new_qbittorrent_has_own_section() {
        let old = "[Meta]\nMigrationVersion=12\n\n[Preferences]\nWebUI\\Enabled=true\n";
        assert!(!read_web_ui(old).enabled, "старое место не действует");
        let new = set_web_ui(old, &[("Enabled", "true"), (r"HTTPS\Enabled", "true")]);
        assert_eq!(
            new,
            format!("{old}[WebUI]\nEnabled=true\nHTTPS\\Enabled=true\n")
        );
        let ui = read_web_ui(&new);
        assert!(ui.enabled && ui.https && ui.port == 8080);
        assert_eq!(
            web_ui_place("[Meta]\nMigrationVersion=8\n").0,
            "Preferences"
        );
    }

    #[test]
    fn password_hash_matches_qbittorrent() {
        // Известный хеш пароля adminadmin, который qBittorrent долго ставил по умолчанию.
        let salt = BASE64.decode(b"ARQ77eY1NUZaQsuDHbIMCA==").unwrap();
        assert_eq!(
            password_hash("adminadmin", &salt),
            "\"@ByteArray(ARQ77eY1NUZaQsuDHbIMCA==:0WMRkYTUWVT9wVvdDtHAjU9b3b7uB8NR1Gur2hmQCvCDpm39Q+PsJRJPaCU51dEiz+dTzh8qbPsL8WkFljQYFQ==)\""
        );
    }
}
