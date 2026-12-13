//! Request-owned declaration hints from regular pinned blobs admitted by package discovery.
use super::MIB;
use analysis::blob::Blob;
use analysis::tech::DeclarationIndex;
use serde::Deserialize;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, oneshot};
use tokio::time::{Instant, timeout_at};

#[cfg(all(test, target_os = "linux"))]
#[path = "ctags_tests.rs"]
mod tests;

static WORKER: Mutex<()> = Mutex::const_new(());
#[cfg(test)]
pub(super) static ACTIVE_PIDS: std::sync::LazyLock<std::sync::Arc<std::sync::Mutex<Vec<u32>>>> =
    std::sync::LazyLock::new(Default::default);

const INTERACTIVE: &[&str] = &[
    "--_interactive=sandbox",
    "--languages=Rust",
    "--fields=NFKn",
    "--extras=",
    "--sort=no",
];

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error("Ctags discovery budget exhausted")]
    Budget,
    #[error("unexpected Ctags protocol or capabilities")]
    Protocol,
    #[error("Ctags I/O failed")]
    Io(#[from] std::io::Error),
    #[error("malformed Ctags frame")]
    Json(#[from] serde_json::Error),
    #[error("Ctags reaper failed")]
    Reap(#[from] tokio::task::JoinError),
}

pub(super) struct Discovery {
    files: usize,
    input: usize,
    output: usize,
    tags: usize,
    deadline: Instant,
    verified: bool,
}

impl Default for Discovery {
    fn default() -> Self {
        Self {
            files: 96,
            input: 2 * MIB as usize,
            output: 2 * MIB as usize,
            tags: 50_000,
            deadline: Instant::now() + Duration::from_secs(2),
            verified: false,
        }
    }
}

fn charge(left: &mut usize, amount: usize) -> Result<(), Error> {
    *left = left.checked_sub(amount).ok_or(Error::Budget)?;
    Ok(())
}

// The reaper owns admission until wait completes, including when a reader drops its future.
async fn execute<T>(
    bin: &Path,
    args: &[&str],
    exchange: impl AsyncFnOnce(ChildStdin, ChildStdout) -> Result<T, Error>,
) -> Result<T, Error> {
    let permit = WORKER.lock().await;
    let mut child = Command::new("/usr/bin/prlimit")
        .arg(format!("--as={}", 128 * MIB))
        .arg("--")
        .arg(bin)
        .arg("--options=NONE")
        .args(args)
        .env_clear()
        .env("LC_ALL", "C")
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let stdin = child.stdin.take().ok_or(Error::Protocol)?;
    let stdout = child.stdout.take().ok_or(Error::Protocol)?;
    #[cfg(test)]
    let pid = child
        .id()
        .inspect(|id| ACTIVE_PIDS.lock().unwrap().push(*id));
    let (stop, cancelled) = oneshot::channel::<()>();
    let reaper = tokio::spawn(async move {
        let _hold = permit;
        let status = tokio::select! {
            _ = cancelled => {
                let _ = child.start_kill();
                child.wait().await
            }
            status = child.wait() => status,
        };
        #[cfg(test)]
        ACTIVE_PIDS.lock().unwrap().retain(|p| Some(*p) != pid);
        status
    });
    let result = exchange(stdin, stdout).await;
    if result.is_err() {
        let _ = stop.send(());
    }
    let status = reaper.await??;
    let value = result?;
    status.success().then_some(value).ok_or(Error::Protocol)
}

#[derive(Deserialize)]
#[serde(tag = "_type")]
enum Frame {
    #[serde(rename = "program")]
    Program { name: String, version: String },
    #[serde(rename = "error")]
    Error {
        warning: Option<bool>,
        fatal: Option<bool>,
    },
    #[serde(rename = "tag")]
    Tag {
        name: String,
        path: String,
        line: usize,
        kind: String,
    },
    #[serde(rename = "completed")]
    Completed { command: String },
}

impl Discovery {
    async fn frame(
        &mut self,
        reader: &mut BufReader<ChildStdout>,
        buf: &mut Vec<u8>,
    ) -> Result<Frame, Error> {
        buf.clear();
        let size = reader
            .take(self.output as u64 + 1)
            .read_until(b'\n', buf)
            .await?;
        charge(&mut self.output, size)?;
        if buf.last() != Some(&b'\n') {
            return Err(Error::Protocol);
        }
        Ok(serde_json::from_slice(buf)?)
    }

    async fn verify(&mut self, bin: &Path) -> Result<(), Error> {
        execute(bin, &["--list-features"], async |stdin, stdout| {
            drop(stdin);
            let mut out = Vec::new();
            let limit = self.output.min(16 * 1024);
            let size = stdout.take(limit as u64 + 1).read_to_end(&mut out).await?;
            charge(&mut self.output, size)?;
            let features = std::str::from_utf8(&out).map_err(|_| Error::Protocol)?;
            if size > limit
                || !["interactive", "json", "sandbox"].iter().all(|feature| {
                    features
                        .lines()
                        .any(|line| line.split_ascii_whitespace().next() == Some(feature))
                })
            {
                return Err(Error::Protocol);
            }
            Ok(())
        })
        .await
    }

    pub(super) async fn index(
        &mut self,
        bin: &Path,
        paths: &[String],
        blobs: &[Blob],
        index: &mut DeclarationIndex,
    ) -> Result<(), Error> {
        if self.verified && Instant::now() >= self.deadline {
            return Err(Error::Budget);
        }
        let admitted: Vec<_> = paths
            .iter()
            .zip(blobs)
            .filter_map(|(path, blob)| match blob {
                Blob::Content(bytes) if !index.contains_key(path) => Some((path, bytes)),
                _ => None,
            })
            .collect();
        if admitted.is_empty() {
            return Ok(());
        }
        charge(&mut self.files, admitted.len())?;
        for (_, bytes) in &admitted {
            charge(&mut self.input, bytes.len())?;
        }
        let deadline = self.deadline;
        let staged = timeout_at(deadline, async {
            if !self.verified {
                self.verify(bin).await?;
                self.verified = true;
            }
            execute(bin, INTERACTIVE, async |mut stdin, stdout| {
                let mut reader = BufReader::new(stdout);
                let mut buf = Vec::new();
                loop {
                    match self.frame(&mut reader, &mut buf).await? {
                        Frame::Program { name, version }
                            if name == "Universal Ctags" && version == "6.2.1" =>
                        {
                            break;
                        }
                        Frame::Error {
                            warning: Some(true),
                            fatal: None | Some(false),
                        } => {}
                        _ => return Err(Error::Protocol),
                    }
                }
                let mut staged = DeclarationIndex::new();
                for (path, bytes) in admitted {
                    // A fixed virtual Rust filename also covers explicitly attached .inc files.
                    let header = format!(
                        "{{\"command\":\"generate-tags\",\"filename\":\"input.rs\",\"size\":{}}}\n",
                        bytes.len()
                    );
                    stdin.write_all(header.as_bytes()).await?;
                    stdin.write_all(bytes).await?;
                    stdin.flush().await?;
                    let declarations = staged.entry(path.clone()).or_default();
                    let lines = bytes.iter().filter(|&&b| b == b'\n').count() + 1;
                    loop {
                        match self.frame(&mut reader, &mut buf).await? {
                            Frame::Completed { command } if command == "generate-tags" => break,
                            Frame::Error {
                                warning: Some(true),
                                fatal: None | Some(false),
                            } => {}
                            Frame::Tag {
                                name,
                                path,
                                line,
                                kind,
                            } if path == "input.rs"
                                && (1..=lines).contains(&line)
                                && !name.is_empty()
                                && !kind.is_empty() =>
                            {
                                charge(&mut self.tags, 1)?;
                                if matches!(
                                    kind.as_str(),
                                    "function" | "method" | "struct" | "enum" | "union"
                                ) {
                                    declarations.entry(name).or_default().push(line - 1);
                                }
                            }
                            _ => return Err(Error::Protocol),
                        }
                    }
                }
                drop(stdin);
                if reader.read(&mut [0]).await? != 0 {
                    return Err(Error::Protocol);
                }
                Ok(staged)
            })
            .await
        })
        .await
        .map_err(|_| Error::Budget)??;
        if Instant::now() >= deadline {
            return Err(Error::Budget);
        }
        index.extend(staged);
        Ok(())
    }
}
