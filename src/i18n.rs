//! Языки программы. Ключ перевода: сам русский текст, переводы лежат в `lang/<код>.json`.
//! Сервер, скрипты и консоль всегда пишут по-русски, их ответы переводит `foreign`.

use std::{
    collections::HashMap,
    fmt::{self, Display, Write},
    sync::{
        LazyLock,
        atomic::{AtomicUsize, Ordering},
    },
};

pub type Texts = HashMap<String, String>;

/// Код, название на самом языке и переводы. Русский первый: это язык ключей.
const LANGS: [(&str, &str, &str); 2] = [
    ("ru", "Русский", "{}"),
    ("en", "English", include_str!("../lang/en.json")),
];

static TEXTS: LazyLock<[Texts; LANGS.len()]> =
    LazyLock::new(|| LANGS.map(|l| serde_json::from_str(l.2).expect("файл языка повреждён")));
static CURRENT: AtomicUsize = AtomicUsize::new(0);

fn index(code: &str) -> Option<usize> {
    LANGS.iter().position(|l| l.0 == code)
}

fn texts() -> &'static Texts {
    &TEXTS[CURRENT.load(Ordering::Relaxed)]
}

/// Текст с подстановками на текущем языке. Без подстановок переводится только при показе.
#[macro_export]
macro_rules! t {
    (@ $name:ident) => { $name };
    (@ $name:ident $value:expr) => { $value };
    ($text:literal) => { $crate::i18n::Text($text) };
    ($text:literal, $($name:ident $(= $value:expr)?),+ $(,)?) => {
        $crate::i18n::fill(
            $text,
            &[$((stringify!($name), &$crate::t!(@ $name $($value)?) as &dyn std::fmt::Display)),+],
        )
    };
}

#[derive(Debug, Clone, Copy)]
pub struct Text(pub &'static str);

impl Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(find(texts(), self.0))
    }
}

pub fn fill(key: &str, args: &[(&str, &dyn Display)]) -> String {
    render(find(texts(), key), args)
}

fn find<'a>(texts: &'a Texts, key: &'a str) -> &'a str {
    texts.get(key).map_or(key, |t| t)
}

/// Делит шаблон на куски «текст и имя подстановки после него».
fn pieces(template: &str) -> impl Iterator<Item = (&str, Option<&str>)> {
    template.split_inclusive('}').map(|p| {
        let named = p.strip_suffix('}').and_then(|p| p.rsplit_once('{'));
        named.map_or((p, None), |(text, name)| (text, Some(name)))
    })
}

fn render(template: &str, args: &[(&str, &dyn Display)]) -> String {
    let mut out = String::new();
    for (text, name) in pieces(template) {
        out += text;
        if let Some(name) = name {
            let value = args.iter().find(|a| a.0 == name);
            let _ = value.map_or(Ok(()), |(_, v)| write!(out, "{v}"));
        }
    }
    out
}

/// Переводит готовое сообщение сервера или скрипта. Незнакомое остаётся как есть.
pub fn foreign(text: &str) -> String {
    translate(texts(), text)
}

fn translate(texts: &Texts, text: &str) -> String {
    if texts.is_empty() || !is_russian(text) {
        return text.into();
    }
    if let Some(ready) = texts.get(text) {
        return ready.clone();
    }
    // Чем больше в шаблоне своего текста, тем точнее совпадение.
    let own = |key: &str| pieces(key).map(|(t, _)| t.len()).sum::<usize>();
    let found = texts
        .iter()
        .filter(|(key, _)| key.contains('{') && !key.contains('|'))
        .filter_map(|(key, ready)| {
            let args = capture(key, text)?.into_iter();
            let args: Vec<_> = args.map(|(n, v)| (n, translate(texts, v))).collect();
            let known = args.iter().all(|(_, v)| !is_russian(v));
            known.then_some((key, ready, args))
        })
        .max_by_key(|(key, ..)| (own(key), *key));
    if let Some((_, ready, args)) = found {
        let args: Vec<_> = args.iter().map(|(n, v)| (*n, v as &dyn Display)).collect();
        return render(ready, &args);
    }
    // Цепочка причин: «что не вышло: почему».
    match text.split_once(": ") {
        Some((what, why)) => format!("{}: {}", translate(texts, what), translate(texts, why)),
        None => text.into(),
    }
}

/// Значения подстановок, если текст получен из этого шаблона.
fn capture<'a>(template: &'a str, text: &'a str) -> Option<Vec<(&'a str, &'a str)>> {
    let mut args = vec![];
    let mut rest = text;
    let mut open = None;
    let mut all = pieces(template).peekable();
    while let Some((own, name)) = all.next() {
        if let Some(open) = open.take() {
            let last = name.is_none() && all.peek().is_none();
            let (value, after) = if last {
                (rest.strip_suffix(own)?, "")
            } else {
                rest.split_once(own)?
            };
            args.push((open, value));
            rest = after;
        } else {
            rest = rest.strip_prefix(own)?;
        }
        open = name;
    }
    match open {
        Some(open) => args.push((open, rest)),
        None if !rest.is_empty() => return None,
        None => {}
    }
    args.iter().all(|(_, v)| !v.is_empty()).then_some(args)
}

