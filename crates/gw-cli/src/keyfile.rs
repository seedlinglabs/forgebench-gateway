//! The private file that receives a new credential. Nothing else ever does.

use crate::paths::{parent, resolve, same_file};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use caseless::Caseless;
use rustix::fs::{AtFlags, Mode, OFlags};
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::path::Path;
use unicode_normalization::UnicodeNormalization;

/// `None` means "failed" without a reason that is safe or useful to print.
pub(crate) type Failure = Option<&'static str>;

fn silent<E>(_: E) -> Failure {
    None
}

/// A new key in a new file. The file stays unless [`KeyFile::remove`] is called: after an
/// interrupted write to the registry it may hold a key that is already valid.
pub(crate) struct KeyFile {
    directory: OwnedFd,
    name: OsString,
    created: (u64, u64),
    /// The credential.
    pub key: String,
}

impl KeyFile {
    pub fn create(path: &Path) -> Result<Self, Failure> {
        let mut random = [0; 32];
        getrandom::fill(&mut random).map_err(silent)?;
        let key = URL_SAFE_NO_PAD.encode(random);
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let directory = rustix::fs::open(parent(path), flags, Mode::empty()).map_err(silent)?;
        let name = path.components().next_back().map(|part| part.as_os_str().to_owned());
        let name = name.filter(|name| name != "/").unwrap_or_default();
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        let mode = Mode::RUSR | Mode::WUSR;
        let file = match rustix::fs::openat(&directory, &name, flags, mode) {
            Ok(file) => File::from(file),
            Err(Errno::EXIST) => return Err(Some("The key output file already exists.")),
            Err(_) => return Err(None),
        };
        let info = rustix::fs::fstat(&file).map_err(silent)?;
        let created = identity(&info);
        let made = Self { directory, name, created, key };
        match made.fill(file) {
            Ok(()) => Ok(made),
            Err(_) => Err(made.remove(None)),
        }
    }

    fn fill(&self, mut file: File) -> std::io::Result<()> {
        // The umask can only have removed permissions.
        rustix::fs::fchmod(&file, Mode::RUSR | Mode::WUSR)?;
        file.write_all(self.key.as_bytes())?;
        file.sync_all()?;
        drop(file);
        Ok(rustix::fs::fsync(&self.directory)?)
    }

    /// Remove the file after `cause`, unless another file has taken its name.
    pub fn remove(self, cause: Failure) -> Failure {
        let removed =
            match rustix::fs::statat(&self.directory, &self.name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(info) if identity(&info) == self.created => {
                    rustix::fs::unlinkat(&self.directory, &self.name, AtFlags::empty())
                }
                Ok(_) => Ok(()),
                Err(error) => Err(error),
            };
        match removed {
            Ok(()) | Err(Errno::NOENT) => cause,
            Err(_) => Some("Could not remove the key output file after failure."),
        }
    }
}

#[allow(clippy::unnecessary_cast, clippy::useless_conversion)] // The types differ by system.
fn identity(info: &rustix::fs::Stat) -> (u64, u64) {
    (info.st_dev as u64, info.st_ino as u64)
}

/// The output must not be the registry or a side file that SQLite creates and removes. Some file
/// systems ignore case or Unicode form, so the names are compared without either.
pub(crate) fn check_output(db: &Path, output: &Path) -> Result<(), Failure> {
    let (db, output) = (resolve(db).map_err(silent)?, resolve(output).map_err(silent)?);
    let folded = |path: &Path| -> String {
        let name = path.file_name().unwrap_or(OsStr::new("")).to_string_lossy();
        name.nfc().default_case_fold().collect()
    };
    let (name, target) = (folded(&db), folded(&output));
    let reserved = ["", "-wal", "-shm", "-journal"];
    let reserved = target.strip_prefix(&name).is_some_and(|rest| reserved.contains(&rest));
    if reserved && same_file(parent(&output), parent(&db)).map_err(silent)? {
        return Err(Some("The key output path belongs to the SQLite registry."));
    }
    Ok(())
}
