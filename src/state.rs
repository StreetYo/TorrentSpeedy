//! Ключ устройства, друзья и приглашения. Всё лежит в одной папке данных.

use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::Write,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use data_encoding::BASE32_NOPAD;
use iroh::{EndpointId, SecretKey};
use serde::{Deserialize, Serialize};

use crate::{i18n::Text, loader::Member, relay::Relay, t};

pub const INVITE_SECRET_LEN: usize = 16;
pub type InviteSecret = [u8; INVITE_SECRET_LEN];

const INVITE_PREFIX: &str = "TS2-";
const INVITE_HEAD: usize = 32 + INVITE_SECRET_LEN + 8;
const MAX_INVITE_RELAYS: usize = 4;
/// Больше стольких relay от друзей не берём.
const MAX_RELAYS: usize = 12;
/// Сколько ждать друзей, которые не появляются в сети.
const OUTDATED: &str = "?";
const KEEP_RETIRED: u64 = 30 * 24 * 60 * 60;
const MAX_NAME_CHARS: usize = 32;
/// Сколько серверов может открыть нам один друг.
const MAX_OFFERS: usize = 4;
/// Имя, пока друг не назвал своё.
pub const DEFAULT_NAME: Text = t!("Друг");

/// Код для пересылки: приставка, base32 и контрольная сумма.
pub fn seal(prefix: &str, data: &[u8]) -> String {
    let sum = blake3::hash(data);
    let all = [data, &sum.as_bytes()[..4]].concat();
    format!("{prefix}{}", BASE32_NOPAD.encode(&all))
}

