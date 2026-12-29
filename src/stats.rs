//! Сколько получено и отдано благодаря программе: по людям и по раздачам.

use std::{
    collections::BTreeMap,
    ops::AddAssign,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::Result;
use iroh::EndpointId;
use serde::{Deserialize, Serialize};

use crate::{
    say,
    state::{Store, now},
};

const FILE: &str = "stats.json";
/// Самые старые раздачи забываем, итоги по людям при этом остаются.
const MAX_TORRENTS: usize = 1000;

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Sum {
    pub down: u64,
    pub up: u64,
}

impl AddAssign for Sum {
    fn add_assign(&mut self, other: Self) {
        self.down += other.down;
        self.up += other.up;
    }
}

/// Друг или сервер. Остаётся здесь и после удаления из друзей.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Person {
    name: String,
    server: bool,
    #[serde(flatten)]
    sum: Sum,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Torrent {
    last: u64,
    by: BTreeMap<EndpointId, Sum>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Stats {
    since: u64,
    people: BTreeMap<EndpointId, Person>,
    torrents: BTreeMap<String, Torrent>,
}

/// Всё вместе за всё время.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Total {
    /// Когда начали считать. Ноль, если обмена ещё не было.
    pub since: u64,
    pub friends: Sum,
    pub servers: Sum,
}

/// Чей это вклад в раздачу.
#[derive(Debug, PartialEq, Serialize)]
pub struct Share {
    pub name: String,
    pub server: bool,
    #[serde(flatten)]
    pub sum: Sum,
}

pub struct Ledger {
    store: Store,
    stats: Mutex<Stats>,
    changed: AtomicBool,
}

impl Ledger {
    pub fn open(store: Store) -> Arc<Self> {
        let stats = store.read_file(FILE).and_then(|data| match data {
            Some(data) => Ok(serde_json::from_slice(&data)?),
            None => Ok(Stats::default()),
        });
        // Без статистики программа работает, поэтому испорченный файл ей не мешает.
        let stats = stats.unwrap_or_else(|e| {
            say!(format!("{FILE}: {e:#}"));
            Stats::default()
        });
        Arc::new(Self {
            store,
            stats: Mutex::new(stats),
            changed: AtomicBool::new(false),
        })
    }

    pub fn save(&self) -> Result<()> {
        if !self.changed.swap(false, Ordering::Relaxed) {
            return Ok(());
        }
        let data = {
            let mut stats = self.stats.lock().unwrap();
            while stats.torrents.len() > MAX_TORRENTS {
                let oldest = stats.torrents.iter().min_by_key(|(_, t)| t.last);
                let oldest = oldest.map(|(hash, _)| hash.clone()).unwrap_or_default();
                stats.torrents.remove(&oldest);
            }
            serde_json::to_vec(&*stats)?
        };
        self.store.write_file(FILE, &data)
    }

    /// Запоминает, как зовут друга или сервер.
    pub fn meet(&self, id: EndpointId, name: &str, server: bool) {
        let mut stats = self.stats.lock().unwrap();
        let person = stats.people.entry(id).or_default();
        (person.name, person.server) = (name.into(), server);
    }

    fn add(&self, who: EndpointId, sum: Sum) {
        let mut stats = self.stats.lock().unwrap();
        if stats.since == 0 {
            stats.since = now();
        }
        stats.people.entry(who).or_default().sum += sum;
        self.changed.store(true, Ordering::Relaxed);
    }

    fn add_to(&self, hash: &str, who: EndpointId, sum: Sum) {
        let mut stats = self.stats.lock().unwrap();
        let torrent = stats.torrents.entry(hash.into()).or_default();
        torrent.last = now();
        *torrent.by.entry(who).or_default() += sum;
    }

    pub fn person(&self, id: EndpointId) -> Sum {
        let stats = self.stats.lock().unwrap();
        stats.people.get(&id).map(|p| p.sum).unwrap_or_default()
    }

    /// После переустановки у сервера новый ключ, поэтому считаем по имени.
    pub fn server(&self, name: &str) -> Sum {
        self.sum_of(|p| p.server && p.name == name)
    }

    fn sum_of(&self, fits: impl Fn(&Person) -> bool) -> Sum {
        let stats = self.stats.lock().unwrap();
        let mut sum = Sum::default();
        for p in stats.people.values().filter(|p| fits(p)) {
            sum += p.sum;
        }
        sum
    }

    pub fn total(&self) -> Total {
        // Отдельной строкой: внутри `Total { .. }` замок держался бы до конца, а он нужен и `sum_of`.
        let since = self.stats.lock().unwrap().since;
        Total {
            since,
            friends: self.sum_of(|p| !p.server),
            servers: self.sum_of(|p| p.server),
        }
    }

    /// Кто сколько передал в этой раздаче. Сначала серверы.
    pub fn torrent(&self, hash: &str) -> Vec<Share> {
        let stats = self.stats.lock().unwrap();
        let mut shares: Vec<Share> = vec![];
        for (id, sum) in stats.torrents.get(hash).iter().flat_map(|t| &t.by) {
            let Some(p) = stats.people.get(id) else {
                continue;
            };
            let same = |s: &&mut Share| p.server && s.server && s.name == p.name;
            match shares.iter_mut().find(same) {
                Some(s) => s.sum += *sum,
                None => shares.push(Share {
                    name: p.name.clone(),
                    server: p.server,
                    sum: *sum,
                }),
            }
        }
        shares.sort_by(|a, b| (!a.server, &a.name).cmp(&(!b.server, &b.name)));
        shares
    }
}

/// Счётчик одного соединения. Раздача может стать известна уже после первых байтов.
pub struct Meter {
    ledger: Arc<Ledger>,
    who: EndpointId,
    hash: Arc<OnceLock<String>>,
    waiting: Mutex<Sum>,
}

/// Столько ждём, пока друг назовёт раздачу. Старые версии этого не делают.
const PATIENCE: u64 = 1024 * 1024;

impl Meter {
    pub fn new(ledger: Arc<Ledger>, who: EndpointId, hash: Arc<OnceLock<String>>) -> Self {
        Self {
            ledger,
            who,
            hash,
            waiting: Mutex::default(),
        }
    }

    /// `guess`: какая это раздача, если друг её так и не назвал.
    pub fn count(&self, sum: Sum, guess: impl FnOnce() -> Option<String>) {
        self.ledger.add(self.who, sum);
        let mut waiting = self.waiting.lock().unwrap();
        *waiting += sum;
        let hash = match self.hash.get() {
            Some(hash) => Some(hash.clone()),
            None if waiting.down + waiting.up > PATIENCE => guess(),
            None => None,
        };
        if let Some(hash) = hash {
            self.ledger
                .add_to(&hash, self.who, std::mem::take(&mut *waiting));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    fn store() -> Store {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/target/test-data");
        let name = format!("stats-{}", SecretKey::generate().public());
        Store::open(std::path::Path::new(dir).join(name)).unwrap()
    }

    fn sum(down: u64, up: u64) -> Sum {
        Sum { down, up }
    }

    #[test]
    fn stats_survive_restart_and_new_server_key() {
        let store = store();
        let [alex, old, new] = std::array::from_fn(|_| SecretKey::generate().public());
        let ledger = Ledger::open(store.clone());
        assert_eq!(ledger.total(), Total::default());
        ledger.meet(alex, "Alex", false);
        ledger.meet(old, "a.org", true);
        ledger.meet(new, "a.org", true);
        for (who, s) in [(alex, sum(5, 7)), (old, sum(10, 1)), (new, sum(20, 2))] {
            let known = Arc::new(OnceLock::from("aa".to_string()));
            Meter::new(ledger.clone(), who, known).count(s, || None);
        }
        ledger.save().unwrap();

        let ledger = Ledger::open(store);
        assert_eq!(ledger.person(alex), sum(5, 7));
        assert_eq!(ledger.server("a.org"), sum(30, 3));
        let total = ledger.total();
        assert!(total.since > 0);
        assert_eq!((total.friends, total.servers), (sum(5, 7), sum(30, 3)));
        let shares = ledger.torrent("aa");
        let names: Vec<_> = shares.iter().map(|s| (s.name.as_str(), s.sum)).collect();
        assert_eq!(names, [("a.org", sum(30, 3)), ("Alex", sum(5, 7))]);
        assert!(ledger.torrent("bb").is_empty());
    }

    #[test]
    fn torrent_named_late_gets_everything() {
        let ledger = Ledger::open(store());
        let who = SecretKey::generate().public();
        ledger.meet(who, "Alex", false);
        let name = Arc::new(OnceLock::new());
        let meter = Meter::new(ledger.clone(), who, name.clone());
        meter.count(sum(3, 0), || Some("guess".into()));
        assert!(ledger.torrent("guess").is_empty());
        name.set("aa".to_string()).unwrap();
        meter.count(sum(4, 1), || Some("guess".into()));
        assert_eq!(ledger.torrent("aa")[0].sum, sum(7, 1));

        // Старая версия раздачу не называет, но общая раздача только одна.
        let meter = Meter::new(ledger.clone(), who, Arc::default());
        meter.count(sum(PATIENCE + 1, 0), || Some("guess".into()));
        assert_eq!(ledger.torrent("guess")[0].sum, sum(PATIENCE + 1, 0));
        assert_eq!(ledger.person(who), sum(PATIENCE + 8, 1));
    }

    #[test]
    fn damaged_file_does_not_stop_the_program() {
        let store = store();
        store.write_file(FILE, b"{").unwrap();
        assert_eq!(Ledger::open(store).total(), Total::default());
    }
}
