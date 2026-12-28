//! Asks the person, in a dialog of the desktop or on a terminal.

use std::fmt::Write as _;
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use serde_json::Value;
use tokio::sync::{Mutex, mpsc};
use zbus::Connection;

use crate::access::Offered;
use crate::portal;

/// Enough to recognize a value without pushing the buttons out of the screen.
const LONGEST_VALUE: usize = 300;
const MOST_LINES: usize = 12;
const WHAT_ALLOWING_DOES: &str = "Every program will be able to run its actions. You are still \
asked before one that may lose data and before the app gets a file.";

pub(crate) struct Question<'a> {
    pub(crate) client: &'a str,
    pub(crate) process: &'a str,
    pub(crate) app_id: &'a str,
    pub(crate) app: &'a str,
    pub(crate) about: About<'a>,
}

pub(crate) enum About<'a> {
    /// Whether the app may offer its actions at all.
    App,
    /// The same, because one of its actions fits what a client looks for.
    Found { title: &'a str, query: &'a str },
    Action {
        title: &'a str,
        arguments: &'a Value,
        files: Vec<(&'a str, PathBuf)>,
    },
    /// Part of what the app holds, from the least to the most.
    Access {
        offers: &'a [&'a Offered],
        /// More than one may be chosen, and none is chosen from the start.
        multiple: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Reply {
    pub(crate) answer: Answer,
    /// The offers chosen, by their place. Empty in a question without offers.
    pub(crate) chosen: Vec<usize>,
}

impl From<Answer> for Reply {
    fn from(answer: Answer) -> Self {
        Self {
            answer,
            chosen: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    No,
    /// There was no way to ask, or the question went away. It counts as a refusal of this
    /// call and says nothing about the next one.
    Unanswered,
    Once,
    Always,
}

#[derive(Debug)]
pub(crate) struct Consent {
    connection: Connection,
    terminal: Option<Terminal>,
    /// Only the terminal, even where there are dialogs.
    terminal_only: bool,
    /// One question at a time.
    asking: Mutex<()>,
    asked: AtomicU64,
}

#[derive(Debug)]
struct Terminal {
    lines: Mutex<mpsc::UnboundedReceiver<String>>,
    /// Held while what was typed goes from the terminal to `lines`.
    reading: Arc<std::sync::Mutex<()>>,
}

impl Consent {
    pub(crate) fn new(connection: Connection, terminal_only: bool) -> io::Result<Self> {
        let has_terminal = terminal_only || io::stdin().is_terminal();
        Ok(Self {
            connection,
            terminal: has_terminal.then(Terminal::open).transpose()?,
            terminal_only,
            asking: Mutex::default(),
            asked: AtomicU64::default(),
        })
    }

    /// A question that cannot be shown is refused.
    pub(crate) async fn ask(&self, question: &Question<'_>, offer_to_remember: bool) -> Reply {
        let _turn = self.asking.lock().await;
        if !self.terminal_only
            && let Some(backend) = portal::backend()
        {
            let number = self.asked.fetch_add(1, Ordering::Relaxed);
            let shown = portal::ask(
                &self.connection,
                &backend,
                number,
                question,
                offer_to_remember,
            );
            match shown.await {
                Ok(reply) => return reply,
                Err(error) => eprintln!("{backend} did not show the question: {error}"),
            }
        }
        if let Some(terminal) = &self.terminal {
            return terminal.ask(question, offer_to_remember).await;
        }
        eprintln!("refused, there is no way to ask: {}", question.summary());
        Answer::Unanswered.into()
    }
}

impl Terminal {
    fn open() -> io::Result<Self> {
        let (sender, lines) = mpsc::unbounded_channel();
        let reading = Arc::new(std::sync::Mutex::new(()));
        let turn = Arc::clone(&reading);
        std::thread::Builder::new()
            .name("terminal".to_owned())
            .spawn(move || {
                if let Err(error) = pass_lines_on(&turn, &sender) {
                    eprintln!("the terminal cannot be read: {error}");
                }
            })?;
        Ok(Self {
            lines: Mutex::new(lines),
            reading,
        })
    }

    /// Drops what was typed until now, also what nobody has read yet.
    async fn forget_typed(&self, lines: &mut mpsc::UnboundedReceiver<String>) -> io::Result<()> {
        while !lines.is_closed() {
            {
                let _turn = self.reading.lock().unwrap_or_else(PoisonError::into_inner);
                if !is_typed(Some(&Timespec::default()))? {
                    while lines.try_recv().is_ok() {}
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        Ok(())
    }

    /// A closed terminal refuses.
    async fn ask(&self, question: &Question<'_>, offer_to_remember: bool) -> Reply {
        let mut lines = self.lines.lock().await;
        // What was typed before the question is not an answer to it.
        if let Err(error) = self.forget_typed(&mut lines).await {
            eprintln!("refused, the terminal cannot be read: {error}");
            return Answer::Unanswered.into();
        }
        let answers = match (&question.about, offer_to_remember) {
            (About::Access { multiple, .. }, _) => {
                let numbers = if *multiple { "numbers" } else { "number" };
                let always = if offer_to_remember { " [always]" } else { "" };
                format!("{numbers}{always}, or N")
            }
            (_, true) => "y/N/always".to_owned(),
            (_, false) => "y/N".to_owned(),
        };
        eprint!(
            "\n{}\n{}\nAllow? [{answers}]\n",
            question.summary(),
            question.details()
        );
        let mut withdrawn = Withdrawn(true);
        let answer = lines.recv().await;
        withdrawn.0 = false;
        let Some(answer) = answer.as_deref().map(str::trim) else {
            return Answer::Unanswered.into();
        };
        if let About::Access { offers, multiple } = question.about {
            return numbered(answer, offers.len(), multiple, offer_to_remember);
        }
        match answer {
            "y" | "yes" => Answer::Once,
            "always" if offer_to_remember => Answer::Always,
            _ => Answer::No,
        }
        .into()
    }
}

/// Reads the numbers of the offers chosen. Anything else refuses them all.
fn numbered(answer: &str, offers: usize, multiple: bool, offer_to_remember: bool) -> Reply {
    let mut words: Vec<&str> = answer.split([' ', ',']).filter(|w| !w.is_empty()).collect();
    let always = offer_to_remember && words.last() == Some(&"always");
    if always {
        words.pop();
    }
    let numbers: Option<Vec<usize>> = words
        .iter()
        .map(|word| {
            let place = word.parse::<usize>().ok()?.checked_sub(1)?;
            (place < offers).then_some(place)
        })
        .collect();
    match numbers {
        Some(chosen) if chosen.len() == 1 || (multiple && !chosen.is_empty()) => Reply {
            answer: if always { Answer::Always } else { Answer::Once },
            chosen,
        },
        _ => Answer::No.into(),
    }
}

/// Waits until there is something to read, or its end, for as long as `timeout`.
fn is_typed(timeout: Option<&Timespec>) -> io::Result<bool> {
    let stdin = io::stdin();
    let mut waiting = [PollFd::new(&stdin, PollFlags::IN)];
    Ok(rustix::io::retry_on_intr(|| poll(&mut waiting, timeout))? > 0)
}

/// Sends each line until the terminal closes.
fn pass_lines_on(
    turn: &std::sync::Mutex<()>,
    lines: &mpsc::UnboundedSender<String>,
) -> io::Result<()> {
    let mut typed = Vec::new();
    let mut chunk = [0; 1024];
    loop {
        is_typed(None)?;
        let _turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
        let read = rustix::io::retry_on_intr(|| rustix::io::read(io::stdin(), &mut chunk))?;
        if read == 0 {
            return Ok(());
        }
        typed.extend_from_slice(&chunk[..read]);
        while let Some(end) = typed.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = typed.drain(..=end).collect();
            if lines
                .send(String::from_utf8_lossy(&line).into_owned())
                .is_err()
            {
                return Ok(());
            }
        }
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

impl Question<'_> {
    /// One line: who wants what.
    pub(crate) fn summary(&self) -> String {
        let (client, app) = (shown(self.client), shown(self.app));
        match self.about {
            About::App => format!("“{client}” wants to use {app}, which is not allowed yet"),
            About::Found { title, .. } => {
                format!(
                    "“{client}” is looking for something {app} can do: “{}”",
                    shown(title)
                )
            }
            About::Action { title, .. } => {
                format!("“{client}” wants to run “{}” in {app}", shown(title))
            }
            About::Access {
                offers: [offer], ..
            } => {
                format!("“{client}” wants to {} in {app}", offer.wish())
            }
            About::Access { .. } => {
                format!("“{client}” wants to use something you have in {app}")
            }
        }
    }

    pub(crate) fn details(&self) -> String {
        let mut lines = vec![format!("Program: {}", shown(self.process))];
        let mut most_lines = MOST_LINES;
        match &self.about {
            About::Access { offers, multiple } => {
                lines.push(
                    if *multiple {
                        "Choose what it may use. It does not learn about the rest."
                    } else {
                        "Choose how much it may use."
                    }
                    .to_owned(),
                );
                most_lines = most_lines.max(lines.len() + offers.len());
                lines.extend(
                    offers
                        .iter()
                        .enumerate()
                        .map(|(place, offer)| format!("{}. {}", place + 1, offer.wish())),
                );
            }
            About::App => lines.push(WHAT_ALLOWING_DOES.to_owned()),
            About::Found { query, .. } => lines.extend([
                format!("It searched for: {}", shown(query)),
                format!(
                    "{} is not allowed yet. {WHAT_ALLOWING_DOES}",
                    shown(self.app)
                ),
                "If you do not allow it, the program does not learn that you have it, and no \
                 search asks you again."
                    .to_owned(),
            ]),
            About::Action {
                arguments, files, ..
            } => {
                // First, so that no number of arguments can leave them out.
                lines.extend(files.iter().map(|(name, path)| {
                    format!("File {}: {}", shown(name), shown(&path.to_string_lossy()))
                }));
                most_lines = most_lines.max(lines.len());
                let arguments = arguments.as_object().into_iter().flatten();
                lines.extend(arguments.map(|(name, value)| {
                    format!("{}: {}", shown(name), shown(&value.to_string()))
                }));
            }
        }
        if let Some(hidden) = lines
            .len()
            .checked_sub(most_lines)
            .filter(|hidden| *hidden > 0)
        {
            lines.truncate(most_lines);
            lines.push(format!("… and {hidden} more, not shown here"));
        }
        lines.join("\n")
    }
}

/// Printable and short, saying how much is left out.
pub(crate) fn shown(text: &str) -> String {
    match text.char_indices().nth(LONGEST_VALUE) {
        Some((end, _)) => format!(
            "{}… ({} more characters)",
            printable(&text[..end]),
            text[end..].chars().count()
        ),
        None => printable(text),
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

    fn question<'a>(arguments: &'a Value, files: Vec<(&'a str, PathBuf)>) -> Question<'a> {
        Question {
            client: "a\u{1b}[2Kb",
            process: "/bin/x",
            app_id: "org.example.Notes",
            app: "Notes\nAllow? [y/N]",
            about: About::Action {
                title: "Read\u{202e}",
                arguments,
                files,
            },
        }
    }

    #[test]
    fn an_app_cannot_draw_over_the_question() {
        let arguments = json!({"id": "1\n2", "k\r": "\u{9b}2K"});
        let question = question(&arguments, Vec::new());
        assert_eq!(question.summary().lines().count(), 1);
        assert_eq!(question.details().lines().count(), 3);
        let shown = question.summary() + &question.details();
        assert!(!shown.contains(['\u{1b}', '\u{202e}', '\u{9b}', '\r']));
    }

    #[test]
    fn only_numbers_of_offers_choose_something() {
        let chosen = |answer, multiple| numbered(answer, 3, multiple, true).chosen;
        assert_eq!(chosen("2", false), [1]);
        assert_eq!(chosen("1, 3 always", true), [0, 2]);
        for refused in ["", "y", "always", "0", "4", "1 2", "1 x"] {
            assert_eq!(
                numbered(refused, 3, false, true).answer,
                Answer::No,
                "{refused}"
            );
        }
        assert_eq!(numbered("1 always", 3, false, true).answer, Answer::Always);
        assert_eq!(numbered("1 always", 3, false, false).answer, Answer::No);
    }

    #[test]
    fn what_does_not_fit_is_said_and_never_a_file() {
        let mut arguments: serde_json::Map<String, Value> =
            (0..50).map(|n| (format!("a{n}"), json!(n))).collect();
        arguments.insert("a".to_owned(), json!("x".repeat(1000)));
        let arguments = Value::Object(arguments);
        let details = question(&arguments, vec![("f", PathBuf::from("/secret"))]).details();
        assert!(details.contains("File f: /secret"), "{details}");
        assert!(details.contains("more characters)"), "{details}");
        assert!(
            details.ends_with("… and 41 more, not shown here"),
            "{details}"
        );
        let files = (0..20).map(|_| ("f", PathBuf::from("/secret"))).collect();
        let details = question(&arguments, files).details();
        assert_eq!(details.matches("/secret").count(), 20, "{details}");
    }
}
