//! Picks translations as desktop entries do.

/// The language of the person, as the suffixes a translated key may have.
#[derive(Debug, Clone, Default)]
pub struct Locale {
    /// The most specific first.
    suffixes: Vec<String>,
}

impl Locale {
    /// The one for messages: `LC_ALL`, `LC_MESSAGES` or `LANG`.
    #[must_use]
    pub fn from_environment() -> Self {
        ["LC_ALL", "LC_MESSAGES", "LANG"]
            .into_iter()
            .filter_map(|name| std::env::var(name).ok())
            .find(|value| !value.is_empty())
            .map_or_else(Self::default, |value| Self::parse(&value))
    }

    /// Takes `lang_COUNTRY.ENCODING@MODIFIER`, where only the language is required.
    #[must_use]
    pub fn parse(locale: &str) -> Self {
        let (rest, modifier) = match locale.split_once('@') {
            Some((rest, modifier)) => (rest, Some(modifier)),
            None => (locale, None),
        };
        let place = rest.split('.').next().unwrap_or_default();
        let language = place.split('_').next().unwrap_or_default();
        let mut suffixes = Vec::new();
        for base in [place, language] {
            suffixes.extend(modifier.map(|modifier| format!("{base}@{modifier}")));
            suffixes.push(base.to_owned());
        }
        Self { suffixes }
    }

    /// The best translation of `key`, where `get` finds the value of `key[suffix]`.
    pub fn translation<'a>(
        &self,
        key: &str,
        get: impl Fn(&str) -> Option<&'a str>,
    ) -> Option<&'a str> {
        self.suffixes
            .iter()
            .find_map(|suffix| get(&format!("{key}[{suffix}]")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_most_specific_translation_wins() {
        let chosen = |locale: &str, offered: &[&'static str]| {
            Locale::parse(locale).translation("title", |key| {
                offered.iter().copied().find(|offer| *offer == key)
            })
        };
        let all = [
            "title[sr]",
            "title[sr@latin]",
            "title[sr_RS]",
            "title[sr_RS@latin]",
        ];
        assert_eq!(
            chosen("sr_RS.UTF-8@latin", &all),
            Some("title[sr_RS@latin]")
        );
        assert_eq!(
            chosen("sr_RS.UTF-8@latin", &all[..2]),
            Some("title[sr@latin]")
        );
        assert_eq!(chosen("sr_RS.UTF-8", &all), Some("title[sr_RS]"));
        assert_eq!(chosen("sr_ME", &all), Some("title[sr]"));
        for locale in ["C", "C.UTF-8", "", "es_MX.UTF-8"] {
            assert_eq!(chosen(locale, &all), None, "{locale}");
        }
    }
}
