//! The digest that ties a corpus to the Python source it was recorded from.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// SHA-256 over the relative path, length and content of every `.py` and `.json` file, in path
/// order. The same as `source_digest` in `python/recorder.py`.
pub fn digest(package: &Path) -> std::io::Result<String> {
    let mut files = Vec::<PathBuf>::new();
    let mut open = vec![package.to_path_buf()];
    while let Some(directory) = open.pop() {
        for entry in std::fs::read_dir(directory)? {
            let path = entry?.path();
            if path.is_dir() {
                if path.file_name().is_none_or(|n| n != "__pycache__") {
                    open.push(path);
                }
            } else if path.extension().is_some_and(|e| e == "py" || e == "json") {
                files.push(path);
            }
        }
    }
    files.sort();
    let mut hash = Sha256::new();
    for file in files {
        let data = std::fs::read(&file)?;
        let name = file.strip_prefix(package).unwrap_or(&file).to_string_lossy().replace('\\', "/");
        hash.update(format!("{name}\0{}\0", data.len()));
        hash.update(data);
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}
