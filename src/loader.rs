//! Загрузчик: сервер качает раздачи сам и передаёт их по туннелю тем, кому разрешил владелец.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use data_encoding::BASE64;
use iroh::EndpointId;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
    time::timeout,
};

use crate::{
    client::{Snapshot, parse_hash},
    say,
    state::now,
    t,
};

/// Этот порт открывает `loader-setup.sh`.
const PORT: u16 = 26910;
const DAY: u64 = 86_400;
const KEEP_READY: u64 = 3 * DAY;
const KEEP_UNFINISHED: u64 = 7 * DAY;
/// Столько места на диске всегда остаётся серверу.
const RESERVE: u64 = 2_000_000_000;
const MAX_JOBS: usize = 20;
const MAX_TORRENT: usize = 10 << 20;
/// Torrent-файл в base64 и немного остального.
pub const MAX_ASK: usize = MAX_TORRENT / 3 * 4 + 64 * 1024;
pub const MAX_ANSWER: usize = 1 << 20;
const STEP_TIMEOUT: Duration = Duration::from_secs(30);

/// Что программа друга или владельца просит у сервера.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Ask {
    List,
    Add {
        hash: String,
        source: Source,
    },
    Remove {
        hash: String,
    },
    /// Полный список тех, кому можно качать. Принимается только от владельца.
    Members(Vec<Member>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// Torrent-файл в base64.
    Torrent(String),
    Magnet(String),
}

