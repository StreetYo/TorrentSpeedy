//! µTorrent добавлять пиров снаружи не даёт, но порт и список раздач видны в его файлах.

use std::{
    collections::HashMap,
    fs,
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

use anyhow::{Context, Result, bail, ensure};
use data_encoding::HEXLOWER;
use ring::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};

#[cfg(windows)]
use crate::{client::NotRunning, process};
use crate::{
    client::{LocalTorrent, Snapshot},
    t,
};

pub struct Utorrent {
    dir: PathBuf,
    cache: Mutex<Cache>,
}

#[derive(Default)]
struct Cache {
    /// Папка и время изменения того, из чего получен снимок.
    stamp: Option<Stamp>,
    snapshot: Snapshot,
    /// Приватность раздачи не меняется, torrent-файл читаем один раз.
    public: HashMap<String, bool>,
    /// Раздачи из снимка и их torrent-файлы.
    torrents: Vec<(LocalTorrent, PathBuf)>,
}

/// Папка, её настройки, список раздач и она сама: новый torrent-файл меняет время папки.
type Stamp = (PathBuf, SystemTime, Option<SystemTime>, Option<SystemTime>);

impl Utorrent {
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.into(),
            cache: Mutex::default(),
        }
    }

    /// Порт берём у самой Windows: в файле настроек он бывает устаревшим.
    #[cfg(windows)]
    pub fn snapshot(&self) -> Result<Snapshot> {
        let pids = running();
        if pids.is_empty() {
            bail!(NotRunning(t!("µTorrent не запущен").to_string()));
        }
        // Настройки рядом с программой важнее обычной папки, так решает и сам µTorrent.
        let own = pids.iter().find_map(|p| portable_dir(*p));
        let mut snapshot = self.read_files(own.as_deref().unwrap_or(&self.dir))?;
        let open = process::listening(&pids);
        snapshot.listen = snapshot.listen.and_then(|told| choose(&open, told));
        ensure!(
            snapshot.listen.is_some(),
            t!(
                "µTorrent открыт, но не принимает входящие соединения. Проверьте порт в его настройках"
            )
        );
        Ok(snapshot)
    }

    #[cfg(not(windows))]
    pub fn snapshot(&self) -> Result<Snapshot> {
        self.read_files(&self.dir)
    }

    fn read_files(&self, dir: &Path) -> Result<Snapshot> {
        let (settings, resume) = (dir.join("settings.dat"), dir.join("resume.dat"));
        let modified = |p: &Path| {
            fs::metadata(p)
                .and_then(|m| m.modified())
                .with_context(|| t!("нет файла {path}", path = p.display()))
        };
        let saved = modified(&resume).ok();
        let stamp = (dir.into(), modified(&settings)?, saved, modified(dir).ok());
        let mut cache = self.cache.lock().unwrap();
        if cache.stamp.as_ref() != Some(&stamp) {
            (cache.snapshot, cache.torrents) =
                self.read(&settings, &resume, saved, &mut cache.public)?;
            cache.stamp = Some(stamp);
        }
        Ok(cache.snapshot.clone())
    }

    pub fn torrents(&self) -> Vec<LocalTorrent> {
        let cache = self.cache.lock().unwrap();
        cache.torrents.iter().map(|(t, _)| t.clone()).collect()
    }

    pub fn export(&self, hash: &str) -> Option<Vec<u8>> {
        let cache = self.cache.lock().unwrap();
        let (_, file) = cache.torrents.iter().find(|(t, _)| t.hash == hash)?;
        fs::read(file).ok()
    }

    fn read(
        &self,
        settings: &Path,
        resume: &Path,
        saved: Option<SystemTime>,
        public: &mut HashMap<String, bool>,
    ) -> Result<(Snapshot, Vec<(LocalTorrent, PathBuf)>)> {
        let dir = settings.parent().unwrap_or(&self.dir);
        let data = fs::read(settings)?;
        let settings = parse(&data).context(t!("не прочитать settings.dat"))?;
        let port = settings
            .get("bind_port")
            .and_then(Value::int)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p != 0)
            .context(t!("в µTorrent не найден порт входящих соединений"))?;
        let ip = settings
            .get("net.bind_ip")
            .and_then(Value::text)
            .and_then(|s| s.parse().ok())
            .filter(|ip: &Ipv4Addr| !ip.is_unspecified())
            .unwrap_or(Ipv4Addr::LOCALHOST);

        // У нового µTorrent списка раздач ещё нет.
        let data = match saved {
            Some(_) => fs::read(resume)?,
            None => b"de".to_vec(),
        };
        let resume = parse(&data).context(t!("не прочитать resume.dat"))?;
        let Value::Dict(items) = &resume else {
            bail!(t!("не прочитать resume.dat"));
        };
        let mut snapshot = Snapshot {
            listen: Some(SocketAddrV4::new(ip, port)),
            ..Default::default()
        };
        let mut torrents = vec![];
        for (file, item) in items {
            let Some(Value::Bytes(hash)) = item.get("info") else {
                continue;
            };
            if hash.len() != 20 || item.get("started").and_then(Value::int) == Some(0) {
                continue;
            }
            let hash = HEXLOWER.encode(hash);
            let known = public.get(&hash).copied();
            let path = dir.join(String::from_utf8_lossy(file).as_ref());
            let is_public = known.unwrap_or_else(|| {
                match is_public(&path) {
                    Ok(p) => *public.entry(hash.clone()).or_insert(p),
                    // Признак приватности неизвестен: не показываем и проверим в следующий раз.
                    Err(_) => false,
                }
            });
            if is_public {
                let caption = item.get("caption").and_then(Value::text);
                let finished = item.get("completed_on").and_then(Value::int);
                let bytes = |key| item.get(key).and_then(Value::int).map(|n| n.max(0) as u64);
                let torrent = LocalTorrent {
                    hash: hash.clone(),
                    name: caption.unwrap_or_default().into(),
                    progress: finished.filter(|t| *t > 0).map(|_| 1.0),
                    down: bytes("downloaded"),
                    up: bytes("uploaded"),
                    ..Default::default()
                };
                torrents.push((torrent, path));
                snapshot.hashes.insert(hash);
            }
        }
        for (torrent, path) in unsaved(dir, saved) {
            if snapshot.hashes.insert(torrent.hash.clone()) {
                torrents.push((torrent, path));
            }
        }
        Ok((snapshot, torrents))
    }
}

