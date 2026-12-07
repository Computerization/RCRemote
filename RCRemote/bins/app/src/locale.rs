//! Desktop language preference and bilingual UI text.

use std::{
    io,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        LazyLock,
    },
};

const LANGUAGE_FILE: &str = "interface-language";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Language {
    #[default]
    Chinese,
    English,
}

impl Language {
    pub(crate) fn from_index(index: u8) -> Self {
        if index == 1 {
            Self::English
        } else {
            Self::Chinese
        }
    }

    fn load(root: &Path) -> Self {
        match std::fs::read(root.join(LANGUAGE_FILE)).as_deref() {
            Ok(b"en") => Self::English,
            _ => Self::Chinese,
        }
    }

    fn save(self, root: &Path) -> io::Result<()> {
        let code = match self {
            Self::Chinese => "zh-CN",
            Self::English => "en",
        };
        std::fs::write(root.join(LANGUAGE_FILE), code)
    }
}

static ENGLISH: LazyLock<AtomicBool> =
    LazyLock::new(|| AtomicBool::new(Language::load(crate::paths::data_root()) == Language::English));

pub(crate) fn language() -> Language {
    #[cfg(test)]
    return TEST_LANGUAGE.get().unwrap_or(Language::Chinese);
    #[cfg(not(test))]
    if ENGLISH.load(Ordering::Relaxed) {
        Language::English
    } else {
        Language::Chinese
    }
}

pub(crate) fn choose(language: Language) -> io::Result<()> {
    language.save(crate::paths::data_root())?;
    ENGLISH.store(language == Language::English, Ordering::Relaxed);
    Ok(())
}

macro_rules! tr {
    ($chinese:expr, $english:expr $(,)?) => {{
        match $crate::locale::language() {
            $crate::locale::Language::Chinese => $chinese,
            $crate::locale::Language::English => $english,
        }
    }};
}
pub(crate) use tr;

#[cfg(test)]
thread_local! {
    static TEST_LANGUAGE: std::cell::Cell<Option<Language>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_language<T>(language: Language, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<Language>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_LANGUAGE.set(self.0);
        }
    }
    let _reset = Reset(TEST_LANGUAGE.replace(Some(language)));
    f()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_preference_is_compatible_with_existing_data() {
        let root = std::env::temp_dir().join(format!("rcr-language-{}", rcremote::crypto::gen_token()));
        std::fs::create_dir(&root).unwrap();
        assert_eq!(Language::load(&root), Language::Chinese);
        Language::English.save(&root).unwrap();
        assert_eq!(Language::load(&root), Language::English);
        Language::Chinese.save(&root).unwrap();
        assert_eq!(Language::load(&root), Language::Chinese);
        std::fs::remove_file(root.join(LANGUAGE_FILE)).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}