fn is_russian(text: &str) -> bool {
    text.chars().any(|c| ('\u{400}'..='\u{4ff}').contains(&c))
}

/// Перевод на каждый язык: по нему узнаём имена, которые программа дала сама.
pub fn in_all(text: Text) -> impl Iterator<Item = &'static str> {
    TEXTS.iter().map(move |t| find(t, text.0))
}

/// Код текущего языка.
pub fn current() -> &'static str {
    LANGS[CURRENT.load(Ordering::Relaxed)].0
}

/// Незнакомый код не меняет ничего.
pub fn set(code: &str) -> bool {
    let found = index(code);
    if let Some(i) = found {
        CURRENT.store(i, Ordering::Relaxed);
    }
    found.is_some()
}

/// Всё, что нужно окну: код языка, список языков и переводы.
pub fn for_window() -> (
    &'static str,
    Vec<(&'static str, &'static str)>,
    &'static Texts,
) {
    let all = LANGS.iter().map(|l| (l.0, l.1)).collect();
    (current(), all, texts())
}

/// Первый знакомый язык из настроек Windows, иначе английский.
pub fn of_system() -> &'static str {
    pick(&system_languages())
}

fn pick(wanted: &[String]) -> &'static str {
    let known = |l: &String| index(l.split(['-', '_']).next()?.to_ascii_lowercase().as_str());
    LANGS[wanted.iter().find_map(known).unwrap_or(1)].0
}

#[cfg(windows)]
fn system_languages() -> Vec<String> {
    let intl = windows_registry::CURRENT_USER.open("Control Panel\\International");
    let Ok(intl) = intl else { return vec![] };
    let profile = intl.open("User Profile");
    let mut all = profile
        .and_then(|p| p.get_multi_string("Languages"))
        .unwrap_or_default();
    all.extend(intl.get_string("LocaleName"));
    all
}

