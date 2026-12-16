use std::collections::HashMap;
use std::fmt::Display;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

use serde::Deserialize;

pub const LANGS: [&str; 18] = ["en", "ar", "bs", "de", "es", "fil", "fr", "id", "ja", "ko", "pl", "pt", "ru", "sv", "th", "tr", "vi", "zh"];

static CURRENT: AtomicU8 = AtomicU8::new(0);

#[derive(Deserialize)]
#[serde(untagged)]
enum Entry {
    Text(String),
    Plural(HashMap<String, String>),
}

type Catalog = HashMap<String, Entry>;

fn source(i: usize) -> &'static str {
    match LANGS[i] {
        "ar" => include_str!("../locales/ar.json"),
        "bs" => include_str!("../locales/bs.json"),
        "de" => include_str!("../locales/de.json"),
        "es" => include_str!("../locales/es.json"),
        "fil" => include_str!("../locales/fil.json"),
        "fr" => include_str!("../locales/fr.json"),
        "id" => include_str!("../locales/id.json"),
        "ja" => include_str!("../locales/ja.json"),
        "ko" => include_str!("../locales/ko.json"),
        "pl" => include_str!("../locales/pl.json"),
        "pt" => include_str!("../locales/pt.json"),
        "ru" => include_str!("../locales/ru.json"),
        "sv" => include_str!("../locales/sv.json"),
        "th" => include_str!("../locales/th.json"),
        "tr" => include_str!("../locales/tr.json"),
        "vi" => include_str!("../locales/vi.json"),
        "zh" => include_str!("../locales/zh.json"),
        _ => "{}",
    }
}

fn catalog(i: usize) -> &'static Catalog {
    static CATALOGS: [OnceLock<Catalog>; LANGS.len()] = [const { OnceLock::new() }; LANGS.len()];
    CATALOGS[i].get_or_init(|| {
        serde_json::from_str(source(i)).unwrap_or_else(|e| {
            log::error!("locales/{}.json is broken: {e}", LANGS[i]);
            Catalog::new()
        })
    })
}

fn resolve(pref: &str) -> usize {
    let pick = |tag: &str| {
        let base = tag.split(['-', '_']).next().unwrap_or("").to_ascii_lowercase();
        LANGS.iter().position(|l| *l == base)
    };
    let own = pick(pref);
    if own.is_none() && !pref.is_empty() {
        log::debug!("unknown language {pref:?}; following Windows");
    }
    own.or_else(|| pick(&system_language())).unwrap_or(0)
}

pub fn set(pref: &str) {
    CURRENT.store(resolve(pref) as u8, Ordering::Relaxed);
}

pub fn current() -> &'static str {
    LANGS[CURRENT.load(Ordering::Relaxed) as usize]
}

#[cfg(windows)]
fn system_language() -> String {
    use windows::Win32::Globalization::{GetUserDefaultUILanguage, LCIDToLocaleName};
    let mut buf = [0u16; 85];
    let n = unsafe { LCIDToLocaleName(GetUserDefaultUILanguage() as u32, Some(&mut buf), 0) };
    if n == 0 {
        log::debug!("LCIDToLocaleName failed: {}", windows::core::Error::from_thread());
    }
    String::from_utf16_lossy(&buf[..(n.max(1) as usize - 1)])
}

#[cfg(not(windows))]
fn system_language() -> String {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.split('.').next().unwrap_or("").trim();
            if !trimmed.is_empty() && trimmed != "C" && trimmed != "POSIX" {
                return trimmed.to_owned();
            }
        }
    }
    "en".to_owned()
}

fn category(lang: &str, n: u64) -> &'static str {
    let (d, h) = (n % 10, n % 100);
    let slavic_few = (2..=4).contains(&d) && !(12..=14).contains(&h);
    match lang {
        "id" | "ja" | "ko" | "th" | "vi" | "zh" => "other",
        "fr" | "pt" if n < 2 => "one",
        "fil" if n <= 3 || !matches!(d, 4 | 6 | 9) => "one",
        "fil" => "other",
        "ar" => match (n, h) {
            (0, _) => "zero",
            (1, _) => "one",
            (2, _) => "two",
            (_, 3..=10) => "few",
            (_, 11..=99) => "many",
            _ => "other",
        },
        "ru" if d == 1 && h != 11 => "one",
        "ru" if slavic_few => "few",
        "ru" => "many",
        "bs" if d == 1 && h != 11 => "one",
        "bs" if slavic_few => "few",
        "bs" => "other",
        "pl" if n == 1 => "one",
        "pl" if slavic_few => "few",
        "pl" => "many",
        _ if n == 1 => "one",
        _ => "other",
    }
}

