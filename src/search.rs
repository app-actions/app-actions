//! How the words of a search are compared with the names of apps and actions.

use unicode_normalization::UnicodeNormalization;

/// Lowercase and without accents.
#[must_use]
pub fn folded(text: &str) -> String {
    text.to_lowercase()
        .nfd()
        .filter(|letter| !('\u{300}'..='\u{36f}').contains(letter))
        .collect()
}

fn joined(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).collect()
}

/// A word somebody typed.
#[derive(Debug)]
pub struct Word {
    typed: String,
    /// Without what is not a letter or a digit, so that “wi-fi” is “wifi”.
    joined: String,
}

impl Word {
    pub fn all_in(query: &str) -> Vec<Self> {
        folded(query).split_whitespace().map(Self::new).collect()
    }

    fn new(typed: &str) -> Self {
        let joined = joined(typed);
        Self {
            typed: typed.to_owned(),
            // One with symbols only stays as it is, or it would be part of every name.
            joined: if joined.is_empty() {
                typed.to_owned()
            } else {
                joined
            },
        }
    }

    #[must_use]
    pub fn letters(&self) -> usize {
        self.joined.chars().count()
    }

    /// Whether it is in `text`, which has to be [`folded`].
    #[must_use]
    pub fn is_in(&self, text: &str) -> bool {
        text.contains(&self.typed)
    }

    /// Typos that still leave the word recognizable. A number with one is another number.
    fn typos(&self) -> usize {
        if self.joined.contains(|c: char| c.is_numeric()) {
            return 0;
        }
        match self.letters() {
            0..=3 => 0,
            4..=7 => 1,
            _ => 2,
        }
    }
}

/// How well a word fits a name, from worst to best.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Fit {
    Inside,
    Start,
}

/// The names of an action and its app.
#[derive(Debug)]
pub struct Names {
    app_id: String,
    words: Vec<String>,
}

impl Names {
    /// The app is found by its name with or without the spaces, by its whole ID and by the
    /// last part of it. The other parts say who made the app.
    #[must_use]
    pub fn new(app_id: &str, app_name: &str, titles: &[&str]) -> Self {
        let app_id = folded(app_id);
        let last_part = app_id.rsplit('.').next().unwrap_or_default();
        let mut words = vec![joined(last_part), joined(&folded(app_name))];
        for text in titles.iter().chain([&app_name]) {
            for word in folded(text).split_whitespace() {
                words.push(joined(word));
                words.extend(
                    word.split(|c: char| !c.is_alphanumeric())
                        .map(str::to_owned),
                );
            }
        }
        words.retain(|word| !word.is_empty());
        Self { app_id, words }
    }

    #[must_use]
    pub fn fit(&self, word: &Word) -> Option<Fit> {
        if word.typed == self.app_id || self.any(|name| name.starts_with(&word.joined)) {
            Some(Fit::Start)
        } else {
            self.any(|name| name.contains(&word.joined))
                .then_some(Fit::Inside)
        }
    }

    /// Whether `word` is one of the names with a typo. It is a guess: for words that fit
    /// nothing as they are.
    #[must_use]
    pub fn resemble(&self, word: &Word) -> bool {
        let typos = word.typos();
        typos > 0 && self.any(|name| strsim::osa_distance(name, &word.joined) <= typos)
    }

    fn any(&self, fits: impl Fn(&str) -> bool) -> bool {
        self.words.iter().any(|word| fits(word))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Names {
        Names::new(
            "rs.example.notinplus",
            "NotIn Plus",
            &["Iniciar grabación", "Turn On Wi-Fi", "list-devices"],
        )
    }

    fn word(text: &str) -> Word {
        Word::new(&folded(text))
    }

    #[test]
    fn a_name_is_found_however_it_is_written() {
        for typed in [
            "notinplus",
            "NotIn",
            "plus",
            "rs.example.notinplus",
            "GRABACION",
            "grabación",
            "wifi",
            "wi-fi",
            "fi",
            "devices",
        ] {
            assert_eq!(names().fit(&word(typed)), Some(Fit::Start), "{typed}");
        }
        assert_eq!(names().fit(&word("bacion")), Some(Fit::Inside));
        for typed in ["example", "rs", "++", "notinpluss"] {
            assert_eq!(names().fit(&word(typed)), None, "{typed}");
        }
    }

    #[test]
    fn a_typo_is_forgiven_in_a_word_long_enough() {
        for typed in ["notimplus", "notinpluss", "grabacoin", "devcies", "trun"] {
            assert!(names().resemble(&word(typed)), "{typed}");
        }
        for typed in ["off", "printer", "wif1", "plan9"] {
            assert!(!names().resemble(&word(typed)), "{typed}");
        }
    }
}
