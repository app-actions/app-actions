//! Saves the files an action returns. Their names and content are the app's choice.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Seek};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::PassedFile;

/// For all the files of one result.
const MOST_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MOST_COPIES: u32 = 1000;
/// Leaves room for a number within the 255 bytes most file systems allow.
const LONGEST_STEM: usize = 200;
const LONGEST_EXTENSION: usize = 20;

#[derive(Debug, thiserror::Error)]
#[error("“{name}” was not saved: {source}")]
pub struct SaveError {
    name: String,
    source: io::Error,
}

/// Copies every file into `folder` and returns the paths, or leaves none of them.
///
/// A copy never replaces a file, is readable only by its owner and cannot be executed.
///
/// # Errors
///
/// When the folder or a copy cannot be written, or the files are too large.
pub async fn save(files: Vec<PassedFile>, folder: PathBuf) -> Result<Vec<PathBuf>, SaveError> {
    tokio::task::spawn_blocking(move || save_within(files, &folder, MOST_BYTES))
        .await
        .map_err(|error| SaveError {
            name: "files".to_owned(),
            source: error.into(),
        })?
}

fn save_within(
    files: Vec<PassedFile>,
    folder: &Path,
    mut room: u64,
) -> Result<Vec<PathBuf>, SaveError> {
    let mut saved = Vec::new();
    for (name, _, file) in files {
        let name = safe_name(&name);
        match copy(File::from(OwnedFd::from(file)), &name, folder, room) {
            Ok((path, size)) => {
                saved.push(path);
                room -= size;
            }
            Err(source) => {
                for path in saved {
                    discard(&path);
                }
                return Err(SaveError { name, source });
            }
        }
    }
    Ok(saved)
}

fn copy(mut from: File, name: &str, folder: &Path, room: u64) -> io::Result<(PathBuf, u64)> {
    let too_large = || io::Error::new(io::ErrorKind::FileTooLarge, "it is too large");
    if from.metadata()?.len() > room {
        return Err(too_large());
    }
    // The app may have left its position anywhere.
    from.rewind()?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)?;
    let (mut to, path) = create(name, folder)?;
    // The file may grow while it is read.
    let copied = io::copy(&mut from.take(room.saturating_add(1)), &mut to).and_then(|size| {
        if size > room {
            Err(too_large())
        } else {
            Ok(size)
        }
    });
    match copied {
        Ok(size) => Ok((path, size)),
        Err(error) => {
            discard(&path);
            Err(error)
        }
    }
}

fn discard(path: &Path) {
    if let Err(error) = fs::remove_file(path) {
        eprintln!("{} was left behind: {error}", path.display());
    }
}

/// Creates `name`, or `name (1)` and so on when it exists.
fn create(name: &str, folder: &Path) -> io::Result<(File, PathBuf)> {
    let (stem, extension) = split(name);
    for copy in 0..MOST_COPIES {
        let path = folder.join(match copy {
            0 => name.to_owned(),
            _ => format!("{stem} ({copy}){extension}"),
        });
        // It does not follow a link either.
        let created = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path);
        match created {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "too many files have that name",
    ))
}

/// The extension keeps its dot. One that is too long is part of the stem.
fn split(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 && name.len() - dot <= LONGEST_EXTENSION => name.split_at(dot),
        _ => (name, ""),
    }
}

/// A name with no folder that is not hidden, reads as an option or misleads the eye.
fn safe_name(name: &str) -> String {
    let last = name.rsplit('/').next().unwrap_or_default();
    let shown: String = last
        .chars()
        .map(|letter| match letter {
            '\\'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}' => '_',
            letter if letter.is_control() => '_',
            letter => letter,
        })
        .collect();
    let shown = shown
        .trim_start_matches(|letter: char| letter.is_whitespace() || ".-".contains(letter))
        .trim_end();
    let (stem, extension) = split(shown);
    let mut short = String::new();
    for letter in stem.chars() {
        if short.len() + letter.len_utf8() > LONGEST_STEM {
            break;
        }
        short.push(letter);
    }
    if short.is_empty() {
        short.push_str("file");
    }
    short + extension
}

/// The person's folder for downloads, in their language.
#[must_use]
pub fn downloads() -> Option<PathBuf> {
    let home = std::env::home_dir()?;
    let chosen = xdg::BaseDirectories::new()
        .get_config_home()
        .and_then(|config| fs::read_to_string(config.join("user-dirs.dirs")).ok())
        .and_then(|folders| download_folder(&folders, &home));
    Some(chosen.unwrap_or_else(|| home.join("Downloads")))
}