#[cfg(not(windows))]
fn system_languages() -> Vec<String> {
    std::env::var("LANG").into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeSet, fs, path::Path};

    /// Русские тексты, которые намеренно не переводятся.
    const PLAIN: [&str; 4] = ["Русский", "ОШИБКА: ", "Владелец", "нет значка"];

    fn read(path: &str) -> String {
        let text = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(path)).unwrap();
        text.replace('\r', "")
    }

    fn list(dir: &str) -> Vec<String> {
        let files = fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join(dir)).unwrap();
        let names = files.map(|f| f.unwrap().file_name().into_string().unwrap());
        names.map(|f| format!("{dir}/{f}")).collect()
    }

    /// Русские строки из кода Rust или JS и то, что стоит перед каждой.
    fn literals(code: &str) -> Vec<(String, String)> {
        let mut found = vec![];
        let mut plain = String::new();
        let mut rest = code;
        while let Some(c) = rest.chars().next() {
            let mut skip = c.len_utf8();
            let is_char = |r: &str| r[1..].starts_with('\\') || r.chars().nth(2) == Some('\'');
            if rest.starts_with("//") {
                skip = rest.find('\n').unwrap_or(rest.len());
            } else if rest.starts_with("/*") {
                skip = rest.find("*/").unwrap() + 2;
            } else if c == '\'' && is_char(rest) {
                skip = 2 + rest[2..].find('\'').unwrap() + 1;
            } else if c == '"' && (plain.ends_with(" r") || plain.ends_with("(r")) {
                // Необработанная строка: `\` в ней обычный символ. Русских среди них нет.
                skip = 2 + rest[1..].find('"').unwrap();
            } else if c == '"' {
                let mut text = String::new();
                let mut chars = rest[1..].char_indices().peekable();
                while let Some((i, c)) = chars.next() {
                    match c {
                        '"' => {
                            skip = i + 2;
                            break;
                        }
                        '\\' => match chars.next().unwrap().1 {
                            'n' => text.push('\n'),
                            '\n' => while chars.next_if(|c| c.1.is_whitespace()).is_some() {},
                            other => text.push(other),
                        },
                        c => text.push(c),
                    }
                }
                if is_russian(&text) {
                    found.push((plain.trim_end().to_string(), text));
                }
                plain.push('"');
            } else {
                plain.push(c);
            }
            rest = &rest[skip..];
        }
        assert!(!is_russian(&plain), "русский текст вне строк в кавычках");
        found
    }

    fn from_html(html: &str) -> Vec<String> {
        let mut found = vec![];
        for part in html.split('<').skip(1) {
            let (tag, text) = part.split_once('>').unwrap();
            found.push(text.trim().to_string());
            found.extend(tag.split('"').map(String::from));
        }
        found.retain(|t| is_russian(t));
        found
    }

    /// Сообщения, которые приходят с сервера: вместо переменных подставлено число.
    fn from_scripts() -> Vec<String> {
        let mut found = vec![];
        for file in list("src").iter().filter(|f| !f.ends_with(".rs")) {
            for line in read(file).lines().filter(|l| !l.contains("ОШИБКА")) {
                for start in ["fail \"", "echo \"", "ValueError(\"", "error = \""] {
                    let Some((_, text)) = line.split_once(start) else {
                        continue;
                    };
                    let text = &text[..text.rfind('"').unwrap()];
                    let text = text.replace("$(uname -m)", "42");
                    let mut out = String::new();
                    for (i, part) in text.split('$').enumerate() {
                        let name = |c: char| c.is_ascii_uppercase() || c == '_' || c == '0';
                        out += if i > 0 { "42" } else { "" };
                        out += if i > 0 {
                            part.trim_start_matches(name)
                        } else {
                            part
                        };
                    }
                    found.extend(is_russian(&out).then_some(out));
                }
            }
        }
        assert!(found.len() > 20);
        found
    }

    fn from_code() -> BTreeSet<String> {
        let mut found: BTreeSet<_> = from_html(&read("app/ui/index.html")).into_iter().collect();
        found.extend(literals(&read("app/ui/app.js")).into_iter().map(|l| l.1));
        for file in [list("src"), list("app/src")].concat() {
            if !file.ends_with(".rs") || file == "src/main.rs" {
                continue;
            }
            let code = read(&file);
            let code = code.split("#[cfg(test)]\nmod tests").next().unwrap();
            for (before, text) in literals(code) {
                let internal = before.ends_with("expect(") || before.ends_with("unreachable!(");
                if internal || PLAIN.contains(&&*text) {
                    continue;
                }
                let wrapped = before.strip_suffix("t!(");
                let wrapped = wrapped.is_some_and(|b| !b.ends_with(char::is_alphanumeric));
                assert!(wrapped, "{file}: не обёрнуто в t!: {text}");
                found.insert(text);
            }
        }
        found
    }

    fn names(form: &str) -> BTreeSet<&str> {
        pieces(form).filter_map(|p| p.1).collect()
    }

    #[test]
    fn everything_is_translated() {
        let (code, scripts) = (from_code(), from_scripts());
        for (lang, texts) in LANGS.iter().zip(&*TEXTS).skip(1) {
            let missing: Vec<_> = code.iter().filter(|k| !texts.contains_key(*k)).collect();
            assert!(missing.is_empty(), "{}: нет перевода: {missing:#?}", lang.0);
            for text in &scripts {
                let ready = translate(texts, text);
                assert!(!is_russian(&ready), "{}: нет перевода: {text}", lang.0);
            }
            let extra = |key: &&String| {
                let used = |s: &String| s == *key || capture(key, s).is_some();
                !code.contains(*key) && !scripts.iter().any(used)
            };
            let extra: Vec<_> = texts.keys().filter(extra).collect();
            assert!(extra.is_empty(), "{}: лишний перевод: {extra:#?}", lang.0);
            for (key, ready) in texts {
                let wanted = names(key.split('|').next().unwrap());
                for form in ready.split('|') {
                    assert_eq!(names(form), wanted, "{}: подстановки: {key}", lang.0);
                }
            }
        }
    }

    #[test]
    fn server_messages_are_translated() {
        let en = &TEXTS[1];
        let say = |text| translate(en, text);
        assert_eq!(
            say("порт 443 занят"),
            "порт 443 занят",
            "незнакомое не трогаем"
        );
        assert_eq!(say("disk full"), "disk full");
        for (ru, en) in [
            ("доступ закрыт", "access denied"),
            (
                "на сервере не хватает места: нужно 5.0 ГБ, свободно 1.2 ГБ",
                "not enough space on the server: 5.0 GB needed, 1.2 GB free",
            ),
            (
                "загрузчик не работает: нет ответа",
                "the downloader is not working: no answer",
            ),
            (
                "загрузчик не работает: timed out",
                "the downloader is not working: timed out",
            ),
            (
                "порт 26910 занят другой программой",
                "port 26910 is used by another program",
            ),
        ] {
            assert_eq!(say(ru), en);
        }
        assert_eq!(translate(&TEXTS[0], "доступ закрыт"), "доступ закрыт");
    }

    #[test]
    fn fills_only_the_template() {
        let args: [(&str, &dyn Display); 2] = [("a", &"{b}"), ("b", &2)];
        assert_eq!(render("{a} и {b}.", &args), "{b} и 2.");
    }

    #[test]
    fn picks_first_known_language() {
        let pick = |all: &[&str]| pick(&all.iter().map(|l| l.to_string()).collect::<Vec<_>>());
        assert_eq!(pick(&["de-DE", "ru", "en-US"]), "ru");
        assert_eq!(pick(&["en-GB", "ru-RU"]), "en");
        assert_eq!(pick(&["ja"]), "en");
        assert_eq!(pick(&[]), "en");
    }
}
