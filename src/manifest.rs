//! The list of actions an app declares.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use crate::locale::Locale;

const VERSION: u32 = 0;
const LONGEST_ID: usize = 40;

#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("not a manifest: {0}")]
    Syntax(#[from] serde_json::Error),
    #[error("version {0} is not supported, only {VERSION}")]
    Version(u32),
    #[error("“{0}” is not a valid action id")]
    ActionId(String),
    #[error("the action “{0}” is listed twice")]
    Duplicate(String),
    #[error("the input of “{0}” is not a schema of type object")]
    Input(String),
}

#[derive(Debug, Deserialize)]
pub struct Manifest {
    version: u32,
    /// The app has more actions than its file lists, and tells them over D-Bus.
    #[serde(default)]
    pub dynamic: bool,
    pub actions: Vec<Action>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Action {
    pub id: String,
    pub title: String,
    pub description: String,
    #[serde(default)]
    pub effect: Effect,
    #[serde(default = "no_arguments")]
    pub input: Value,
    pub output: Option<Value>,
    /// The translated titles, among fields this version does not know.
    #[serde(flatten)]
    others: HashMap<String, Value>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Effect {
    Read,
    Change,
    #[default]
    Destroy,
}

impl Effect {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Change => "change",
            Self::Destroy => "destroy",
        }
    }
}

impl<'de> Deserialize<'de> for Effect {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let effect = Value::deserialize(deserializer)?;
        Ok(match effect.as_str() {
            Some("read") => Self::Read,
            Some("change") => Self::Change,
            _ => Self::Destroy,
        })
    }
}

fn no_arguments() -> Value {
    json!({"type": "object", "additionalProperties": false})
}

impl Manifest {
    /// # Errors
    ///
    /// When the text does not follow the specification; one bad action refuses them all.
    pub fn parse(text: &str) -> Result<Self, ManifestError> {
        let manifest: Self = serde_json::from_str(text)?;
        if manifest.version != VERSION {
            return Err(ManifestError::Version(manifest.version));
        }
        let mut seen = HashSet::new();
        for action in &manifest.actions {
            if !valid_id(&action.id) {
                return Err(ManifestError::ActionId(action.id.clone()));
            }
            if !seen.insert(&action.id) {
                return Err(ManifestError::Duplicate(action.id.clone()));
            }
            if action.input["type"] != "object" {
                return Err(ManifestError::Input(action.id.clone()));
            }
        }
        Ok(manifest)
    }

    /// These actions and those of `more` with another id.
    #[must_use]
    pub fn with(&self, more: &Self) -> Self {
        let new = more
            .actions
            .iter()
            .filter(|action| self.action(&action.id).is_none());
        Self {
            version: self.version,
            dynamic: self.dynamic,
            actions: self.actions.iter().chain(new).cloned().collect(),
        }
    }

    #[must_use]
    pub fn action(&self, id: &str) -> Option<&Action> {
        self.actions.iter().find(|action| action.id == id)
    }
}

impl Action {
    /// The title in the person's language, or the untranslated one.
    #[must_use]
    pub fn title_in(&self, locale: &Locale) -> &str {
        locale
            .translation("title", |key| self.others.get(key)?.as_str())
            .unwrap_or(&self.title)
    }

    /// The names of files in `arguments`, from every argument that takes one or a list.
    ///
    /// # Errors
    ///
    /// Says which argument has something else.
    pub fn files_in<'a>(&self, arguments: &'a Value) -> Result<Vec<&'a str>, String> {
        let mut names = Vec::new();
        for (argument, schema) in self.input["properties"].as_object().into_iter().flatten() {
            let given = &arguments[argument];
            if given.is_null() {
                continue;
            }
            if is_file(schema) {
                names.push(
                    given
                        .as_str()
                        .ok_or_else(|| format!("“{argument}” takes the name of a file"))?,
                );
            } else if schema["type"] == "array" && is_file(&schema["items"]) {
                let list = given
                    .as_array()
                    .and_then(|list| list.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
                    .ok_or_else(|| format!("“{argument}” takes a list of names of files"))?;
                names.extend(list);
            }
        }
        Ok(names)
    }
}

fn is_file(schema: &Value) -> bool {
    schema["format"] == "file"
}

fn valid_id(id: &str) -> bool {
    id.len() <= LONGEST_ID
        && id.starts_with(|first: char| first.is_ascii_lowercase())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_action(action: &Value) -> Result<Manifest, ManifestError> {
        Manifest::parse(&json!({"version": 0, "actions": [action]}).to_string())
    }

    #[test]
    fn a_missing_or_unknown_effect_counts_as_destroy() {
        for effect in [json!(null), json!("harmless"), json!(3)] {
            let action = json!({"id": "a", "title": "", "description": "", "effect": effect});
            assert_eq!(
                with_action(&action).unwrap().actions[0].effect,
                Effect::Destroy
            );
        }
        let action = json!({"id": "a", "title": "", "description": ""});
        assert_eq!(
            with_action(&action).unwrap().actions[0].effect,
            Effect::Destroy
        );
    }

    #[test]
    fn an_id_outside_the_specification_is_refused() {
        for id in ["", "1a", "-a", "A", "a_b", "a/b", &"a".repeat(41)] {
            let action = json!({"id": id, "title": "", "description": ""});
            assert!(with_action(&action).is_err(), "{id}");
        }
    }

    #[test]
    fn files_are_found_alone_and_in_lists() {
        let file = json!({"type": "string", "format": "file"});
        let action = json!({"id": "a", "title": "", "description": "", "input": {
            "type": "object", "properties": {
                "cover": file, "photos": {"type": "array", "items": file},
                "tags": {"type": "array", "items": {"type": "string"}}}}});
        let manifest = with_action(&action).unwrap();
        let files = |arguments: &Value| {
            manifest.actions[0]
                .files_in(arguments)
                .map(|names| names.join(" "))
        };
        let all = json!({"cover": "a", "photos": ["c", "b"], "tags": ["x"]});
        assert_eq!(files(&all).unwrap(), "a c b");
        assert_eq!(files(&json!({"photos": []})).unwrap(), "");
        for wrong in [
            json!({"cover": ["a"]}),
            json!({"photos": "a"}),
            json!({"photos": ["a", 1]}),
        ] {
            assert!(files(&wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn the_example_in_the_repository_is_valid() {
        Manifest::parse(include_str!("../examples/org.example.Notes.json")).unwrap();
    }
}
