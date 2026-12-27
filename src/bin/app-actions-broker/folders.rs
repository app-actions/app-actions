//! Waits for changes in the folders where apps are installed.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
use rustix::io::Errno;

/// As many links as Linux follows in one path.
const MOST_LINKS: usize = 40;

/// What matters in a watched folder: some names, or everything in it.
#[derive(Debug, PartialEq, Eq)]
enum Interest {
    Names(BTreeSet<OsString>),
    Everything,
}

/// One set of watches. It holds for the folders as they were when it was made: after a
/// change, make another.
#[derive(Debug)]
pub(crate) struct Watches {
    inotify: OwnedFd,
    interests: HashMap<i32, Interest>,
}

impl Watches {
    pub(crate) fn new(folders: impl IntoIterator<Item = PathBuf>) -> io::Result<Self> {
        let inotify = inotify::init(CreateFlags::CLOEXEC)?;
        let changes = WatchFlags::CREATE
            | WatchFlags::DELETE
            | WatchFlags::MOVED_FROM
            | WatchFlags::MOVED_TO
            | WatchFlags::CLOSE_WRITE
            | WatchFlags::DELETE_SELF
            | WatchFlags::MOVE_SELF
            | WatchFlags::ONLYDIR;
        let mut interests = HashMap::new();
        for (folder, interest) in interests_of(folders) {
            match inotify::add_watch(&inotify, &folder, changes) {
                Ok(watch) => {
                    interests.insert(watch, interest);
                }
                Err(Errno::NOENT | Errno::NOTDIR | Errno::ACCESS) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(Self { inotify, interests })
    }

    /// Waits until something changes in the folders, or in the links that lead to them.
    pub(crate) fn wait(&self) -> io::Result<()> {
        let mut buffer = [MaybeUninit::uninit(); 4096];
        let mut changes = inotify::Reader::new(&self.inotify, &mut buffer);
        loop {
            let change = match changes.next() {
                Ok(change) => change,
                Err(Errno::INTR) => continue,
                Err(error) => return Err(error.into()),
            };
            // Without a name, it happened to the folder itself or the queue overflowed.
            let matters = match (self.interests.get(&change.wd()), change.file_name()) {
                (Some(Interest::Names(names)), Some(name)) => {
                    names.contains(OsStr::from_bytes(name.to_bytes()))
                }
                _ => true,
            };
            if matters {
                return Ok(());
            }
        }
    }
}

/// The folders to watch, where they really are, and those that hold a link on the way or
/// the first part that is missing. Some systems replace a link instead of the files.
fn interests_of(folders: impl IntoIterator<Item = PathBuf>) -> BTreeMap<PathBuf, Interest> {
    let mut interests = BTreeMap::new();
    for folder in folders {
        if let Some(real) = follow(&folder, &mut interests) {
            interests.insert(real, Interest::Everything);
        }
    }
    interests
}

/// Where `folder` really is, unless a part of it is missing.
fn follow(folder: &Path, interests: &mut BTreeMap<PathBuf, Interest>) -> Option<PathBuf> {
    let parts = |path: &Path| -> Vec<OsString> {
        let parts = path.components().rev();
        parts.map(|part| part.as_os_str().to_owned()).collect()
    };
    let mut real = PathBuf::from("/");
    let mut left = parts(folder);
    let mut links = 0;
    while let Some(part) = left.pop() {
        match Path::new(&part).components().next() {
            Some(Component::Normal(_)) => {}
            Some(Component::ParentDir) => {
                real.pop();
                continue;
            }
            Some(Component::RootDir) => {
                real = PathBuf::from("/");
                continue;
            }
            _ => continue,
        }
        let next = real.join(&part);
        let link = match fs::symlink_metadata(&next) {
            Ok(data) if !data.is_symlink() => {
                real = next;
                continue;
            }
            Ok(_) => fs::read_link(&next).ok(),
            Err(_) => None,
        };
        let interest = interests
            .entry(real.clone())
            .or_insert_with(|| Interest::Names(BTreeSet::new()));
        if let Interest::Names(names) = interest {
            names.insert(part);
        }
        links += 1;
        if links > MOST_LINKS {
            return None;
        }
        left.extend(parts(&link?));
    }
    Some(real)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    /// The changes seen in `folder`, from now on.
    fn watch(folder: PathBuf) -> mpsc::Receiver<()> {
        let watches = Watches::new([folder]).unwrap();
        let (sender, changes) = mpsc::channel();
        std::thread::spawn(move || {
            watches.wait().unwrap();
            let _ = sender.send(());
        });
        changes
    }

    fn assert_seen(changes: &mpsc::Receiver<()>) {
        let seen = changes.recv_timeout(Duration::from_secs(10));
        seen.expect("the change was not seen");
    }

    fn assert_quiet(changes: &mpsc::Receiver<()>) {
        let seen = changes.recv_timeout(Duration::from_millis(200));
        assert!(seen.is_err(), "a change that does not matter");
    }

    #[test]
    fn a_file_written_or_removed_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.desktop");
        let changes = watch(dir.path().to_owned());
        assert_quiet(&changes);
        fs::write(&file, "").unwrap();
        assert_seen(&changes);
        let changes = watch(dir.path().to_owned());
        fs::remove_file(&file).unwrap();
        assert_seen(&changes);
    }

    #[test]
    fn a_folder_that_does_not_exist_yet_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let changes = watch(dir.path().join("share/applications"));
        fs::write(dir.path().join("other"), "").unwrap();
        assert_quiet(&changes);
        fs::create_dir(dir.path().join("share")).unwrap();
        assert_seen(&changes);
    }

    #[test]
    fn a_link_that_points_elsewhere_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        for version in ["1", "2"] {
            fs::create_dir_all(dir.path().join(version).join("applications")).unwrap();
        }
        // The first link is relative and leads to the one that is replaced.
        symlink("1", dir.path().join("current")).unwrap();
        fs::create_dir(dir.path().join("share")).unwrap();
        symlink("../current", dir.path().join("share/system")).unwrap();
        let changes = watch(dir.path().join("share/system/applications"));
        symlink("2", dir.path().join("next")).unwrap();
        assert_quiet(&changes);
        fs::rename(dir.path().join("next"), dir.path().join("current")).unwrap();
        assert_seen(&changes);
    }

    #[test]
    fn links_in_a_circle_end() {
        let dir = tempfile::tempdir().unwrap();
        symlink("b", dir.path().join("a")).unwrap();
        symlink("a", dir.path().join("b")).unwrap();
        assert_eq!(follow(&dir.path().join("a"), &mut BTreeMap::new()), None);
    }
}
