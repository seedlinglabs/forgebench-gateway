//! Paths and file checks as Python's `pathlib` and the gateway's policy make them.

use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// Linux stops at 40.
const MAX_LINKS: usize = 40;

/// No `.`, no repeated or trailing slash.
pub(crate) fn tidy(path: &Path) -> PathBuf {
    path.components().collect()
}

/// Owned by this user, and closed to everyone else.
pub(crate) fn is_private(info: &Metadata) -> bool {
    info.uid() == rustix::process::geteuid().as_raw() && info.mode() & 0o077 == 0
}

/// The directory that holds `path`.
pub(crate) fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or(path)
}

/// True for a private directory, which may be reached through a link.
pub(crate) fn is_private_directory(path: &Path) -> io::Result<bool> {
    let info = fs::metadata(path)?;
    Ok(info.is_dir() && is_private(&info))
}

/// True for a private regular file that isn't a link.
pub(crate) fn is_private_file(path: &Path) -> io::Result<bool> {
    let info = fs::symlink_metadata(path)?;
    Ok(info.is_file() && is_private(&info))
}

pub(crate) fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// Python's `Path.is_file()`. Only a path that can't exist is `false`. Other trouble is an error.
pub(crate) fn is_file(path: &Path) -> io::Result<bool> {
    use rustix::io::Errno;
    match fs::metadata(path) {
        Ok(info) => Ok(info.is_file()),
        Err(error) => match Errno::from_io_error(&error) {
            Some(Errno::NOENT | Errno::NOTDIR | Errno::BADF | Errno::LOOP) => Ok(false),
            _ => Err(error),
        },
    }
}

/// Python's `Path.resolve()`: follow links as far as the path exists, then keep the rest.
pub(crate) fn resolve(path: &Path) -> io::Result<PathBuf> {
    let mut done = PathBuf::from("/");
    let mut rest = pieces(path);
    let mut links = 0;
    while let Some(piece) = rest.pop() {
        if piece.as_os_str() == ".." {
            done.pop();
            continue;
        }
        let next = done.join(&piece);
        match fs::read_link(&next) {
            Ok(target) => {
                links += 1;
                if links > MAX_LINKS {
                    return Err(io::Error::other("Too many links"));
                }
                if target.is_absolute() {
                    done = PathBuf::from("/");
                }
                rest.extend(pieces(&target));
            }
            Err(_) => done = next,
        }
    }
    Ok(done)
}

/// The names in a path, last one first.
fn pieces(path: &Path) -> Vec<PathBuf> {
    let names = path.components().rev();
    names
        .filter(|part| matches!(part, Component::Normal(_) | Component::ParentDir))
        .map(|part| PathBuf::from(part.as_os_str()))
        .collect()
}

/// True if both names are one directory.
pub(crate) fn same_file(one: &Path, other: &Path) -> io::Result<bool> {
    let (one, other) = (fs::metadata(one)?, fs::metadata(other)?);
    Ok((one.dev(), one.ino()) == (other.dev(), other.ino()))
}