/// Только что добавленные раздачи. В `resume.dat` µTorrent записывает их через несколько минут,
/// а torrent-файл кладёт в свою папку сразу.
fn unsaved(dir: &Path, saved: Option<SystemTime>) -> Vec<(LocalTorrent, PathBuf)> {
    let files = fs::read_dir(dir).into_iter().flatten().flatten();
    files
        .filter(|f| {
            let created = f.metadata().and_then(|m| m.created()).ok();
            created.is_some() && created > saved
        })
        .map(|f| f.path())
        .filter(|p| p.extension().is_some_and(|e| e == "torrent"))
        .filter_map(|path| Some((read_torrent(&fs::read(&path).ok()?)?, path)))
        .collect()
}

/// Открытая раздача из torrent-файла. Приватную и повреждённую не возвращает.
fn read_torrent(data: &[u8]) -> Option<LocalTorrent> {
    let mut rest = data.strip_prefix(b"d")?;
    while rest.first()? != &b'e' {
        let key = bytes(&mut rest).ok()?;
        let start = rest;
        let info = value(&mut rest, 0).ok()?;
        if key == b"info" {
            // Без `pieces` это раздача только второй версии, у неё другой номер.
            info.get("pieces")?;
            if !allows_sharing(&info) {
                return None;
            }
            let raw = &start[..start.len() - rest.len()];
            let hash = digest(&SHA1_FOR_LEGACY_USE_ONLY, raw);
            return Some(LocalTorrent {
                hash: HEXLOWER.encode(hash.as_ref()),
                name: info.get("name").and_then(Value::text).unwrap_or("").into(),
                ..Default::default()
            });
        }
    }
    None
}

/// Запущенные µTorrent и BitTorrent. Окна с рекламой у них отдельные программы: `utorrentie.exe`.
#[cfg(windows)]
fn running() -> Vec<u32> {
    process::find(|name| {
        let known = ["utorrent", "µtorrent", "bittorrent"];
        known
            .iter()
            .filter_map(|k| name.strip_prefix(k))
            .any(|rest| !rest.starts_with("ie"))
    })
}

