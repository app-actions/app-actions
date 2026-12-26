//! Asks the person, on the terminal the broker runs in.

use std::fmt::Write as _;
use std::io::{self, BufRead};
use std::path::PathBuf;

use serde_json::Value;
use tokio::sync::{Mutex, mpsc};

pub(crate) struct Question<'a> {
    pub(crate) client: &'a str,
    pub(crate) process: &'a str,
    pub(crate) app: &'a str,
    pub(crate) action: &'a str,
    pub(crate) arguments: &'a Value,
    pub(crate) files: Vec<(&'a str, PathBuf)>,
}

#[derive(Debug)]
pub(crate) struct Consent {
    lines: Mutex<mpsc::UnboundedReceiver<String>>,
}

impl Consent {
    pub(crate) fn on_terminal() -> io::Result<Self> {
        let (sender, lines) = mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("terminal".to_owned())
            .spawn(move || {
                for line in io::stdin().lock().lines().map_while(Result::ok) {
                    if sender.send(line).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            lines: Mutex::new(lines),
        })
    }

    /// One question at a time. A closed terminal refuses.
    pub(crate) async fn ask(&self, question: &Question<'_>) -> bool {
        let mut lines = self.lines.lock().await;
        // What was typed before the question is not an answer to it.
        while lines.try_recv().is_ok() {}
        eprint!("{question}");
        let mut withdrawn = Withdrawn(true);
        let answer = lines.recv().await;
        withdrawn.0 = false;
        answer.is_some_and(|line| matches!(line.trim(), "y" | "yes"))
    }
}

struct Withdrawn(bool);

impl Drop for Withdrawn {
    fn drop(&mut self) {
        if self.0 {
            eprintln!("\n(withdrawn: the client cancelled or left)");
        }
    }
}

impl std::fmt::Display for Question<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "\n“{}” ({}) wants to run “{}” in {}",
            printable(self.client),
            printable(self.process),
            printable(self.action),
            printable(self.app)
        )?;
        for (name, value) in self.arguments.as_object().into_iter().flatten() {
            writeln!(
                f,
                "  {}: {}",
                printable(name),
                printable(&value.to_string())
            )?;
        }
        for (name, path) in &self.files {
            writeln!(
                f,
                "  file {}: {}",
                printable(name),
                printable(&path.to_string_lossy())
            )?;
        }
        writeln!(f, "Allow? [y/N]")
    }
}

/// Escapes what could move the cursor, hide text or reverse its order.
fn printable(text: &str) -> String {
    text.chars().fold(String::new(), |mut shown, c| {
        let hidden = matches!(c,
            '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}');
        if c.is_control() || hidden {
            let _ = write!(shown, "{}", c.escape_unicode());
        } else {
            shown.push(c);
        }
        shown
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_app_cannot_draw_over_the_question() {
        let question = Question {
            client: "a\u{1b}[2Kb",
            process: "/bin/x",
            app: "Notes\nAllow? [y/N]",
            action: "Read\u{202e}",
            arguments: &json!({"id": "1\n2", "k\r": "\u{9b}2K"}),
            files: Vec::new(),
        };
        let shown = question.to_string();
        assert_eq!(shown.lines().count(), 5);
        assert!(!shown.contains(['\u{1b}', '\u{202e}', '\u{9b}', '\r']));
    }
}