/// Находит код и внутри целого сообщения, которое переслал друг.
pub fn unseal(prefix: &str, text: &str) -> Result<Vec<u8>> {
    let text = text.to_ascii_uppercase();
    let (_, rest) = text
        .split_once(prefix)
        .with_context(|| t!("код должен начинаться с {prefix}", prefix))?;
    let body: String = rest
        .chars()
        .take_while(|c| matches!(c, 'A'..='Z' | '2'..='7'))
        .collect();
    let mut b = BASE32_NOPAD
        .decode(body.as_bytes())
        .ok()
        .context(t!("код скопирован не полностью"))?;
    let (data, sum) = b
        .split_last_chunk::<4>()
        .context(t!("код скопирован не полностью"))?;
    ensure!(
        blake3::hash(data).as_bytes()[..4] == *sum,
        t!("код скопирован не полностью или с ошибкой")
    );
    b.truncate(b.len() - 4);
    Ok(b)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ClientConfig {
    /// Пароль здесь не хранится: он в хранилище паролей Windows или в переменной окружения.
    Qbittorrent { url: String, user: String },
    /// Порт и раздачи читаются из файлов µTorrent в этой папке.
    Utorrent { dir: PathBuf },
    /// Клиент без API: известны только порт раздачи и список info_hash.
    Manual { port: u16, hashes: Vec<String> },
    /// Программа работает на сервере и качает сама, в эту папку.
    Loader { dir: PathBuf },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Friend {
    pub id: EndpointId,
    pub name: String,
    /// Номер друга. Из него получается отдельный локальный адрес 127.77.0.<slot>.
    pub slot: u8,
    /// Секрет чужого приглашения, пока оно не подтверждено.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<InviteSecret>,
    /// Это не человек, а сервер, который качает раздачи.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<LoaderAccess>,
    /// Адреса relay, которыми друг пользуется, по его последнему ответу.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub relays: BTreeSet<String>,
    /// О каком наборе наших relay друг уже знает, см. `State::relays_mark`.
    /// Пусто у тех, кого добавили до 0.9.0: что они знают, неизвестно.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub told: String,
}

/// Relay в нашем списке и откуда он взялся.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnownRelay {
    #[serde(flatten)]
    pub relay: Relay,
    /// Друг, от которого он пришёл. Такой дальше сами не передаём: это чужой сервер.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<EndpointId>,
    /// Точно наш: подключён из этой программы по SSH.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mine: bool,
    /// Когда его убрали. Остаётся запасным путём, пока о замене не узнают все друзья.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired: Option<u64>,
}

/// Что рассказываем другу о своих relay.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct RelayCard {
    /// Чем он может пользоваться.
    share: Vec<SharedRelay>,
    /// Адреса всех, на которых мы сидим. Чего здесь нет, тем больше не пользуемся.
    using: BTreeSet<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SharedRelay {
    #[serde(flatten)]
    relay: Relay,
    mine: bool,
}

/// Что изменилось после рассказа друга.
#[derive(Debug, Default, PartialEq)]
pub struct RelayNews {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    /// Пора подключиться заново: список или токен стал другим.
    pub changed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoaderAccess {
    pub host: String,
    /// Друг, который открыл нам доступ. У своего сервера пусто.
    pub from: Option<EndpointId>,
    /// Кому из друзей разрешено качать через свой сервер.
    #[serde(default)]
    pub allowed: BTreeSet<EndpointId>,
}

/// Сервер, который владелец открывает другу.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Offer {
    pub id: EndpointId,
    pub host: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Invite {
    secret_hash: String,
    expires: u64,
    /// Сразу разрешить другу качать через наши серверы.
    #[serde(default)]
    loader: bool,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct State {
    /// Как меня видят друзья.
    #[serde(default)]
    pub name: String,
    /// Включать ускорение при запуске программы с окном.
    #[serde(default)]
    pub enabled: bool,
    pub client: Option<ClientConfig>,
    #[serde(default)]
    pub friends: Vec<Friend>,
    #[serde(default)]
    invites: Vec<Invite>,
    #[serde(default)]
    pub relays: Vec<KnownRelay>,
    /// Адреса relay, которые пользователь убрал: от друзей их обратно не берём.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub refused: BTreeSet<String>,
    /// Код языка. Пусто у тех, кто ставил программу, пока она была только на русском.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    /// Не ставить новые версии без спроса.
    #[serde(default)]
    pub manual_update: bool,
    /// Автозапуск уже включён по умолчанию или выбран пользователем. Больше сами его не меняем.
    #[serde(default)]
    pub autostart_set: bool,
    /// Новые раздачи не ускорять, пока их не включат: работают только раздачи из `chosen`.
    #[serde(default)]
    pub only_chosen: bool,
    #[serde(default)]
    pub chosen: BTreeSet<String>,
    /// Обычный режим: ускоряется всё, кроме этих раздач.
    #[serde(default)]
    pub skipped: BTreeSet<String>,
    /// Только на сервере: кто управляет доступом к нему.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<EndpointId>,
}

impl State {
    /// Какие из этих раздач ускорять.
    pub fn pick(&self, all: &BTreeSet<String>) -> BTreeSet<String> {
        if self.only_chosen {
            all & &self.chosen
        } else {
            all - &self.skipped
        }
    }

    pub fn choose(&mut self, hash: &str, on: bool) {
        // В обоих списках, чтобы выбор пережил смену режима.
        let (yes, no) = if on {
            (&mut self.chosen, &mut self.skipped)
        } else {
            (&mut self.skipped, &mut self.chosen)
        };
        no.remove(hash);
        yes.insert(hash.into());
    }

    /// Меняет судьбу только новых раздач. Те, что уже есть (`all`), остаются как были.
    pub fn set_only_chosen(&mut self, on: bool, all: &BTreeSet<String>) {
        let picked = self.pick(all);
        for hash in all {
            self.choose(hash, picked.contains(hash));
        }
        self.only_chosen = on;
    }

    pub fn friend(&self, id: EndpointId) -> Option<&Friend> {
        self.friends.iter().find(|f| f.id == id)
    }

    pub fn add_friend(
        &mut self,
        id: EndpointId,
        name: &str,
        pending: Option<InviteSecret>,
    ) -> Result<()> {
        let name = clean_name(name);
        if let Some(f) = self.friends.iter_mut().find(|f| f.id == id) {
            f.pending = pending;
            return Ok(());
        }
        self.push_friend(id, &name, pending, None)
    }

    fn push_friend(
        &mut self,
        id: EndpointId,
        name: &str,
        pending: Option<InviteSecret>,
        loader: Option<LoaderAccess>,
    ) -> Result<()> {
        let slot = (2..=254)
            .find(|s| self.friends.iter().all(|f| f.slot != *s))
            .context(t!("слишком много друзей"))?;
        let name = self.unique_name(id, name);
        self.friends.push(Friend {
            id,
            name,
            slot,
            pending,
            loader,
            relays: BTreeSet::new(),
            told: String::new(),
        });
        Ok(())
    }

    // ---- серверы, которые качают раздачи ----

    /// Запоминает свой сервер. Права, выданные раньше, сохраняются.
    pub fn add_own_loader(&mut self, id: EndpointId, host: &str) -> Result<()> {
        // Сервер с тем же именем переустановили с нуля: ключ у него новый, а люди те же.
        let old = self
            .friends
            .iter()
            .position(|f| matches!(&f.loader, Some(l) if l.from.is_none() && l.host == host));
        let allowed = old.and_then(|i| self.friends.remove(i).loader);
        self.friends.retain(|f| f.id != id);
        let access = LoaderAccess {
            host: host.into(),
            from: None,
            allowed: allowed.map(|l| l.allowed).unwrap_or_default(),
        };
        self.push_friend(id, &clean_name(host), None, Some(access))
    }

    /// Свой сервер по ключу.
    fn own_loader(&mut self, id: EndpointId) -> Option<&mut LoaderAccess> {
        let f = self.friends.iter_mut().find(|f| f.id == id)?;
        f.loader.as_mut().filter(|l| l.from.is_none())
    }

    pub fn set_access(&mut self, loader: EndpointId, friend: EndpointId, on: bool) -> Result<()> {
        let person = self.friend(friend).is_some_and(|f| f.loader.is_none());
        ensure!(person, t!("такого друга нет"));
        let own = self.own_loader(loader).context(t!("это не ваш сервер"))?;
        if on {
            own.allowed.insert(friend);
        } else {
            own.allowed.remove(&friend);
        }
        Ok(())
    }

    /// Кого свой сервер должен пускать. `None`: этим сервером управляет кто-то другой.
    pub fn wanted_members(&self, loader: EndpointId) -> Option<Vec<Member>> {
        let access = self.friend(loader)?.loader.as_ref()?;
        let people = self
            .friends
            .iter()
            .filter(|f| access.allowed.contains(&f.id));
        access.from.is_none().then(|| {
            people
                .map(|f| Member {
                    id: f.id,
                    name: f.name.clone(),
                })
                .collect()
        })
    }

    /// Что ответить другу на вопрос, через какие наши серверы ему можно качать.
    pub fn offers_for(&self, friend: EndpointId) -> Vec<Offer> {
        self.friends
            .iter()
            .filter_map(|f| Some((f.id, f.loader.as_ref()?)))
            .filter(|(_, l)| l.from.is_none() && l.allowed.contains(&friend))
            .map(|(id, l)| Offer {
                id,
                host: l.host.clone(),
            })
            .collect()
    }

    /// Приводит серверы, открытые этим другом, к его последнему ответу.
    /// Возвращает имена появившихся и пропавших.
    pub fn take_offers(
        &mut self,
        from: EndpointId,
        me: EndpointId,
        offers: &[Offer],
    ) -> Result<(Vec<String>, Vec<String>)> {
        let (mut added, mut removed) = (vec![], vec![]);
        self.friends.retain(|f| {
            let keep = !matches!(&f.loader, Some(l) if l.from == Some(from))
                || offers.iter().any(|o| o.id == f.id);
            if !keep {
                removed.push(f.name.clone());
            }
            keep
        });
        for o in offers.iter().take(MAX_OFFERS) {
            // Чужой ответ не должен подменять людей и серверы, которые уже есть в списке.
            if o.id == me || self.friend(o.id).is_some() {
                continue;
            }
            let host = clean_name(&o.host);
            let access = LoaderAccess {
                host: host.clone(),
                from: Some(from),
                allowed: BTreeSet::new(),
            };
            self.push_friend(o.id, &host, None, Some(access))?;
            added.push(host);
        }
        Ok((added, removed))
    }

    /// На сервере: оставляет в списке только владельца и этих людей. Возвращает тех, кого убрал.
    pub fn set_members(&mut self, members: &[Member]) -> Result<BTreeSet<EndpointId>> {
        let owner = self.owner;
        let stays = |id| owner == Some(id) || members.iter().any(|m| m.id == id);
        let gone = self.friends.iter().map(|f| f.id).filter(|id| !stays(*id));
        let gone: BTreeSet<_> = gone.collect();
        self.friends.retain(|f| stays(f.id));
        for m in members {
            self.add_friend(m.id, &m.name, None)?;
        }
        Ok(gone)
    }

    fn unique_name(&self, id: EndpointId, name: &str) -> String {
        let mut unique = name.to_string();
        let mut n = 2;
        while self.friends.iter().any(|f| f.id != id && f.name == unique) {
            unique = format!("{name}-{n}");
            n += 1;
        }
        unique
    }

    pub fn rename_friend(&mut self, id: EndpointId, name: &str) {
        let name = self.unique_name(id, &clean_name(name));
        if let Some(f) = self.friends.iter_mut().find(|f| f.id == id) {
            f.name = name;
        }
    }

    // ---- relay ----

    /// Relay, которыми пользуемся сейчас.
    pub fn active_relays(&self) -> Vec<Relay> {
        let active = self.relays.iter().filter(|r| r.retired.is_none());
        active.map(|r| r.relay.clone()).collect()
    }

    /// Убранные, которые ещё нужны, чтобы дозвониться до друзей.
    pub fn retired_relays(&self) -> Vec<Relay> {
        let retired = self.relays.iter().filter(|r| r.retired.is_some());
        retired.map(|r| r.relay.clone()).collect()
    }

    /// Добавляет relay по воле пользователя. `true`: такого ещё не было.
    pub fn add_relay(&mut self, relay: Relay, from: Option<EndpointId>, mine: bool) -> bool {
        self.refused.remove(relay.url.as_str());
        if let Some(r) = self.relays.iter_mut().find(|r| r.relay == relay) {
            r.mine |= mine;
            return r.retired.take().is_some();
        }
        // Приглашение не должно подменять токен нашего собственного сервера.
        let taken = |r: &KnownRelay| r.relay.url == relay.url && r.mine && r.retired.is_none();
        if from.is_some() && self.relays.iter().any(taken) {
            return false;
        }
        self.relays.retain(|r| r.relay.url != relay.url);
        self.relays.push(KnownRelay {
            relay,
            from,
            mine,
            retired: None,
        });
        self.relays_moved();
        true
    }

    /// Набор relay стал другим: теперь точно известно, что друзья о нём ещё не знают.
    fn relays_moved(&mut self) {
        for f in self.friends.iter_mut().filter(|f| f.told.is_empty()) {
            f.told = OUTDATED.into();
        }
    }

    /// Знает ли друг о наших нынешних relay. Про старых друзей без сведений считаем, что знает.
    pub fn knows_relays(&self, friend: &Friend) -> bool {
        friend.told.is_empty() || friend.told == self.relays_mark()
    }

    /// Убирает relay. Свой остаётся запасным путём, пока о замене не узнают все друзья.
    pub fn remove_relay(&mut self, host: &str, now: u64) {
        let fits = |r: &KnownRelay| r.relay.host() == host && r.retired.is_none();
        // У друзей он ещё есть, и кто-то из них мог бы предложить его обратно.
        for r in self.relays.iter().filter(|r| fits(r)) {
            self.refused.insert(r.relay.url.to_string());
        }
        self.relays.retain(|r| !fits(r) || r.from.is_none());
        for r in self.relays.iter_mut().filter(|r| fits(r)) {
            r.retired = Some(now);
        }
        self.relays_moved();
        self.forget_retired(now);
    }

    /// Убирает запасные relay, когда они уже никому не нужны.
    pub fn forget_retired(&mut self, now: u64) -> bool {
        let mark = self.relays_mark();
        let waiting = |f: &Friend| f.loader.is_none() && f.pending.is_none() && f.told != mark;
        let needed = self.friends.iter().any(waiting);
        let before = self.relays.len();
        self.relays.retain(|r| {
            let fresh = |at: u64| needed && now < at + KEEP_RETIRED;
            r.retired.is_none_or(fresh)
        });
        self.relays.len() != before
    }

    /// Отпечаток нынешнего набора relay: по нему видно, знает ли о нём друг.
    pub fn relays_mark(&self) -> String {
        let mut all: Vec<_> = self.active_relays().iter().map(Relay::to_bytes).collect();
        all.sort();
        blake3::hash(&all.concat()).to_hex()[..16].to_string()
    }

    pub fn relays_in_use(&self) -> BTreeSet<String> {
        let active = self.active_relays();
        active.iter().map(|r| r.url.to_string()).collect()
    }

    /// Наши relay и те чужие, которые у друга уже есть: так до него дойдёт новый токен.
    pub fn card_for(&self, friend: &Friend) -> RelayCard {
        let loader_on = |host: &str| {
            let mut loaders = self.friends.iter().filter_map(|f| f.loader.as_ref());
            loaders.any(|l| l.from.is_none() && l.host == host)
        };
        let active = self.relays.iter().filter(|r| r.retired.is_none());
        let share = active
            .filter(|r| r.from != Some(friend.id))
            .filter(|r| r.from.is_none() || friend.relays.contains(r.relay.url.as_str()))
            .take(MAX_INVITE_RELAYS)
            .map(|r| SharedRelay {
                relay: r.relay.clone(),
                mine: r.from.is_none() && (r.mine || loader_on(&r.relay.host())),
            });
        RelayCard {
            share: share.collect(),
            using: self.relays_in_use(),
        }
    }

    /// Приводит relay, полученные от друга, к его рассказу.
    /// `denied`: нынешний токен relay не принимает, значит, верить ему незачем.
    pub fn take_card(&mut self, from: EndpointId, card: &RelayCard, denied: bool) -> RelayNews {
        let mut news = RelayNews::default();
        for SharedRelay { relay, mine } in card.share.iter().take(MAX_INVITE_RELAYS) {
            let room = self.relays.len() < MAX_RELAYS;
            let url = relay.url.to_string();
            // Чужой рассказ проверяем так же строго, как код.
            let Ok(relay) = Relay::from_bytes(&relay.to_bytes()) else {
                continue;
            };
            let open = relay.url.scheme() != "https" && !cfg!(debug_assertions);
            if open || self.refused.contains(&url) {
                continue;
            }
            match self.relays.iter_mut().find(|r| r.relay.url == relay.url) {
                None if room => {
                    news.added.push(relay.host());
                    news.changed = true;
                    self.relays.push(KnownRelay {
                        relay,
                        from: Some(from),
                        mine: false,
                        retired: None,
                    });
                }
                None => {}
                Some(r) if r.relay == relay => {
                    // Раньше программа не запоминала, чей это сервер.
                    if *mine && !r.mine && r.from.is_none() {
                        r.from = Some(from);
                    }
                }
                Some(r) if r.from == Some(from) || (denied && !r.mine) => {
                    (r.relay, r.from) = (relay, Some(from));
                    news.changed = true;
                }
                Some(_) => {}
            }
        }
        self.relays.retain(|r| {
            let gone = r.from == Some(from) && !card.using.contains(r.relay.url.as_str());
            if gone {
                news.removed.push(r.relay.host());
                news.changed = true;
            }
            !gone
        });
        news
    }

    /// Друг выслушал рассказ о наборе `mark` и ответил, чем пользуется сам.
    pub fn told(&mut self, id: EndpointId, mark: &str, using: BTreeSet<String>, now: u64) -> bool {
        let Some(f) = self.friends.iter_mut().find(|f| f.id == id) else {
            return false;
        };
        let changed = f.told != mark || f.relays != using;
        (f.told, f.relays) = (mark.into(), using);
        self.forget_retired(now) || changed
    }

    // ---- приглашения ----

    /// Принимает приглашение: запоминает друга и его relay. `true`: появился новый relay.
    pub fn join(&mut self, code: InviteCode, me: EndpointId, name: &str, now: u64) -> Result<bool> {
        ensure!(code.id != me, t!("это ваше собственное приглашение"));
        ensure!(
            code.expires > now,
            t!("приглашение просрочено, попросите новое")
        );
        let known = self.friend(code.id).is_some_and(|f| f.pending.is_none());
        ensure!(!known, t!("этот друг уже добавлен"));
        self.add_friend(code.id, name, Some(code.secret))?;
        let mut added = false;
        for relay in code.relays {
            added |= self.add_relay(relay, Some(code.id), false);
        }
        Ok(added)
    }

    /// Удаляет друга по имени или по полному ключу.
    pub fn remove_friend(&mut self, who: &str) -> Option<Friend> {
        let i = self
            .friends
            .iter()
            .position(|f| f.name == who || f.id.to_string() == who)?;
        let gone = self.friends.remove(i);
        // Вместе с другом уходят его права на наши серверы и его серверы у нас.
        self.friends
            .retain(|f| !matches!(&f.loader, Some(l) if l.from == Some(gone.id)));
        for own in self.friends.iter_mut().filter_map(|f| f.loader.as_mut()) {
            own.allowed.remove(&gone.id);
        }
        Some(gone)
    }

    /// `loader`: сразу разрешить другу качать через наши серверы.
    pub fn create_invite(
        &mut self,
        me: EndpointId,
        ttl_secs: u64,
        now: u64,
        loader: bool,
    ) -> Result<String> {
        let mut secret = InviteSecret::default();
        getrandom::fill(&mut secret)
            .map_err(|e| anyhow::anyhow!(t!("нет случайных чисел: {e}", e)))?;
        let expires = now + ttl_secs;
        self.invites.retain(|i| i.expires > now);
        self.invites.push(Invite {
            secret_hash: hash_secret(&secret),
            expires,
            loader,
        });
        Ok(InviteCode {
            id: me,
            secret,
            expires,
            // Без токена друг не сможет связаться с тем, кто сидит на своём relay.
            relays: self
                .active_relays()
                .into_iter()
                .take(MAX_INVITE_RELAYS)
                .collect(),
        }
        .encode())
    }

    /// Гасит приглашение. Второй раз тот же секрет не сработает.
    /// Возвращает, можно ли гостю сразу качать через наши серверы. `None`: приглашение не действует.
    pub fn redeem_invite(&mut self, secret: &InviteSecret, now: u64) -> Option<bool> {
        self.invites.retain(|i| i.expires > now);
        let hash = hash_secret(secret);
        let i = self.invites.iter().position(|i| i.secret_hash == hash)?;
        Some(self.invites.remove(i).loader)
    }

    /// Пускает друга ко всем нашим серверам, которые качают раздачи.
    pub fn allow_loaders(&mut self, friend: EndpointId) {
        for own in self.friends.iter_mut().filter_map(|f| f.loader.as_mut()) {
            if own.from.is_none() {
                own.allowed.insert(friend);
            }
        }
    }
}

fn hash_secret(secret: &InviteSecret) -> String {
    blake3::hash(secret).to_hex().to_string()
}

/// Имя приходит от другого человека и печатается в консоль, поэтому управляющие символы убираем.
pub fn clean_name(name: &str) -> String {
    let s: String = name
        .chars()
        .filter(|c| c.is_alphanumeric() || " -_.".contains(*c))
        .take(MAX_NAME_CHARS)
        .collect();
    let s = s.trim();
    if s.is_empty() {
        DEFAULT_NAME.to_string()
    } else {
        s.into()
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub struct InviteCode {
    pub id: EndpointId,
    pub secret: InviteSecret,
    pub expires: u64,
    pub relays: Vec<Relay>,
}

impl InviteCode {
    pub fn is_code(text: &str) -> bool {
        text.to_ascii_uppercase().contains(INVITE_PREFIX)
    }

    pub fn encode(&self) -> String {
        let mut b = Vec::with_capacity(INVITE_HEAD);
        b.extend_from_slice(self.id.as_bytes());
        b.extend_from_slice(&self.secret);
        b.extend_from_slice(&self.expires.to_le_bytes());
        for relay in self.relays.iter().map(Relay::to_bytes) {
            // Имя домена не длиннее 253 байт, но длина занимает два байта, чтобы не проверять сумму с токеном.
            b.extend_from_slice(&(relay.len() as u16).to_le_bytes());
            b.extend_from_slice(&relay);
        }
        seal(INVITE_PREFIX, &b)
    }

    pub fn decode(code: &str) -> Result<Self> {
        let b = unseal(INVITE_PREFIX, code)?;
        let (head, mut rest) = b
            .split_at_checked(INVITE_HEAD)
            .context(t!("код скопирован не полностью"))?;
        let mut relays = vec![];
        while let Some((len, tail)) = rest.split_first_chunk::<2>() {
            let (relay, tail) = tail
                .split_at_checked(u16::from_le_bytes(*len) as usize)
                .context(t!("код повреждён"))?;
            relays.push(Relay::from_bytes(relay)?);
            rest = tail;
        }
        ensure!(relays.len() <= MAX_INVITE_RELAYS, t!("код повреждён"));
        Ok(Self {
            id: EndpointId::from_bytes(head[..32].try_into()?)
                .ok()
                .context(t!("неверный ключ в коде"))?,
            secret: head[32..32 + INVITE_SECRET_LEN].try_into()?,
            expires: u64::from_le_bytes(head[32 + INVITE_SECRET_LEN..].try_into()?),
            relays,
        })
    }
}

/// Доступ к папке данных. Команды и работающая программа делят её через файловую блокировку.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn open(dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&dir)
            .with_context(|| t!("не создать папку {path}", path = dir.display()))?;
        Ok(Self { dir })
    }

    fn lock(&self) -> Result<File> {
        let f = self.open_lock("state.lock")?;
        f.lock()?;
        Ok(f)
    }

    fn open_lock(&self, name: &str) -> Result<File> {
        Ok(OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(self.dir.join(name))?)
    }

    /// Не даёт запустить две копии с одним ключом.
    pub fn lock_run(&self) -> Result<File> {
        let f = self.open_lock("run.lock")?;
        if f.try_lock().is_err() {
            bail!(t!("программа уже запущена с этой папкой данных"));
        }
        Ok(f)
    }

    pub fn secret_key(&self) -> Result<SecretKey> {
        let _lock = self.lock()?;
        let path = self.dir.join("device.key");
        if path.exists() {
            let bytes: [u8; 32] = fs::read(&path)?
                .try_into()
                .ok()
                .with_context(|| t!("файл ключа {path} повреждён", path = path.display()))?;
            return Ok(SecretKey::from_bytes(&bytes));
        }
        let key = SecretKey::generate();
        self.write_atomic("device.key", &key.to_bytes())?;
        Ok(key)
    }

    pub fn load(&self) -> Result<State> {
        let _lock = self.lock()?;
        self.read_state()
    }

    pub fn update<T>(&self, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        let _lock = self.lock()?;
        let mut state = self.read_state()?;
        let out = f(&mut state)?;
        self.write_atomic("state.json", &serde_json::to_vec_pretty(&state)?)?;
        Ok(out)
    }

    fn read_state(&self) -> Result<State> {
        let path = self.dir.join("state.json");
        match fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b)
                .with_context(|| t!("файл {path} повреждён", path = path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn read_file(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let _lock = self.lock()?;
        match fs::read(self.dir.join(name)) {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn write_file(&self, name: &str, data: &[u8]) -> Result<()> {
        let _lock = self.lock()?;
        self.write_atomic(name, data)
    }

    fn write_atomic(&self, name: &str, data: &[u8]) -> Result<()> {
        let tmp = self.dir.join(format!("{name}.tmp"));
        let mut opts = OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        fs::rename(tmp, self.dir.join(name))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_works_once() {
        let mut s = State::default();
        let me = SecretKey::generate().public();
        let code = InviteCode::decode(&s.create_invite(me, 60, 1000, false).unwrap()).unwrap();
        assert_eq!(code.id, me);
        assert_eq!(s.redeem_invite(&[0; INVITE_SECRET_LEN], 1001), None);
        assert_eq!(s.redeem_invite(&code.secret, 1001), Some(false));
        assert_eq!(s.redeem_invite(&code.secret, 1001), None);
    }

    #[test]
    fn invite_expires() {
        let mut s = State::default();
        let code = s
            .create_invite(SecretKey::generate().public(), 60, 1000, false)
            .unwrap();
        let secret = InviteCode::decode(&code).unwrap().secret;
        assert_eq!(s.redeem_invite(&secret, 1060), None);
    }

    #[test]
    fn damaged_code_is_rejected() {
        let code = State::default()
            .create_invite(SecretKey::generate().public(), 60, 0, false)
            .unwrap();
        assert!(InviteCode::decode(&code[..code.len() - 8]).is_err());
        let swapped = if code.as_bytes()[10] == b'A' {
            "B"
        } else {
            "A"
        };
        let mut bad = code.clone();
        bad.replace_range(10..11, swapped);
        assert!(InviteCode::decode(&bad).is_err());
        assert!(InviteCode::decode("привет").is_err());
        assert!(InviteCode::decode(&code.to_lowercase()).is_ok());
    }

    fn relay(host: &str) -> Relay {
        Relay::create(host).unwrap()
    }

    /// Рассказ о relay, как он дойдёт до друга.
    fn card(from: &State, to: EndpointId) -> RelayCard {
        let card = from.card_for(from.friend(to).unwrap());
        serde_json::from_slice(&serde_json::to_vec(&card).unwrap()).unwrap()
    }

    #[test]
    fn friends_follow_our_relays_but_do_not_pass_them_on() {
        let [me, alex, kate] = people();
        let (old, new) = (relay("old.example.org"), relay("new.example.org"));
        let [mut mine, mut his, mut hers] = std::array::from_fn(|_| State::default());
        mine.add_friend(alex, "Alex", None).unwrap();
        his.add_friend(me, "Me", None).unwrap();
        his.add_friend(kate, "Kate", None).unwrap();
        hers.add_friend(alex, "Alex", None).unwrap();

        assert!(mine.add_relay(old.clone(), None, true));
        let news = his.take_card(me, &card(&mine, alex), false);
        assert_eq!((news.added, news.changed), (vec![old.host()], true));
        assert!(!his.take_card(me, &card(&mine, alex), false).changed);
        // Чужой сервер друг своим друзьям сам не раздаёт, но и не скрывает, что сидит на нём.
        assert_eq!(
            hers.take_card(alex, &card(&his, kate), false),
            RelayNews::default()
        );
        // А если другу его уже дали приглашением, до него дойдёт и новый токен.
        hers.add_relay(old.clone(), Some(alex), false);
        his.told(kate, "", hers.relays_in_use(), 1);
        let fresh = Relay {
            token: relay("x.example.org").token,
            ..old.clone()
        };
        mine.add_relay(fresh.clone(), None, true);
        assert!(his.take_card(me, &card(&mine, alex), false).changed);
        assert!(hers.take_card(alex, &card(&his, kate), false).changed);
        assert_eq!(
            (his.active_relays(), hers.active_relays()),
            (vec![fresh.clone()], vec![fresh])
        );

        // Сменили сервер: старый у друга пропадает, новый появляется.
        mine.add_relay(new.clone(), None, true);
        mine.remove_relay(&old.host(), 1);
        let news = his.take_card(me, &card(&mine, alex), false);
        assert_eq!(
            (news.added, news.removed),
            (vec![new.host()], vec![old.host()])
        );
        assert!(hers.take_card(alex, &card(&his, kate), false).changed);
        assert!(hers.active_relays().is_empty());

        // Убрал его сам: больше не навязываем, пока не добавит руками.
        his.remove_relay(&new.host(), 1);
        assert!(!his.take_card(me, &card(&mine, alex), false).changed);
        assert!(his.active_relays().is_empty());
        his.add_relay(new.clone(), None, false);
        assert_eq!(his.active_relays(), [new]);
    }

    #[test]
    fn friend_cannot_replace_our_own_relay() {
        let [me, alex] = people();
        let mine = relay("a.example.org");
        let theirs = Relay {
            token: relay("b.example.org").token,
            ..mine.clone()
        };
        let [mut s, mut his] = std::array::from_fn(|_| State::default());
        his.add_friend(me, "Me", None).unwrap();
        his.add_relay(theirs.clone(), None, true);
        s.add_relay(mine.clone(), None, true);
        for denied in [false, true] {
            assert!(!s.take_card(alex, &card(&his, me), denied).changed);
        }
        assert!(!s.add_relay(theirs.clone(), Some(alex), false));
        assert_eq!(s.active_relays(), std::slice::from_ref(&mine));

        let old_version = |relay: &Relay| State {
            relays: serde_json::from_value(serde_json::json!([relay])).unwrap(),
            ..Default::default()
        };
        // Прежние версии не помнили, чей это сервер. Токен меняем, только если старый не подходит.
        let mut s = old_version(&mine);
        assert!(!s.take_card(alex, &card(&his, me), false).changed);
        assert!(s.take_card(alex, &card(&his, me), true).changed);
        assert_eq!(
            (s.relays[0].from, s.active_relays()),
            (Some(alex), vec![theirs.clone()])
        );
        let mut s = old_version(&theirs);
        assert!(!s.take_card(alex, &card(&his, me), false).changed);
        assert_eq!(s.relays[0].from, Some(alex));
    }

    #[test]
    fn removed_relay_waits_for_friends() {
        let [alex, kate] = people();
        let (old, new) = (relay("old.example.org"), relay("new.example.org"));
        let mut s = State::default();
        s.add_relay(old.clone(), None, true);
        s.add_friend(alex, "Alex", None).unwrap();
        s.add_friend(kate, "Kate", None).unwrap();
        s.add_relay(new.clone(), None, true);
        s.remove_relay(&old.host(), 1000);
        assert_eq!(
            (s.active_relays(), s.retired_relays()),
            (vec![new.clone()], vec![old.clone()])
        );
        // В приглашение и в рассказ убранный сервер не попадает.
        assert_eq!(s.relays_in_use(), BTreeSet::from([new.url.to_string()]));
        let mark = s.relays_mark();
        assert!(!s.knows_relays(s.friend(alex).unwrap()));
        assert!(s.told(alex, &mark, s.relays_in_use(), 1001));
        assert!(
            !s.told(alex, &mark, s.relays_in_use(), 1001),
            "записывать нечего"
        );
        assert_eq!(s.retired_relays().len(), 1, "Kate ещё не знает");
        let knows = |id| s.knows_relays(s.friend(id).unwrap());
        assert_eq!((knows(alex), knows(kate)), (true, false));
        let mut late = s.clone();
        assert!(s.told(kate, &mark, BTreeSet::new(), 1002));
        assert!(s.retired_relays().is_empty());
        assert!(late.forget_retired(1000 + KEEP_RETIRED));

        // Без друзей ждать некого.
        let mut alone = State::default();
        alone.add_relay(old.clone(), None, true);
        alone.remove_relay(&old.host(), 1);
        assert!(alone.relays.is_empty());
    }

    #[test]
    fn invite_can_open_our_loaders() {
        let [me, server, theirs, alex, kate] = people();
        let mut s = State::default();
        s.add_own_loader(server, "a.org").unwrap();
        s.take_offers(
            kate,
            me,
            &[Offer {
                id: theirs,
                host: "b.org".into(),
            }],
        )
        .unwrap();
        let code = s.create_invite(me, 60, 1000, true).unwrap();
        let secret = InviteCode::decode(&code).unwrap().secret;
        assert_eq!(s.redeem_invite(&secret, 1001), Some(true));
        s.add_friend(alex, "Alex", None).unwrap();
        s.allow_loaders(alex);
        assert_eq!(s.wanted_members(server).unwrap()[0].id, alex);
        assert!(
            s.friend(theirs)
                .unwrap()
                .loader
                .as_ref()
                .unwrap()
                .allowed
                .is_empty()
        );
    }

    #[test]
    fn invite_carries_relay_and_is_found_in_message() {
        let relay = Relay::create("myrelay.duckdns.org").unwrap();
        let mut host = State::default();
        host.add_relay(relay.clone(), None, true);
        let (me, friend) = (
            SecretKey::generate().public(),
            SecretKey::generate().public(),
        );
        let code = host.create_invite(me, 60, 1000, false).unwrap();
        let text = format!("Привет! Вот код:\n{code}\nПока");

        let mut guest = State::default();
        let mut join = |id, now| guest.join(InviteCode::decode(&text).unwrap(), id, "Друг", now);
        assert!(join(me, 1001).is_err(), "своё приглашение");
        assert!(join(friend, 1060).is_err(), "просрочено");
        assert!(join(friend, 1001).unwrap(), "relay новый");
        assert!(!join(friend, 1001).unwrap(), "relay уже есть");
        assert_eq!(guest.active_relays(), [relay]);
        assert_eq!(guest.relays[0].from, Some(me));
        guest.friends[0].pending = None;
        assert!(
            guest
                .join(InviteCode::decode(&text).unwrap(), friend, "x", 1001)
                .is_err()
        );
    }

    fn people<const N: usize>() -> [EndpointId; N] {
        std::array::from_fn(|_| SecretKey::generate().public())
    }

    #[test]
    fn only_new_torrents_follow_the_mode() {
        let set = |all: &[&str]| all.iter().map(|h| h.to_string()).collect::<BTreeSet<_>>();
        let mut s = State::default();
        let old = set(&["a", "b"]);
        s.choose("b", false);
        assert_eq!(s.pick(&old), set(&["a"]));
        s.set_only_chosen(true, &old);
        assert_eq!(s.pick(&set(&["a", "b", "new"])), set(&["a"]));
        s.choose("new", true);
        s.set_only_chosen(false, &set(&["a", "b", "new"]));
        let all = set(&["a", "b", "new", "newer"]);
        assert_eq!(s.pick(&all), set(&["a", "new", "newer"]));
    }

    #[test]
    fn owner_decides_who_uses_the_loader() {
        let [server, alex, kate, stranger] = people();
        let mut s = State::default();
        s.add_friend(alex, "Alex", None).unwrap();
        s.add_friend(kate, "Kate", None).unwrap();
        s.add_own_loader(server, "my.example.org").unwrap();
        // Пока владелец не разрешил, качать не может никто.
        assert!(s.wanted_members(server).unwrap().is_empty());
        assert!(s.offers_for(alex).is_empty());

        s.set_access(server, alex, true).unwrap();
        assert!(s.set_access(server, stranger, true).is_err());
        assert!(s.set_access(server, server, true).is_err());
        assert!(s.set_access(kate, alex, true).is_err());
        assert_eq!(s.offers_for(alex)[0].id, server);
        assert!(s.offers_for(kate).is_empty());

        // Переустановка меняет ключ сервера, но не права.
        let [again] = people();
        s.add_own_loader(again, "my.example.org").unwrap();
        assert!(s.friend(server).is_none());
        assert_eq!(s.wanted_members(again).unwrap()[0].id, alex);

        // Удалённый друг теряет и право качать.
        s.remove_friend("Alex");
        assert!(s.wanted_members(again).unwrap().is_empty());
    }

    #[test]
    fn friend_gets_and_loses_servers() {
        let [me, alex, kate, server] = people();
        let mut s = State::default();
        s.add_friend(alex, "Alex", None).unwrap();
        s.add_friend(kate, "Kate", None).unwrap();
        let offer = |id| Offer {
            id,
            host: "a.org".into(),
        };
        // Нельзя подменить людей из списка и нас самих.
        let news = s.take_offers(alex, me, &[offer(server), offer(kate), offer(me)]);
        assert_eq!(news.unwrap(), (vec!["a.org".to_string()], vec![]));
        assert!(s.friend(kate).unwrap().loader.is_none());
        // Сервер друга не наш: права на нём мы не раздаём и дальше его не предлагаем.
        assert!(s.wanted_members(server).is_none());
        assert!(s.set_access(server, kate, true).is_err());
        assert!(s.offers_for(kate).is_empty());

        assert_eq!(s.take_offers(kate, me, &[]).unwrap(), (vec![], vec![]));
        assert!(
            s.friend(server).is_some(),
            "закрыть доступ может только тот, кто открыл"
        );
        s.take_offers(alex, me, &[]).unwrap();
        assert!(s.friend(server).is_none());

        s.take_offers(alex, me, &[offer(server)]).unwrap();
        s.remove_friend("Alex");
        assert!(s.friend(server).is_none());
    }

    #[test]
    fn names_are_cleaned_and_unique() {
        assert_eq!(clean_name("\x1b[31mAlex\n"), "31mAlex");
        assert_eq!(clean_name("\x07"), DEFAULT_NAME.0);
        let mut s = State::default();
        for _ in 0..2 {
            s.add_friend(SecretKey::generate().public(), "Alex", None)
                .unwrap();
        }
        assert_eq!(s.friends[1].name, "Alex-2");
        assert_ne!(s.friends[0].slot, s.friends[1].slot);
        assert!(s.remove_friend("Alex").is_some());
        assert_eq!(s.friends.len(), 1);
    }
}