#[cfg(windows)]
fn portable_dir(pid: u32) -> Option<PathBuf> {
    let dir = process::exe(pid)?.parent()?.to_path_buf();
    is_utorrent(&dir).then_some(dir)
}

/// Папка настроек открытого µTorrent, если они лежат рядом с программой.
pub fn running_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    return running().into_iter().find_map(portable_dir);
    #[cfg(not(windows))]
    None
}

pub fn is_utorrent(dir: &Path) -> bool {
    dir.join("settings.dat").exists()
}

/// Порт раздачи среди открытых: сначала тот, что в настройках, иначе первый доступный из сети.
/// Только на этом компьютере µTorrent держит служебные порты, они не подходят.
#[cfg(windows)]
fn choose(open: &[SocketAddrV4], told: SocketAddrV4) -> Option<SocketAddrV4> {
    let same = open.iter().find(|a| a.port() == told.port());
    let found = same.or_else(|| open.iter().find(|a| !a.ip().is_loopback()))?;
    let ip = Some(*found.ip()).filter(|ip| !ip.is_unspecified());
    Some(SocketAddrV4::new(
        ip.unwrap_or(Ipv4Addr::LOCALHOST),
        found.port(),
    ))
}

fn is_public(torrent: &Path) -> Result<bool> {
    let data = fs::read(torrent)?;
    let torrent = parse(&data)?;
    let info = torrent.get("info").context(t!("нет info"))?;
    Ok(allows_sharing(info))
}

fn allows_sharing(info: &Value) -> bool {
    matches!(info.get("private"), None | Some(Value::Int(0)))
}

#[derive(Debug, PartialEq)]
enum Value<'a> {
    Int(i64),
    Bytes(&'a [u8]),
    List(Vec<Value<'a>>),
    Dict(Vec<(&'a [u8], Value<'a>)>),
}

impl<'a> Value<'a> {
    fn get(&self, key: &str) -> Option<&Value<'a>> {
        match self {
            Self::Dict(d) => d.iter().find(|(k, _)| *k == key.as_bytes()).map(|(_, v)| v),
            _ => None,
        }
    }

    fn int(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            _ => None,
        }
    }

    fn text(&self) -> Option<&'a str> {
        match self {
            Self::Bytes(b) => std::str::from_utf8(b).ok(),
            _ => None,
        }
    }
}

fn parse(data: &[u8]) -> Result<Value<'_>> {
    let mut rest = data;
    value(&mut rest, 0)
}

fn value<'a>(b: &mut &'a [u8], depth: usize) -> Result<Value<'a>> {
    ensure!(depth < 64, t!("слишком большая вложенность"));
    let (first, rest) = b.split_first().context(t!("данные оборваны"))?;
    Ok(match first {
        b'i' => {
            *b = rest;
            // Слишком большое число нам не нужно, но файл из-за него не бросаем.
            Value::Int(until(b, b'e')?.parse().unwrap_or(i64::MAX))
        }
        b'l' | b'd' => {
            *b = rest;
            let (mut list, mut dict) = (vec![], vec![]);
            while b.first() != Some(&b'e') {
                if *first == b'l' {
                    list.push(value(b, depth + 1)?);
                } else {
                    dict.push((bytes(b)?, value(b, depth + 1)?));
                }
            }
            *b = &b[1..];
            if *first == b'l' {
                Value::List(list)
            } else {
                Value::Dict(dict)
            }
        }
        _ => Value::Bytes(bytes(b)?),
    })
}

fn bytes<'a>(b: &mut &'a [u8]) -> Result<&'a [u8]> {
    let len = until(b, b':')?.parse().context(t!("неверная длина"))?;
    let (out, rest) = b.split_at_checked(len).context(t!("данные оборваны"))?;
    *b = rest;
    Ok(out)
}

