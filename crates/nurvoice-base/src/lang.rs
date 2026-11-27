//! Recognition language: the system language from a locale string, the
//! language a transcription actually runs with, and the names shown in the
//! language choice.
//!
//! Codes are the ones Whisper uses (ISO 639-1, plus "haw" and Whisper's "jw"
//! for Javanese). Reading the locale itself is per OS and lives in
//! `nurvoice_platform::locale`; everything here is plain string work.

/// What the config's `language` means when it is set to this: let the model detect it.
pub const AUTO: &str = "auto";

/// The language part of a locale name: "de_DE.UTF-8" → "de", "en-US" → "en",
/// "zh-Hans-CN" → "zh", "nb_NO" → "no". `None` for "C", "POSIX" and anything
/// that does not start with a language code.
pub fn from_locale(locale: &str) -> Option<String> {
    let s = locale.trim();
    let lang = s.split(['_', '-', '.', '@']).next().unwrap_or("");
    if lang.eq_ignore_ascii_case("c") || lang.eq_ignore_ascii_case("posix") {
        return None;
    }
    if !(2..=3).contains(&lang.len()) || !lang.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    let lang = lang.to_ascii_lowercase();
    Some(normalize(&lang).to_string())
}

/// Codes that locales and Whisper spell differently.
fn normalize(code: &str) -> &str {
    match code {
        "nb" => "no",
        "jv" => "jw",
        "iw" => "he",
        "in" => "id",
        "ji" => "yi",
        "fil" => "tl",
        other => other,
    }
}

/// The message language of a POSIX system from its environment, the way
/// gettext picks it: the first set of `LC_ALL`, `LC_MESSAGES`, `LANG`; when
/// that is a real locale (not "C"), the first entry of `LANGUAGE` wins.
pub fn from_env(var: impl Fn(&str) -> Option<String>) -> Option<String> {
    let set = |k: &str| var(k).filter(|v| !v.trim().is_empty());
    let locale = set("LC_ALL").or_else(|| set("LC_MESSAGES")).or_else(|| set("LANG"))?;
    let base = from_locale(&locale)?;
    let first_of_language = set("LANGUAGE").and_then(|l| l.split(':').find_map(from_locale));
    Some(first_of_language.unwrap_or(base))
}

/// The language a transcription runs with; `None` lets the model detect it.
///
/// `configured` is the config's `language`: "auto" (or empty) detects, any
/// other code is kept; unset falls back to `system`. `supported` lists what
/// the model can transcribe (`None`: not known, the code is passed on); a
/// language outside it also means detection.
pub fn effective(configured: Option<&str>, system: Option<&str>, supported: Option<&[&str]>) -> Option<String> {
    let wanted = match configured.map(str::trim) {
        Some(c) if c.is_empty() || c.eq_ignore_ascii_case(AUTO) => return None,
        Some(c) => c.to_ascii_lowercase(),
        None => system?.to_string(),
    };
    match supported {
        Some(list) if !list.contains(&wanted.as_str()) => None,
        _ => Some(wanted),
    }
}

/// The language's own name for itself, so the choice reads the same for
/// everyone whatever language the interface has.
pub fn name(code: &str) -> Option<&'static str> {
    NAMES.iter().find(|(c, _)| *c == code).map(|(_, n)| *n)
}

