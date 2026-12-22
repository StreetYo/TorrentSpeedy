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

use crate::client::Snapshot;

pub struct Utorrent {
    dir: PathBuf,
    cache: Mutex<Cache>,
}

#[derive(Default)]
struct Cache {
    /// Время изменения файлов, из которых получен снимок.
    stamp: Option<(SystemTime, SystemTime)>,
    snapshot: Snapshot,
    /// Приватность раздачи не меняется, torrent-файл читаем один раз.
    public: HashMap<String, bool>,
}

impl Utorrent {
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.into(),
            cache: Mutex::default(),
        }
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        let (settings, resume) = (self.dir.join("settings.dat"), self.dir.join("resume.dat"));
        let modified = |p: &Path| {
            fs::metadata(p)
                .and_then(|m| m.modified())
                .with_context(|| format!("нет файла {}", p.display()))
        };
        let stamp = (modified(&settings)?, modified(&resume)?);
        let mut cache = self.cache.lock().unwrap();
        if cache.stamp != Some(stamp) {
            cache.snapshot = self.read(&settings, &resume, &mut cache.public)?;
            cache.stamp = Some(stamp);
        }
        Ok(cache.snapshot.clone())
    }

    fn read(
        &self,
        settings: &Path,
        resume: &Path,
        public: &mut HashMap<String, bool>,
    ) -> Result<Snapshot> {
        let data = fs::read(settings)?;
        let settings = parse(&data).context("не прочитать settings.dat")?;
        let port = settings
            .get("bind_port")
            .and_then(Value::int)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p != 0)
            .context("в µTorrent не найден порт входящих соединений")?;
        let ip = settings
            .get("net.bind_ip")
            .and_then(Value::text)
            .and_then(|s| s.parse().ok())
            .filter(|ip: &Ipv4Addr| !ip.is_unspecified())
            .unwrap_or(Ipv4Addr::LOCALHOST);

        let data = fs::read(resume)?;
        let resume = parse(&data).context("не прочитать resume.dat")?;
        let Value::Dict(items) = &resume else {
            bail!("не прочитать resume.dat");
        };
        let mut snapshot = Snapshot {
            listen: Some(SocketAddrV4::new(ip, port)),
            ..Default::default()
        };
        for (file, item) in items {
            let Some(Value::Bytes(hash)) = item.get("info") else {
                continue;
            };
            if hash.len() != 20 || item.get("started").and_then(Value::int) == Some(0) {
                continue;
            }
            let hash = HEXLOWER.encode(hash);
            let known = public.get(&hash).copied();
            let is_public = known.unwrap_or_else(|| {
                let path = self.dir.join(String::from_utf8_lossy(file).as_ref());
                match is_public(&path) {
                    Ok(p) => *public.entry(hash.clone()).or_insert(p),
                    // Признак приватности неизвестен: не показываем и проверим в следующий раз.
                    Err(_) => false,
                }
            });
            if is_public {
                snapshot.hashes.insert(hash);
            }
        }
        Ok(snapshot)
    }
}

fn is_public(torrent: &Path) -> Result<bool> {
    let data = fs::read(torrent)?;
    let torrent = parse(&data)?;
    let info = torrent.get("info").context("нет info")?;
    Ok(matches!(info.get("private"), None | Some(Value::Int(0))))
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
    ensure!(depth < 64, "слишком большая вложенность");
    let (first, rest) = b.split_first().context("данные оборваны")?;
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
    let len = until(b, b':')?.parse().context("неверная длина")?;
    let (out, rest) = b.split_at_checked(len).context("данные оборваны")?;
    *b = rest;
    Ok(out)
}

fn until<'a>(b: &mut &'a [u8], end: u8) -> Result<&'a str> {
    let i = b
        .iter()
        .take(32)
        .position(|c| *c == end)
        .context("неверное число")?;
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
        let s = Utorrent::new(dir).snapshot().unwrap();
        assert_eq!(s.listen, Some("127.0.0.1:43060".parse().unwrap()));
        assert_eq!(s.hashes.into_iter().collect::<Vec<_>>(), ["61".repeat(20)]);
    }
}