fn until<'a>(b: &mut &'a [u8], end: u8) -> Result<&'a str> {
    let i = b
        .iter()
        .take(32)
        .position(|c| *c == end)
        .context(t!("неверное число"))?;
    let out = std::str::from_utf8(&b[..i])?;
    *b = &b[i + 1..];
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_data_is_an_error() {
        for bad in [
            &b"d3:abc"[..],
            b"99:a",
            b"i12",
            b"l",
            b"",
            b"5",
            b"d1:a",
            b"x",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        assert!(parse(&b"l".repeat(100_000)).is_err());
        assert_eq!(
            parse(b"d1:ali-5e2:bcee").unwrap().get("a"),
            Some(&Value::List(vec![Value::Int(-5), Value::Bytes(b"bc")]))
        );
    }

    #[test]
    fn only_active_public_torrents_are_listed() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/target/test-data/utorrent");
        let dir = Path::new(dir);
        let _ = fs::remove_dir_all(dir);
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("settings.dat"),
            "d10:.fileguard2:xx9:bind_porti43060ee",
        )
        .unwrap();
        let item = |name: &str, hash: char, started: u8| {
            let hash = hash.to_string().repeat(20);
            format!("{}:{name}d4:info20:{hash}7:startedi{started}ee", name.len())
        };
        let resume = [
            item("no-file.torrent", 'n', 2),
            item("private.torrent", 'p', 2),
            item("public.torrent", 'a', 2),
            item("stopped.torrent", 's', 0),
        ];
        fs::write(
            dir.join("resume.dat"),
            format!("d{}3:rec0:e", resume.concat()),
        )
        .unwrap();
        fs::write(dir.join("private.torrent"), "d4:infod7:privatei1eee").unwrap();
        for f in ["public.torrent", "stopped.torrent"] {
            fs::write(dir.join(f), "d4:infod4:name1:xee").unwrap();
        }
        let client = Utorrent::new(dir);
        let s = client.read_files(&client.dir).unwrap();
        assert_eq!(s.listen, Some("127.0.0.1:43060".parse().unwrap()));
        assert_eq!(s.hashes.into_iter().collect::<Vec<_>>(), ["61".repeat(20)]);
        assert_eq!(client.torrents().len(), 1);
        assert_eq!(
            client.export(&"61".repeat(20)).unwrap(),
            b"d4:infod4:name1:xee"
        );
        assert!(
            client.export(&"70".repeat(20)).is_none(),
            "приватная раздача"
        );
    }

    #[test]
    fn new_torrents_are_seen_before_resume_dat() {
        let dir = std::env::temp_dir().join(format!("ts-new-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("settings.dat"), "d9:bind_porti43060ee").unwrap();
        let info = "d4:name3:new6:pieces0:e";
        let file = format!("d8:announce1:x4:info{info}e");
        fs::write(dir.join("new.torrent"), &file).unwrap();
        let private = "d4:infod4:name1:p6:pieces0:7:privatei1eee";
        fs::write(dir.join("private.torrent"), private).unwrap();
        fs::write(dir.join("cut.torrent"), &file[..30]).unwrap();
        let client = Utorrent::new(&dir);
        let hashes = client.read_files(&dir).unwrap().hashes;
        let hash = HEXLOWER.encode(digest(&SHA1_FOR_LEGACY_USE_ONLY, info.as_bytes()).as_ref());
        assert_eq!(hashes.into_iter().collect::<Vec<_>>(), [hash]);
        assert_eq!(client.torrents()[0].name, "new");
        // Файл старше списка, а в списке его нет: раздачу удалили.
        std::thread::sleep(std::time::Duration::from_millis(50));
        fs::write(dir.join("resume.dat"), "de").unwrap();
        assert!(client.read_files(&dir).unwrap().hashes.is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn real_port_wins() {
        let addr = |s: &str| s.parse::<SocketAddrV4>().unwrap();
        let told = addr("127.0.0.1:100");
        let choose = |open: &[&str]| {
            let open: Vec<_> = open.iter().map(|a| addr(a)).collect();
            choose(&open, told)
        };
        assert_eq!(choose(&["0.0.0.0:7", "0.0.0.0:100"]), Some(told));
        let other = Some(addr("127.0.0.1:7"));
        assert_eq!(choose(&["127.0.0.1:10000", "0.0.0.0:7"]), other);
        let bound = Some(addr("10.0.0.2:100"));
        assert_eq!(choose(&["10.0.0.2:100"]), bound);
        assert_eq!(choose(&["127.0.0.1:10000"]), None, "служебный порт");
        assert_eq!(choose(&[]), None);
    }
}
