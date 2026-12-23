//! Последние сообщения программы: в консоль и в отчёт, который пользователь может скопировать.

use std::{collections::VecDeque, io::Write, sync::Mutex};

const KEEP: usize = 300;
static LINES: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

pub fn line(text: String) {
    // У программы с окном консоли нет, ошибка записи здесь обычна.
    let _ = writeln!(std::io::stdout(), "{text}");
    let day = crate::state::now() % 86_400;
    let mut lines = LINES.lock().unwrap();
    if lines.len() == KEEP {
        lines.pop_front();
    }
    let (h, m, s) = (day / 3600, day / 60 % 60, day % 60);
    lines.push_back(format!("{h:02}:{m:02}:{s:02} {text}"));
}

/// Время в отчёте по UTC. Кодов, токенов и паролей в сообщениях не бывает.
pub fn report() -> String {
    let lines = LINES.lock().unwrap();
    let head = format!(
        "TorrentSpeedy {}, {}, {}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        crate::t!("время UTC")
    );
    lines.iter().fold(head, |r, l| r + l + "\n")
}

#[macro_export]
macro_rules! say {
    ($text:expr) => {
        $crate::log::line($text.to_string())
    };
}