impl Source {
    pub fn torrent(file: &[u8]) -> Result<Self> {
        ensure!(
            file.len() <= MAX_TORRENT,
            t!("torrent-файл слишком большой")
        );
        Ok(Self::Torrent(BASE64.encode(file)))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Member {
    pub id: EndpointId,
    pub name: String,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Report {
    /// Сколько ещё можно скачать.
    pub free: u64,
    pub jobs: Vec<JobView>,
    /// Кому можно качать. Приходит только владельцу.
    pub members: Option<BTreeSet<EndpointId>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobView {
    hash: String,
    name: String,
    /// Ноль, пока сервер не узнал состав раздачи.
    size: u64,
    done: u64,
    down: u64,
    state: JobState,
    pub error: Option<String>,
    /// Кто попросил скачать. Приходит только владельцу.
    by: BTreeSet<EndpointId>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    /// Ищет описание раздачи.
    #[default]
    Meta,
    Checking,
    Loading,
    Ready,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Job {
    #[serde(default)]
    name: String,
    source: Source,
    by: BTreeSet<EndpointId>,
    added: u64,
    #[serde(default)]
    ready: Option<u64>,
    /// Почему сервер отказался качать дальше.
    #[serde(default)]
    error: Option<String>,
}

impl Job {
    fn expired(&self, now: u64) -> bool {
        match self.ready {
            Some(t) => now > t + KEEP_READY,
            None => now > self.added + KEEP_UNFINISHED,
        }
    }
}

type Jobs = BTreeMap<String, Job>;

#[derive(Debug, Default, Clone, Deserialize)]
struct Progress {
    name: String,
    size: u64,
    done: u64,
    down: u64,
    state: JobState,
    error: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Status {
    free: u64,
    jobs: BTreeMap<String, Progress>,
}

impl Status {
    /// Сколько места останется, когда докачается всё начатое.
    fn spare(&self) -> i64 {
        let left: u64 = self
            .jobs
            .values()
            .map(|p| p.size - p.done.min(p.size))
            .sum();
        self.free as i64 - left as i64 - RESERVE as i64
    }
}

pub struct Loader {
    core: Mutex<Core>,
}

struct Core {
    dir: PathBuf,
    jobs: Jobs,
    status: Status,
    process: Option<Process>,
}

impl Loader {
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)
            .with_context(|| t!("не создать папку {path}", path = dir.display()))?;
        let jobs = match fs::read(dir.join("jobs.json")) {
            Ok(b) => serde_json::from_slice(&b).context(t!("список загрузок повреждён"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Jobs::new(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            core: Mutex::new(Core {
                dir: dir.into(),
                jobs,
                status: Status::default(),
                process: None,
            }),
        })
    }

    pub async fn snapshot(&self) -> Result<Snapshot> {
        let mut core = self.core.lock().await;
        core.refresh().await?;
        let shared = |p: &Progress| matches!(p.state, JobState::Loading | JobState::Ready);
        let active = core.status.jobs.iter().filter(|(_, p)| shared(p));
        Ok(Snapshot {
            listen: Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, PORT)),
            hashes: active.map(|(h, _)| h.clone()).collect(),
            down: None,
        })
    }

    pub async fn ensure_peer(&self, hash: &str, peer: SocketAddr) -> Result<()> {
        let ask = json!({"do": "peer", "hash": hash, "ip": peer.ip(), "port": peer.port()});
        self.core.lock().await.call(ask).await
    }

    pub async fn report(&self, who: EndpointId, owner: bool) -> Report {
        self.core.lock().await.report(who, owner)
    }

    pub async fn add(&self, who: EndpointId, hash: &str, source: Source) -> Result<()> {
        let hash = parse_hash(hash)?;
        let mut core = self.core.lock().await;
        core.refresh().await?;
        if let Some(job) = core.jobs.get_mut(&hash)
            && job.error.is_none()
        {
            job.by.insert(who);
            return core.save();
        }
        core.remove(&hash).await?;
        ensure!(
            core.jobs.len() < MAX_JOBS,
            t!("на сервере уже {MAX_JOBS} раздач, уберите лишние", MAX_JOBS)
        );
        if let Source::Torrent(file) = &source {
            #[derive(Deserialize)]
            struct Probe {
                size: u64,
            }
            let probe = json!({"do": "probe", "torrent": file});
            let Probe { size } = core.call(probe).await?;
            core.make_room(size).await?;
        }
        core.call::<()>(add_command(&hash, &source, false)).await?;
        let job = Job {
            name: String::new(),
            source,
            by: BTreeSet::from([who]),
            added: now(),
            ready: None,
            error: None,
        };
        core.jobs.insert(hash.clone(), job);
        core.save()?;
        say!(t!("Качаю {hash}", hash));
        core.refresh().await
    }

    /// Владелец убирает любую раздачу. Остальные отказываются от своей заявки,
    /// файлы удаляются вместе с последней.
    pub async fn remove(&self, who: EndpointId, owner: bool, hash: &str) -> Result<()> {
        let mut core = self.core.lock().await;
        let job = core
            .jobs
            .get_mut(hash)
            .context(t!("такой раздачи на сервере нет"))?;
        ensure!(
            owner || job.by.contains(&who),
            t!("эту раздачу заказали не вы")
        );
        job.by.remove(&who);
        if owner || job.by.is_empty() {
            core.remove(hash).await?;
        }
        core.save()
    }

    /// Доступ закрыт: заявки этих людей больше не нужны.
    pub async fn forget(&self, people: &BTreeSet<EndpointId>) -> Result<()> {
        let mut core = self.core.lock().await;
        for hash in withdraw(&mut core.jobs, people) {
            core.remove(&hash).await?;
        }
        core.save()
    }
}

/// Убирает людей из заявок и возвращает раздачи, которые теперь никому не нужны.
fn withdraw(jobs: &mut Jobs, people: &BTreeSet<EndpointId>) -> Vec<String> {
    let mut orphans = vec![];
    for (hash, job) in jobs {
        let before = job.by.len();
        job.by.retain(|id| !people.contains(id));
        if job.by.is_empty() && before > 0 {
            orphans.push(hash.clone());
        }
    }
    orphans
}

/// Какие скачанные раздачи удалить, начиная со старых, чтобы набрать `need` байт.
/// `None`: не хватит, даже если удалить все.
fn to_evict(jobs: &Jobs, status: &Status, need: i64) -> Option<Vec<String>> {
    let mut ready: Vec<_> = jobs
        .iter()
        .filter_map(|(hash, job)| Some((job.ready?, hash)))
        .collect();
    ready.sort();
    let (mut found, mut evict) = (0, vec![]);
    for (_, hash) in ready {
        if found >= need {
            break;
        }
        found += status.jobs.get(hash).map_or(0, |p| p.done as i64);
        evict.push(hash.clone());
    }
    (found >= need).then_some(evict)
}

fn add_command(hash: &str, source: &Source, done: bool) -> serde_json::Value {
    let (torrent, magnet) = match source {
        Source::Torrent(t) => (Some(t), None),
        Source::Magnet(m) => (None, Some(m)),
    };
    json!({"do": "add", "hash": hash, "torrent": torrent, "magnet": magnet, "done": done})
}

fn gigabytes(bytes: i64) -> String {
    t!("{n} ГБ", n = format!("{:.1}", bytes.max(0) as f64 / 1e9))
}

impl Core {
    fn save(&self) -> Result<()> {
        let tmp = self.dir.join("jobs.json.tmp");
        fs::write(&tmp, serde_json::to_vec(&self.jobs)?)?;
        Ok(fs::rename(tmp, self.dir.join("jobs.json"))?)
    }

    fn report(&self, who: EndpointId, owner: bool) -> Report {
        let mine = self
            .jobs
            .iter()
            .filter(|(_, j)| owner || j.by.contains(&who));
        Report {
            free: self.status.spare().max(0) as u64,
            jobs: mine
                .map(|(hash, job)| {
                    let p = self.status.jobs.get(hash).cloned().unwrap_or_default();
                    JobView {
                        hash: hash.clone(),
                        name: job.name.clone(),
                        size: p.size,
                        done: p.done,
                        down: p.down,
                        state: p.state,
                        error: job.error.clone(),
                        by: if owner {
                            job.by.clone()
                        } else {
                            BTreeSet::new()
                        },
                    }
                })
                .collect(),
            members: None,
        }
    }

    /// Узнаёт состояние раздач, удаляет устаревшие и следит за местом на диске.
    async fn refresh(&mut self) -> Result<()> {
        self.status = self.call(json!({"do": "status"})).await?;
        let mut changed = false;
        for (hash, p) in &mut self.status.jobs {
            let Some(job) = self.jobs.get_mut(hash) else {
                continue;
            };
            if job.name != p.name {
                job.name.clone_from(&p.name);
                changed = true;
            }
            if p.state == JobState::Ready && job.ready.is_none() {
                job.ready = Some(now());
                changed = true;
                say!(t!("Скачано: {name}", name = p.name));
            }
            if let Some(e) = p.error.take() {
                job.error = Some(e);
                changed = true;
            }
        }
        if self.status.spare() < 0 {
            // Размер magnet-ссылки заранее неизвестен, поэтому место могло кончиться и здесь.
            changed = true;
            if let Err(e) = self.make_room(0).await {
                let loading = self
                    .jobs
                    .iter_mut()
                    .filter(|(_, j)| j.ready.is_none() && j.error.is_none());
                if let Some((_, job)) = loading.max_by_key(|(_, j)| j.added) {
                    job.error = Some(format!("{e:#}"));
                }
            }
        }
        let now = now();
        let old = self.jobs.iter().filter(|(_, j)| j.expired(now));
        for hash in old.map(|(h, _)| h.clone()).collect::<Vec<_>>() {
            self.remove(&hash).await?;
            changed = true;
        }
        // Раздачу с ошибкой останавливаем, а причина остаётся в списке.
        let failed = self
            .jobs
            .iter()
            .filter(|(h, j)| j.error.is_some() && self.status.jobs.contains_key(*h));
        for hash in failed.map(|(h, _)| h.clone()).collect::<Vec<_>>() {
            self.call::<()>(json!({"do": "remove", "hash": hash}))
                .await?;
            self.status.jobs.remove(&hash);
        }
        if changed { self.save() } else { Ok(()) }
    }

    /// Освобождает место под ещё `size` байт, удаляя скачанное.
    async fn make_room(&mut self, size: u64) -> Result<()> {
        let spare = self.status.spare();
        let need = size as i64 - spare;
        let Some(evict) = to_evict(&self.jobs, &self.status, need) else {
            bail!(t!(
                "на сервере не хватает места: нужно {need}, свободно {free}",
                need = gigabytes(size as i64),
                free = gigabytes(spare)
            ));
        };
        for hash in evict {
            say!(t!("Освобождаю место: удаляю {hash}", hash));
            self.remove(&hash).await?;
        }
        Ok(())
    }

    async fn remove(&mut self, hash: &str) -> Result<()> {
        if self.jobs.contains_key(hash) {
            self.call::<()>(json!({"do": "remove", "hash": hash}))
                .await?;
            self.jobs.remove(hash);
            self.status.jobs.remove(hash);
        }
        Ok(())
    }

    /// Запускает загрузчик, если он ещё не работает, и возвращает ему прежние раздачи.
    async fn process(&mut self) -> Result<&mut Process> {
        if self.process.is_none() {
            let mut process = Process::start(&self.dir)?;
            for (hash, job) in self.jobs.iter_mut().filter(|(_, j)| j.error.is_none()) {
                let add = add_command(hash, &job.source, job.ready.is_some());
                if let Err(e) = process.call(&add).await? {
                    job.error = Some(e);
                }
            }
            self.process = Some(process);
        }
        Ok(self.process.as_mut().expect("только что запущен"))
    }

    async fn call<T: DeserializeOwned>(&mut self, command: serde_json::Value) -> Result<T> {
        let answer = match self.process().await {
            Ok(process) => process.call(&command).await,
            Err(e) => Err(e),
        };
        match answer {
            Ok(Ok(value)) => Ok(serde_json::from_value(value)?),
            Ok(Err(e)) => bail!("{e}"),
            Err(e) => {
                // Процесс убивается вместе с этой записью, при следующем вызове запустится новый.
                self.process = None;
                Err(e).context(t!("загрузчик не работает"))
            }
        }
    }
}

struct Process {
    _child: Child,
    stdin: ChildStdin,
    stdout: tokio::io::Lines<BufReader<ChildStdout>>,
}

impl Process {
    fn start(dir: &Path) -> Result<Self> {
        let python = std::env::var_os("TORRENTSPEEDY_PYTHON").unwrap_or("python3".into());
        let mut child = Command::new(python)
            .args(["-W", "ignore", "-c", include_str!("loader.py")])
            .arg(dir)
            .arg(PORT.to_string())
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context(t!("не запустить python3"))?;
        Ok(Self {
            stdin: child.stdin.take().context(t!("нет stdin"))?,
            stdout: BufReader::new(child.stdout.take().context(t!("нет stdout"))?).lines(),
            _child: child,
        })
    }

    /// Внешняя ошибка: процесс сломался. Внутренняя: он отказал в этой команде.
    async fn call(
        &mut self,
        command: &serde_json::Value,
    ) -> Result<std::result::Result<serde_json::Value, String>> {
        let line = format!("{command}\n");
        let answer = timeout(STEP_TIMEOUT, async {
            self.stdin.write_all(line.as_bytes()).await?;
            self.stdin.flush().await?;
            self.stdout.next_line().await
        });
        let line = answer
            .await
            .context(t!("нет ответа"))??
            .context(t!("процесс завершился"))?;
        Ok(serde_json::from_str(&line)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    const GB: u64 = 1_000_000_000;

    fn id() -> EndpointId {
        SecretKey::generate().public()
    }

    fn job(by: &[EndpointId], ready: Option<u64>) -> Job {
        Job {
            name: String::new(),
            source: Source::Magnet(String::new()),
            by: by.iter().copied().collect(),
            added: 0,
            ready,
            error: None,
        }
    }

    fn progress(size: u64, done: u64) -> Progress {
        Progress {
            size,
            done,
            ..Default::default()
        }
    }

    #[test]
    fn revoked_access_removes_only_own_requests() {
        let (a, b) = (id(), id());
        let mut jobs = Jobs::from([
            ("only-a".into(), job(&[a], None)),
            ("both".into(), job(&[a, b], None)),
            ("only-b".into(), job(&[b], None)),
        ]);
        assert_eq!(withdraw(&mut jobs, &BTreeSet::from([a])), ["only-a"]);
        assert_eq!(jobs["both"].by, BTreeSet::from([b]));
    }

    #[test]
    fn oldest_ready_go_first_and_unfinished_stay() {
        let jobs = Jobs::from([
            ("new".into(), job(&[], Some(20))),
            ("old".into(), job(&[], Some(10))),
            ("loading".into(), job(&[], None)),
        ]);
        let status = Status {
            free: 3 * GB,
            jobs: BTreeMap::from([
                ("new".into(), progress(4 * GB, 4 * GB)),
                ("old".into(), progress(3 * GB, 3 * GB)),
                ("loading".into(), progress(GB, 0)),
            ]),
        };
        assert_eq!(status.spare(), 0);
        let evict = |need: u64| to_evict(&jobs, &status, need as i64);
        assert_eq!(evict(0).unwrap(), [""; 0]);
        assert_eq!(evict(2 * GB).unwrap(), ["old"]);
        assert_eq!(evict(5 * GB).unwrap(), ["old", "new"]);
        assert_eq!(evict(8 * GB), None);
    }

    #[test]
    fn friend_sees_only_own_requests() {
        let (a, b) = (id(), id());
        let core = Core {
            dir: PathBuf::new(),
            jobs: Jobs::from([
                ("x".into(), job(&[a], None)),
                ("y".into(), job(&[a, b], None)),
            ]),
            status: Status::default(),
            process: None,
        };
        let seen = |who, owner| {
            let jobs = core.report(who, owner).jobs;
            jobs.into_iter()
                .map(|j| (j.hash, j.by.len()))
                .collect::<Vec<_>>()
        };
        assert_eq!(seen(b, false), [("y".to_string(), 0)]);
        assert_eq!(
            seen(id(), true),
            [("x".to_string(), 1), ("y".to_string(), 2)]
        );
    }

    #[test]
    fn old_downloads_expire() {
        assert!(!job(&[], None).expired(KEEP_UNFINISHED));
        assert!(job(&[], None).expired(KEEP_UNFINISHED + 1));
        assert!(job(&[], Some(0)).expired(KEEP_READY + 1));
        assert!(!job(&[], Some(KEEP_UNFINISHED)).expired(KEEP_UNFINISHED + KEEP_READY));
    }
}
