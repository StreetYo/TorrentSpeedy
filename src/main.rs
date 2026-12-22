use std::{net::IpAddr, path::PathBuf};

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};

use torrentspeedy::{
    client::{local_url, parse_hash},
    engine::{Engine, data_dir},
    relay::{self, NetOptions, Relay},
    state::{ClientConfig, Store},
};

/// Соединяет торрент-клиенты друзей, даже если оба за NAT.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Папка с ключом и списком друзей
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Показать ключ этого устройства
    Id,
    /// Указать торрент-клиент
    #[command(subcommand)]
    Client(ClientCommand),
    /// Создать одноразовое приглашение
    Invite {
        /// Сколько минут действует код
        #[arg(long, default_value_t = 15, value_parser = clap::value_parser!(u64).range(1..=1440))]
        minutes: u64,
    },
    /// Принять приглашение друга
    Join {
        code: String,
        /// Как называть друга у себя
        #[arg(long)]
        name: Option<String>,
    },
    /// Показать друзей
    Friends,
    /// Удалить друга по имени или ключу и сразу разорвать соединение
    Remove { friend: String },
    /// Свой сервер на случай, когда прямая связь не получается
    #[command(subcommand)]
    Relay(RelayCommand),
    /// Включить ускорение (Ctrl+C выключает)
    Run {
        /// Ваше имя, которое увидит друг
        #[arg(long)]
        name: Option<String>,
        /// Работать только через этот сетевой адрес компьютера, например мимо VPN
        #[arg(long)]
        bind: Option<IpAddr>,
        /// Не соединяться напрямую, для проверки relay
        #[arg(long, hide = true, conflicts_with = "bind")]
        relay_only: bool,
    },
}

#[derive(Subcommand)]
enum RelayCommand {
    /// Подготовить свой сервер: создаёт файл установки и код для друзей
    Create {
        /// Имя, которое указывает на сервер, например myrelay.duckdns.org
        #[arg(long)]
        host: String,
        /// Почта для Let's Encrypt, без неё сертификат не выдают
        #[arg(long)]
        email: String,
        /// Куда записать файл установки
        #[arg(long, default_value = "relay-setup.sh")]
        out: PathBuf,
    },
    /// Добавить сервер по коду от друга
    Add { code: String },
    /// Показать свои серверы
    List,
    /// Показать код сервера для друга
    Code { host: Option<String> },
    /// Удалить сервер
    Remove { host: String },
    /// Проверить связь и токен
    Check,
}

