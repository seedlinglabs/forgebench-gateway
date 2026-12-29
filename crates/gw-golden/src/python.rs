//! The Python gateway as a [`Subject`]. It checks the replayer against the original, and shows
//! that a case holds everything needed to run it again.

use crate::case::{self, Case, End, Reply};
use crate::replay::{Observed, Subject};
use base64::Engine;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

pub struct Python {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    corpus: PathBuf,
}

impl Python {
    /// Start `python/serve.py`. `package_path` is the directory that holds `forgebench_gateway`.
    pub fn start(root: &Path, python_path: &str) -> std::io::Result<Self> {
        let mut child = Command::new("python3")
            .arg("serve.py")
            .current_dir(root.join("python"))
            .env("PYTHONPATH", python_path)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let gone = || std::io::Error::other("no pipe to Python");
        Ok(Self {
            input: child.stdin.take().ok_or_else(gone)?,
            output: BufReader::new(child.stdout.take().ok_or_else(gone)?),
            child,
            corpus: root.join("corpus"),
        })
    }
}

impl Drop for Python {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Subject for Python {
    fn run(&mut self, case: &Case, replies: &[Reply]) -> Result<Observed, String> {
        let chunks: Vec<String> = replies
            .iter()
            .map(|reply| match reply {
                Reply::Fail(_) => "null".to_owned(),
                Reply::Answer { chunks, end, .. } => {
                    debug_assert!(matches!(end, End::Clean | End::Cut | End::Idle));
                    let list: Vec<String> = chunks
                        .iter()
                        .map(|c| {
                            format!("\"{}\"", base64::engine::general_purpose::STANDARD.encode(c))
                        })
                        .collect();
                    format!("[{}]", list.join(","))
                }
            })
            .collect();
        writeln!(self.input, "{{\"id\":\"{}\",\"chunks\":[{}]}}", case.id, chunks.join(","))
            .map_err(|e| e.to_string())?;
        let mut line = String::new();
        self.output.read_line(&mut line).map_err(|e| e.to_string())?;
        if let Some(error) = line.strip_prefix("error ") {
            return Err(error.trim().to_owned());
        }
        let seen = case::parse(&self.corpus, &line).map_err(|e| format!("{e} in {line:.200}"))?;
        Ok(Observed {
            provider: Some(seen.provider.into_iter().map(|e| e.expect).collect()),
            response: Some(seen.response),
            attempts: Some(seen.attempts),
        })
    }
}