fn fill(text: &str, args: &[(&str, &dyn Display)]) -> String {
    let mut out = text.to_owned();
    for (name, value) in args {
        out = out.replace(&format!("{{{name}}}"), &value.to_string());
    }
    out
}

pub fn tr(key: &'static str, args: &[(&str, &dyn Display)]) -> String {
    let i = CURRENT.load(Ordering::Relaxed) as usize;
    let text = match catalog(i).get(key) {
        Some(Entry::Text(t)) => t.as_str(),
        _ => key,
    };
    fill(text, args)
}

pub fn trn(n: u64, one: &'static str, other: &'static str, args: &[(&str, &dyn Display)]) -> String {
    let i = CURRENT.load(Ordering::Relaxed) as usize;
    let cat = category(LANGS[i], n);
    let text = match catalog(i).get(other) {
        Some(Entry::Plural(forms)) => forms.get(cat).or_else(|| forms.get("other")).map_or(other, String::as_str),
        _ if cat == "one" => one,
        _ => other,
    };
    fill(&fill(text, &[("n", &n)]), args)
}

macro_rules! tr {
    ($key:literal $(, $name:ident = $value:expr)* $(,)?) => {
        $crate::i18n::tr($key, &[$((stringify!($name), &$value as &dyn ::std::fmt::Display)),*])
    };
}

macro_rules! trn {
    ($count:expr, $one:literal, $other:literal $(, $name:ident = $value:expr)* $(,)?) => {
        $crate::i18n::trn(($count) as u64, $one, $other, &[$((stringify!($name), &$value as &dyn ::std::fmt::Display)),*])
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plural_categories() {
        let forms = |lang| [0, 1, 2, 5, 11, 12, 21, 22, 25, 101, 111].map(|n| category(lang, n));
        assert_eq!(forms("en"), ["other", "one", "other", "other", "other", "other", "other", "other", "other", "other", "other"]);
        assert_eq!(forms("ru"), ["many", "one", "few", "many", "many", "many", "one", "few", "many", "one", "many"]);
        assert_eq!(forms("pl"), ["many", "one", "few", "many", "many", "many", "many", "few", "many", "many", "many"]);
        // As Intl.PluralRules has them.
        assert_eq!(forms("ar"), ["zero", "one", "two", "few", "many", "many", "many", "many", "many", "other", "many"]);
        assert_eq!(forms("fil"), ["one", "one", "one", "one", "one", "one", "one", "one", "one", "one", "one"]);
        assert_eq!([4, 6, 9, 14, 16, 19, 10].map(|n| category("fil", n)), ["other", "other", "other", "other", "other", "other", "one"]);
        assert_eq!(forms("fr"), ["one", "one", "other", "other", "other", "other", "other", "other", "other", "other", "other"]);
        assert_eq!(forms("pt"), forms("fr"));
        assert_eq!(forms("es"), forms("en"));
        for lang in ["ja", "ko", "th", "vi", "zh"] {
            assert_eq!(forms(lang), ["other"; 11]);
        }
        assert_eq!(forms("bs"), ["other", "one", "few", "other", "other", "other", "one", "few", "other", "one", "other"]);
        assert!(forms("id").iter().all(|c| *c == "other"));
    }

    #[test]
    fn catalogs_parse_and_fill() {
        for (i, lang) in LANGS.iter().enumerate().skip(1) {
            assert!(serde_json::from_str::<Catalog>(source(i)).is_ok(), "locales/{lang}.json");
        }
        assert_eq!(fill("{a} and {b}", &[("a", &1), ("b", &"x")]), "1 and x");
        assert_eq!(LANGS[resolve("de")], "de");
        assert_eq!(LANGS[resolve("fil-PH")], "fil");
    }
}