/// Every code Whisper knows (whisper.cpp, without "yue", which only the
/// large-v3 models have) with its endonym.
pub const NAMES: &[(&str, &str)] = &[
    ("af", "Afrikaans"),
    ("am", "አማርኛ"),
    ("ar", "العربية"),
    ("as", "অসমীয়া"),
    ("az", "Azərbaycan"),
    ("ba", "Башҡорт"),
    ("be", "Беларуская"),
    ("bg", "Български"),
    ("bn", "বাংলা"),
    ("bo", "བོད་སྐད"),
    ("br", "Brezhoneg"),
    ("bs", "Bosanski"),
    ("ca", "Català"),
    ("cs", "Čeština"),
    ("cy", "Cymraeg"),
    ("da", "Dansk"),
    ("de", "Deutsch"),
    ("el", "Ελληνικά"),
    ("en", "English"),
    ("es", "Español"),
    ("et", "Eesti"),
    ("eu", "Euskara"),
    ("fa", "فارسی"),
    ("fi", "Suomi"),
    ("fo", "Føroyskt"),
    ("fr", "Français"),
    ("gl", "Galego"),
    ("gu", "ગુજરાતી"),
    ("ha", "Hausa"),
    ("haw", "ʻŌlelo Hawaiʻi"),
    ("he", "עברית"),
    ("hi", "हिन्दी"),
    ("hr", "Hrvatski"),
    ("ht", "Kreyòl ayisyen"),
    ("hu", "Magyar"),
    ("hy", "Հայերեն"),
    ("id", "Bahasa Indonesia"),
    ("is", "Íslenska"),
    ("it", "Italiano"),
    ("ja", "日本語"),
    ("jw", "Basa Jawa"),
    ("ka", "ქართული"),
    ("kk", "Қазақ тілі"),
    ("km", "ខ្មែរ"),
    ("kn", "ಕನ್ನಡ"),
    ("ko", "한국어"),
    ("la", "Latina"),
    ("lb", "Lëtzebuergesch"),
    ("ln", "Lingála"),
    ("lo", "ລາວ"),
    ("lt", "Lietuvių"),
    ("lv", "Latviešu"),
    ("mg", "Malagasy"),
    ("mi", "Māori"),
    ("mk", "Македонски"),
    ("ml", "മലയാളം"),
    ("mn", "Монгол"),
    ("mr", "मराठी"),
    ("ms", "Bahasa Melayu"),
    ("mt", "Malti"),
    ("my", "မြန်မာ"),
    ("ne", "नेपाली"),
    ("nl", "Nederlands"),
    ("nn", "Nynorsk"),
    ("no", "Norsk"),
    ("oc", "Occitan"),
    ("pa", "ਪੰਜਾਬੀ"),
    ("pl", "Polski"),
    ("ps", "پښتو"),
    ("pt", "Português"),
    ("ro", "Română"),
    ("ru", "Русский"),
    ("sa", "संस्कृतम्"),
    ("sd", "سنڌي"),
    ("si", "සිංහල"),
    ("sk", "Slovenčina"),
    ("sl", "Slovenščina"),
    ("sn", "ChiShona"),
    ("so", "Soomaali"),
    ("sq", "Shqip"),
    ("sr", "Српски"),
    ("su", "Basa Sunda"),
    ("sv", "Svenska"),
    ("sw", "Kiswahili"),
    ("ta", "தமிழ்"),
    ("te", "తెలుగు"),
    ("tg", "Тоҷикӣ"),
    ("th", "ไทย"),
    ("tk", "Türkmen"),
    ("tl", "Tagalog"),
    ("tr", "Türkçe"),
    ("tt", "Татар"),
    ("uk", "Українська"),
    ("ur", "اردو"),
    ("uz", "Oʻzbek"),
    ("vi", "Tiếng Việt"),
    ("yi", "ייִדיש"),
    ("yo", "Yorùbá"),
    ("zh", "中文"),
];