/// Reads the format of `xdg-user-dirs`: an absolute path or one in `$HOME`.
fn download_folder(folders: &str, home: &Path) -> Option<PathBuf> {
    let value = folders
        .lines()
        .find_map(|line| line.trim().strip_prefix("XDG_DOWNLOAD_DIR="))?
        .trim()
        .strip_prefix('"')?
        .strip_suffix('"')?;
    let mut path = String::new();
    let mut letters = value.chars();
    while let Some(letter) = letters.next() {
        path.push(if letter == '\\' {
            letters.next()?
        } else {
            letter
        });
    }
    match path.strip_prefix("$HOME") {
        Some("") => Some(home.to_owned()),
        Some(inside) => Some(home.join(inside.strip_prefix('/')?)),
        None => Some(PathBuf::from(path)).filter(|path| path.is_absolute()),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    fn returned(name: &str, text: &str) -> PassedFile {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(text.as_bytes()).unwrap();
        (name.into(), "text/plain".into(), OwnedFd::from(file).into())
    }

    #[test]
    fn a_name_cannot_leave_the_folder_hide_or_mislead() {
        for (name, safe) in [
            ("notes.txt", "notes.txt"),
            ("Año nuevo.pdf", "Año nuevo.pdf"),
            ("../../.bashrc", "bashrc"),
            ("/etc/passwd", "passwd"),
            ("-rf", "rf"),
            ("a\nb\\c.txt", "a_b_c.txt"),
            ("photo\u{202e}gpj.exe", "photo_gpj.exe"),
            ("..", "file"),
            ("folder/", "file"),
            ("", "file"),
        ] {
            assert_eq!(safe_name(name), safe, "{name:?}");
        }
        let long = safe_name(&format!("{}.pdf", "ñ".repeat(300)));
        assert_eq!(long.len(), LONGEST_STEM + 4);
        assert!(long.ends_with("ñ.pdf"));
        assert_eq!(
            safe_name(&format!("a.{}", "b".repeat(300))).len(),
            LONGEST_STEM
        );
    }

    #[test]
    fn a_copy_replaces_nothing_follows_no_link_and_cannot_be_executed() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("new");
        let target = dir.path().join("target");
        fs::create_dir(&folder).unwrap();
        symlink(&target, folder.join("a.txt")).unwrap();
        let files = vec![returned("a.txt", "one"), returned("x/a.txt", "two")];
        let saved = save_within(files, &folder, 6).unwrap();
        assert_eq!(saved, [folder.join("a (1).txt"), folder.join("a (2).txt")]);
        // Each was left at its end by whoever wrote it.
        assert_eq!(fs::read_to_string(&saved[0]).unwrap(), "one");
        assert_eq!(fs::read_to_string(&saved[1]).unwrap(), "two");
        let mode = fs::metadata(&saved[0]).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!target.exists());
    }

    #[test]
    fn files_that_are_too_large_together_leave_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let files = vec![returned("a", "one"), returned("b", "two")];
        let error = save_within(files, dir.path(), 5).unwrap_err();
        assert!(error.to_string().contains("“b”"), "{error}");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        // It says it is empty and never ends.
        let endless = File::open("/dev/zero").unwrap();
        assert!(copy(endless, "c", dir.path(), 5).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn the_folder_for_downloads_is_the_one_the_person_chose() {
        let home = Path::new("/home/ana");
        for (line, folder) in [
            (
                r#"XDG_DOWNLOAD_DIR="$HOME/Descargas""#,
                "/home/ana/Descargas",
            ),
            (
                r#"XDG_DOWNLOAD_DIR="/data/my \"own\"""#,
                r#"/data/my "own""#,
            ),
            (r#"XDG_DOWNLOAD_DIR="$HOME/""#, "/home/ana/"),
        ] {
            let folders = format!("# comment\nXDG_MUSIC_DIR=\"$HOME/M\"\n{line}\n");
            assert_eq!(
                download_folder(&folders, home),
                Some(PathBuf::from(folder)),
                "{line}"
            );
        }
        for line in ["", r#"XDG_DOWNLOAD_DIR="relative""#, "XDG_DOWNLOAD_DIR=/x"] {
            assert_eq!(download_folder(line, home), None, "{line}");
        }
    }
}