#[derive(Subcommand)]
enum ClientCommand {
    /// qBittorrent 5.0 или новее с включённым Web API
    Qbittorrent {
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        url: String,
        #[arg(long, default_value = "admin")]
        user: String,
    },
    /// µTorrent: порт и раздачи программа читает сама
    Utorrent,
    /// Другой клиент без API (Zona): порт раздачи и общие торренты вручную
    Manual {
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
        /// info_hash или magnet-ссылка, можно несколько раз. Приватные не указывайте
        #[arg(long = "hash", required = true)]
        hashes: Vec<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let store = Store::open(match cli.data_dir {
        Some(d) => d,
        None => data_dir()?,
    })?;
    let opts = match &cli.command {
        Command::Run {
            bind, relay_only, ..
        } => NetOptions {
            bind: *bind,
            relay_only: *relay_only,
        },
        _ => NetOptions::default(),
    };
    let engine = Engine::new(store.clone(), opts)?;

    match cli.command {
        Command::Id => println!("{}", engine.id()),
        Command::Client(cmd) => {
            let config = match cmd {
                ClientCommand::Utorrent => return engine.use_utorrent().await,
                ClientCommand::Qbittorrent { url, user } => ClientConfig::Qbittorrent {
                    url: local_url(&url)?.to_string(),
                    user,
                },
                ClientCommand::Manual { port, hashes } => ClientConfig::Manual {
                    port,
                    hashes: hashes
                        .iter()
                        .map(|h| parse_hash(h))
                        .collect::<Result<_>>()?,
                },
            };
            engine.set_client(config).await?;
            println!("Сохранено. Если программа запущена, перезапустите её.");
        }
        Command::Invite { minutes } => {
            let code = engine.invite(minutes)?;
            println!(
                "{code}\n\nКод одноразовый, действует {minutes} мин. Отправьте его только другу."
            );
            println!("Пока друг подключается, программа должна работать: torrentspeedy-cli run");
        }
        Command::Join { code, name } => {
            engine.join(&code, name.as_deref()).await?;
            println!("Добавлен. Соединение установит torrentspeedy-cli run");
        }
        Command::Friends => {
            let state = store.load()?;
            if state.friends.is_empty() {
                println!("Друзей пока нет.");
            }
            for f in state.friends {
                let note = if f.pending.is_some() {
                    "  (ждёт подтверждения)"
                } else {
                    ""
                };
                println!("{}  {}{note}", f.name, f.id);
            }
        }
        Command::Remove { friend } => {
            println!("Удалён: {}", engine.remove_friend(&friend)?);
        }
        Command::Relay(cmd) => relay_command(&store, cmd).await?,
        Command::Run { name, .. } => {
            if let Some(name) = name {
                engine.set_name(&name)?;
            }
            engine.start().await?;
            println!("Ctrl+C выключает.");
            tokio::signal::ctrl_c().await?;
            engine.stop().await;
        }
    }
    Ok(())
}

async fn relay_command(store: &Store, cmd: RelayCommand) -> Result<()> {
    let save = |relay: &Relay| {
        store.update(|s| {
            s.add_relay(relay.clone());
            Ok(())
        })
    };
    match cmd {
        RelayCommand::Create { host, email, out } => {
            // Повторный запуск сохраняет токен, чтобы коды у друзей не перестали работать.
            let mut relay = Relay::create(&host)?;
            if let Some(old) = store
                .load()?
                .relays
                .into_iter()
                .find(|r| r.url == relay.url)
            {
                relay = old;
            }
            std::fs::write(&out, relay.setup_script(&email)?)
                .with_context(|| format!("не записать {}", out.display()))?;
            save(&relay)?;
            println!("Файл установки: {}. В нём секретный токен.", out.display());
            println!("Скопируйте его на сервер и запустите: sudo bash relay-setup.sh");
            println!("Потом проверьте: torrentspeedy-cli relay check\n\nКод для друзей:");
            println!("{}", relay.encode());
        }
        RelayCommand::Add { code } => {
            let relay = Relay::decode(&code)?;
            save(&relay)?;
            println!(
                "Добавлен {}. Если программа запущена, перезапустите её.",
                relay.url
            );
        }
        RelayCommand::List => {
            let relays = store.load()?.relays;
            if relays.is_empty() {
                println!("Своих серверов нет, работают публичные.");
            }
            relays.iter().for_each(|r| println!("{}", r.url));
        }
        RelayCommand::Code { host } => {
            let relays = store.load()?.relays;
            let relay = relays
                .iter()
                .find(|r| host.as_ref().is_none_or(|h| r.host() == *h))
                .context("такого сервера нет")?;
            println!("{}", relay.encode());
        }
        RelayCommand::Remove { host } => {
            store.update(|s| {
                let before = s.relays.len();
                s.relays.retain(|r| r.host() != host);
                ensure!(s.relays.len() < before, "такого сервера нет");
                Ok(())
            })?;
            println!("Удалён. Если программа запущена, перезапустите её.");
        }
        RelayCommand::Check => {
            let relays = store.load()?.relays;
            ensure!(!relays.is_empty(), "своих серверов нет");
            let mut failed = false;
            for r in &relays {
                match relay::check(r).await {
                    Ok(()) => println!("{}: работает, токен подходит", r.url),
                    Err(e) => {
                        failed = true;
                        println!("{}: {e:#}", r.url);
                    }
                }
            }
            ensure!(!failed, "не все серверы работают");
        }
    }
    Ok(())
}