/// Sort key for names: Latin letters with a diacritic sort with their base
/// letter ("Čeština" next to "Català", not after "Yorùbá").
pub fn sort_key(name: &str) -> String {
    name.chars()
        // ʻ (Hawaiian ʻokina, Uzbek) is a letter to Unicode but not for sorting
        .filter(|c| c.is_alphanumeric() && *c != 'ʻ')
        .map(|c| match c.to_lowercase().next().unwrap_or(c) {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' => 'a',
            'ç' | 'č' | 'ć' => 'c',
            'è' | 'é' | 'ê' | 'ë' | 'ě' | 'ə' => 'e',
            'ì' | 'í' | 'î' | 'ï' => 'i',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' => 'o',
            'ù' | 'ú' | 'û' | 'ü' => 'u',
            'š' | 'ś' => 's',
            'ž' | 'ź' | 'ż' => 'z',
            other => other,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_names_give_the_language() {
        for (locale, code) in [
            ("de_DE.UTF-8", Some("de")),
            ("en_US.utf8", Some("en")),
            ("fr_FR@euro", Some("fr")),
            ("pt-BR", Some("pt")),
            ("zh-Hans-CN", Some("zh")),
            ("es", Some("es")),
            ("DE-de", Some("de")),
            ("nb_NO.UTF-8", Some("no")),
            ("jv_ID", Some("jw")),
            ("haw_US", Some("haw")),
            ("C", None),
            ("C.UTF-8", None),
            ("POSIX", None),
            ("", None),
            ("x", None),
            ("1234", None),
        ] {
            assert_eq!(from_locale(locale).as_deref(), code, "{locale:?}");
        }
    }

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    }

    #[test]
    fn the_environment_follows_gettext_order() {
        assert_eq!(from_env(env(&[("LANG", "fr_FR.UTF-8")])).as_deref(), Some("fr"));
        // formats in German, messages in English: the messages count
        let mixed = [("LANG", "en_US.UTF-8"), ("LC_TIME", "de_DE.UTF-8"), ("LC_NUMERIC", "de_DE.UTF-8")];
        assert_eq!(from_env(env(&mixed)).as_deref(), Some("en"));
        assert_eq!(from_env(env(&[("LANG", "en_US.UTF-8"), ("LC_MESSAGES", "it_IT.UTF-8")])).as_deref(), Some("it"));
        assert_eq!(
            from_env(env(&[("LANG", "en_US.UTF-8"), ("LC_MESSAGES", "it_IT.UTF-8"), ("LC_ALL", "pl_PL.UTF-8")])).as_deref(),
            Some("pl")
        );
        // an empty variable counts as unset
        assert_eq!(from_env(env(&[("LANG", "nl_NL.UTF-8"), ("LC_ALL", "")])).as_deref(), Some("nl"));
        // LANGUAGE is a priority list on top of a real locale
        assert_eq!(from_env(env(&[("LANG", "de_DE.UTF-8"), ("LANGUAGE", "sv:en")])).as_deref(), Some("sv"));
        assert_eq!(from_env(env(&[("LANG", "C.UTF-8"), ("LANGUAGE", "sv:en")])), None);
        assert_eq!(from_env(env(&[("LANG", "C")])), None);
        assert_eq!(from_env(env(&[])), None);
    }

    #[test]
    fn the_effective_language() {
        const PARAKEET: &[&str] = &["de", "en", "fr"];
        // a fixed language in the config stays
        assert_eq!(effective(Some("de"), Some("en"), None).as_deref(), Some("de"));
        assert_eq!(effective(Some("de"), Some("en"), Some(PARAKEET)).as_deref(), Some("de"));
        // auto detects, whatever the system says
        assert_eq!(effective(Some("auto"), Some("de"), None), None);
        assert_eq!(effective(Some(""), Some("de"), None), None);
        // unset: the system language
        assert_eq!(effective(None, Some("fr"), Some(PARAKEET)).as_deref(), Some("fr"));
        assert_eq!(effective(None, Some("fr"), None).as_deref(), Some("fr"));
        // a language the model cannot do: detection
        assert_eq!(effective(None, Some("ja"), Some(PARAKEET)), None);
        assert_eq!(effective(Some("ja"), None, Some(PARAKEET)), None);
        // no system language either
        assert_eq!(effective(None, None, Some(PARAKEET)), None);
    }

    #[test]
    fn every_name_is_unique_and_sorted_by_code() {
        assert_eq!(NAMES.len(), 99);
        assert!(NAMES.windows(2).all(|w| w[0].0 < w[1].0), "codes sorted and unique");
        assert_eq!(name("de"), Some("Deutsch"));
        assert_eq!(name("xx"), None);
        assert!(sort_key("Čeština") < sort_key("Dansk") && sort_key("Íslenska") < sort_key("Italiano"));
        assert!(sort_key("ʻŌlelo Hawaiʻi") < sort_key("Polski"));
    }
}
