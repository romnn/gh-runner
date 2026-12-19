//! `gh-runner ps`: the running `gh-runner up` answers each connection to a Unix socket in its
//! runtime directory with one JSON [`Snapshot`] of its status and latest messages, then closes
//! it.
//!
//! The socket exists while `up` runs, from right after it takes its lock beside the socket
//! until it returns.
//! The runtime directory is this user's alone, so whatever answers on the socket is this user's
//! `up`.
//! A client reads to the end and decodes one JSON object, so a reply cut short fails to decode
//! instead of showing part of a status.

use crate::records::{self, RecordsError};
use crate::report::Reporter;
use crate::status::Snapshot;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// How long a client may take to read a snapshot before `up` gives up on it.
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);

/// How long the server waits after a failed `accept`, such as when the process has no file
/// descriptor left, before it accepts again.
const ACCEPT_RETRY: Duration = Duration::from_millis(500);

/// Why `gh-runner ps` got no status.
#[derive(Debug, thiserror::Error)]
pub enum PsError {
    /// The runtime directory is missing a safe directory of this user.
    #[error(transparent)]
    RuntimeDirectory(#[from] RecordsError),
    /// Nothing answers on the socket, as no `gh-runner up` runs.
    #[error("no `gh-runner up` answers on {path}")]
    Connect {
        /// The socket.
        path: PathBuf,
        /// The error.
        #[source]
        source: std::io::Error,
    },
    /// Reading from the socket failed.
    #[error("failed to read from the `gh-runner up` on {path}")]
    Read {
        /// The socket.
        path: PathBuf,
        /// The error.
        #[source]
        source: std::io::Error,
    },
    /// The `gh-runner up` on the socket did not answer in time.
    #[error("the `gh-runner up` on {path} did not answer in time")]
    TimedOut {
        /// The socket.
        path: PathBuf,
    },
    /// The reply ended before its snapshot did.
    #[error("the `gh-runner up` on {path} sent an incomplete reply")]
    Incomplete {
        /// The socket.
        path: PathBuf,
    },
    /// The reply is not a snapshot this build reads, as from another version of `gh-runner`.
    #[error(
        "the `gh-runner up` on {path} sent an invalid or unsupported status; it may be another version"
    )]
    Invalid {
        /// The socket.
        path: PathBuf,
        /// The decoding error.
        #[source]
        source: serde_json::Error,
    },
}

impl PsError {
    /// Says in a few words, without the socket's path, why `gh-runner up` gave no status, for
    /// a notice next to its name that must fit one line.
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self {
            Self::RuntimeDirectory(_) => "unusable runtime directory",
            Self::Connect { .. } => "no answer",
            Self::Read { .. } => "reading failed",
            Self::TimedOut { .. } => "no answer in time",
            Self::Incomplete { .. } => "incomplete answer",
            Self::Invalid { .. } => "invalid answer, maybe from another version",
        }
    }
}

/// Asks this user's running `gh-runner up` for its status, connecting and reading within
/// `deadline`.
///
/// Each call checks the runtime directory again, so a directory replaced since an earlier call
/// is refused.
///
/// # Errors
///
/// Returns [`PsError::RuntimeDirectory`] when the runtime directory is not safe to use,
/// [`PsError::Connect`] when no `up` answers, [`PsError::TimedOut`] when it sends no complete
/// reply within `deadline`, [`PsError::Incomplete`] or [`PsError::Invalid`] when the reply is
/// not a whole snapshot, and [`PsError::Read`] when reading fails.
pub async fn read(deadline: Duration) -> Result<Snapshot, PsError> {
    read_from(&records::runtime_directory()?, deadline).await
}

/// Asks the `gh-runner up` whose socket is in `runtime_directory` for its status, as
/// [`read`] does, without checking the directory, which the caller vouches for.
async fn read_from(runtime_directory: &Path, deadline: Duration) -> Result<Snapshot, PsError> {
    use tokio::io::AsyncReadExt as _;

    let path = socket(runtime_directory);
    let exchange = async {
        let mut stream = tokio::net::UnixStream::connect(&path)
            .await
            .map_err(|source| PsError::Connect {
                path: path.clone(),
                source,
            })?;
        let mut reply = Vec::new();
        stream
            .read_to_end(&mut reply)
            .await
            .map_err(|source| PsError::Read {
                path: path.clone(),
                source,
            })?;
        Ok(reply)
    };
    let reply = tokio::time::timeout(deadline, exchange)
        .await
        .unwrap_or_else(|_| Err(PsError::TimedOut { path: path.clone() }))?;
    decode(path, &reply)
}

/// Decodes `reply`, all that came from the socket at `path`, as one snapshot.
fn decode(path: PathBuf, reply: &[u8]) -> Result<Snapshot, PsError> {
    serde_json::from_slice(reply).map_err(|source| {
        if source.is_eof() {
            PsError::Incomplete { path }
        } else {
            PsError::Invalid { path, source }
        }
    })
}

/// Returns the path of the socket in `runtime_directory`.
pub(crate) fn socket(runtime_directory: &Path) -> PathBuf {
    runtime_directory.join("ps.sock")
}

/// The socket `gh-runner up` answers on, which it stops serving and removes when dropped.
#[derive(Debug)]
pub(crate) struct Endpoint {
    path: PathBuf,
    server: tokio::task::AbortHandle,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.server.abort();
        // A socket left behind serves nothing, and the next `up` replaces it.
        std::fs::remove_file(&self.path).ok();
    }
}

/// Serves `reporter`'s status and messages on the socket in `runtime_directory` until the
/// returned endpoint is dropped.
///
/// The caller holds the lock of `up` on that directory, so a socket already there is stale and
/// replaced.
///
/// # Errors
///
/// Returns the error of a socket that cannot be bound.
pub(crate) fn serve(
    runtime_directory: &Path,
    reporter: &Arc<Reporter>,
) -> std::io::Result<Endpoint> {
    use tokio::io::AsyncWriteExt as _;

    let path = socket(runtime_directory);
    match std::fs::remove_file(&path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    let listener = tokio::net::UnixListener::bind(&path)?;
    let server = tokio::spawn({
        let reporter = Arc::clone(reporter);
        async move {
            let mut failing = false;
            loop {
                let mut stream = match listener.accept().await {
                    Ok((stream, _)) => {
                        failing = false;
                        stream
                    }
                    // A failed accept passes, and is reported once until one succeeds.
                    Err(err) => {
                        if !std::mem::replace(&mut failing, true) {
                            reporter.eprint(format!(
                                "`gh-runner ps` cannot accept a connection, trying again: {err}"
                            ));
                        }
                        tokio::time::sleep(ACCEPT_RETRY).await;
                        continue;
                    }
                };
                // The snapshot is a copy, so no lock is held while the client reads.
                let snapshot = reporter.snapshot(Instant::now());
                let Ok(reply) = serde_json::to_vec(&snapshot) else {
                    continue;
                };
                // The server's own task answers one client at a time, each within a deadline,
                // so a client delays neither the scheduling nor the shutdown; one that went
                // away or reads too slowly gets nothing more.
                tokio::time::timeout(WRITE_TIMEOUT, async {
                    stream.write_all(&reply).await?;
                    stream.shutdown().await
                })
                .await
                .ok();
            }
        }
    });
    Ok(Endpoint {
        path,
        server: server.abort_handle(),
    })
}

#[cfg(test)]
mod tests {
    use super::{PsError, WRITE_TIMEOUT, decode, read_from, serve, socket};
    use crate::config::Size;
    use crate::report::Reporter;
    use crate::status::{Phase, PhaseChange, Stage, Status, VmStatus};
    use googletest::prelude::*;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::time::Instant;

    const DEADLINE: Duration = Duration::from_secs(5);

    fn status(now: Instant) -> Status {
        Status {
            stage: Stage::Stopping,
            host: "builder".to_owned(),
            vms: vec![VmStatus {
                name: "gh-runner-a".to_owned(),
                repository: Some("o/r".parse().unwrap()),
                label: None,
                phase: Phase::Running,
                phases: vec![PhaseChange {
                    phase: Phase::Running,
                    at: now - Duration::from_secs(90),
                }],
                job: Some("build".to_owned()),
                job_end: None,
            }],
            reserved_cpus: 2,
            cpu_budget: 8,
            reserved_memory: Size::from_bytes(2 << 30),
            memory_budget: Size::from_bytes(16 << 30),
            queue: Vec::new(),
            rate_limit: None,
            skipped: Vec::new(),
        }
    }

    /// A connection gets one snapshot of the current status and is closed; once the endpoint
    /// is gone, the client reports that nothing answers.
    #[tokio::test]
    async fn a_connection_gets_one_snapshot_and_is_closed() {
        let directory = tempfile::tempdir().unwrap();
        let reporter = Arc::new(Reporter::new());
        reporter.publish(status(Instant::now()));
        reporter.vm_print("gh-runner-a", "job build started");
        // A stale socket from an earlier run is replaced.
        std::fs::write(socket(directory.path()), "").unwrap();
        let endpoint = serve(directory.path(), &reporter).unwrap();

        let snapshot = read_from(directory.path(), DEADLINE).await.unwrap();
        assert_eq!(snapshot.stage, Stage::Stopping);
        assert_eq!(snapshot.vms[0].name, "gh-runner-a");
        assert_eq!(snapshot.vms[0].phase_secs(), 90);
        assert_eq!(snapshot.messages[0].text, "job build started");
        assert_eq!(snapshot.messages[0].vm.as_deref(), Some("gh-runner-a"));

        // Dropping the endpoint is what the test checks.
        // ast-grep-ignore: no-explicit-drop
        drop(endpoint);
        assert!(!socket(directory.path()).exists());
        assert_that!(
            read_from(directory.path(), DEADLINE).await,
            err(matches_pattern!(PsError::Connect { .. }))
        );
    }

    /// An `up` that accepts the connection but never answers, and a socket whose backlog takes
    /// no more connections, both fail the read within its deadline.
    #[tokio::test]
    async fn a_silent_or_full_socket_fails_within_the_deadline() {
        let deadline = Duration::from_millis(300);
        let silent = tempfile::tempdir().unwrap();
        let listener = tokio::net::UnixListener::bind(socket(silent.path())).unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        let full = tempfile::tempdir().unwrap();
        let backlog = tokio::net::UnixSocket::new_stream().unwrap();
        backlog.bind(socket(full.path())).unwrap();
        let _backlog = backlog.listen(1).unwrap();
        let mut queued = Vec::new();
        for _ in 0..16 {
            match tokio::net::UnixStream::connect(socket(full.path())).await {
                Ok(stream) => queued.push(stream),
                Err(_) => break,
            }
        }
        assert!(queued.len() < 16, "a backlog of one took 16 connections");

        for directory in [silent.path(), full.path()] {
            let started = std::time::Instant::now();
            // Bounded here too, so a read that ignores its deadline fails instead of hanging
            let read = tokio::time::timeout(2 * deadline, read_from(directory, deadline))
                .await
                .expect("the read outlived its deadline");
            assert_that!(
                read,
                err(any![
                    matches_pattern!(PsError::TimedOut { .. }),
                    matches_pattern!(PsError::Connect { .. })
                ])
            );
            assert!(started.elapsed() < deadline + Duration::from_millis(200));
        }
        assert_that!(
            tokio::time::timeout(2 * deadline, read_from(silent.path(), deadline))
                .await
                .expect("the read outlived its deadline"),
            err(matches_pattern!(PsError::TimedOut { .. }))
        );
    }

    /// A socket in a directory that does not exist cannot be bound, which is an error.
    #[tokio::test]
    async fn an_unbindable_socket_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing");
        assert!(serve(&missing, &Arc::new(Reporter::new())).is_err());
    }

    /// A reply cut short is incomplete; trailing junk and the plain text of an older
    /// `gh-runner` are not a snapshot this build reads.
    #[test]
    fn only_a_whole_snapshot_decodes() {
        let now = Instant::now();
        let reporter = Reporter::new();
        reporter.publish(status(now));
        let whole = serde_json::to_vec(&reporter.snapshot(now)).unwrap();
        let path = PathBuf::from("ps.sock");
        assert!(decode(path.clone(), &whole).is_ok());

        let cut = &whole[..whole.len() / 2];
        assert_that!(
            decode(path.clone(), cut),
            err(matches_pattern!(PsError::Incomplete { .. }))
        );
        assert_that!(
            decode(path.clone(), b""),
            err(matches_pattern!(PsError::Incomplete { .. }))
        );
        let mut junk = whole.clone();
        junk.extend_from_slice(b"{}");
        assert_that!(
            decode(path.clone(), &junk),
            err(matches_pattern!(PsError::Invalid { .. }))
        );
        assert_that!(
            decode(path, b"gh-runner up: serving\nreserved: 2 of 8 CPUs\n"),
            err(matches_pattern!(PsError::Invalid { .. }))
        );
    }

    /// A client that never reads a snapshot too large for the socket's buffer holds the server
    /// for at most its write deadline: the next client gets its snapshot within about that,
    /// publishing goes on meanwhile, and dropping the endpoint does not wait for the write.
    #[tokio::test]
    async fn a_client_that_never_reads_delays_the_next_by_at_most_the_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let reporter = Arc::new(Reporter::new());
        reporter.publish(status(Instant::now()));
        // 200 messages of 4 KiB, far more than a socket buffers
        for _ in 0..200 {
            reporter.print("x".repeat(4096));
        }
        let endpoint = serve(directory.path(), &reporter).unwrap();

        let _stalled = tokio::net::UnixStream::connect(socket(directory.path()))
            .await
            .unwrap();
        // Let the server accept the stalled client and block on its write.
        tokio::time::sleep(Duration::from_millis(100)).await;
        reporter.publish(status(Instant::now()));

        let started = std::time::Instant::now();
        let snapshot = read_from(directory.path(), DEADLINE).await.unwrap();
        assert_eq!(snapshot.messages.len(), 200);
        // It waited for the stalled write to give up, which shows the write did stall.
        let waited = started.elapsed();
        assert!(
            waited + Duration::from_millis(300) > WRITE_TIMEOUT,
            "{waited:?}"
        );
        assert!(
            waited < WRITE_TIMEOUT + Duration::from_millis(500),
            "{waited:?}"
        );

        // A second stalled client, and the endpoint dropped while its write is pending
        let mut second = tokio::net::UnixStream::connect(socket(directory.path()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = std::time::Instant::now();
        // The test times how long dropping the endpoint takes.
        // ast-grep-ignore: no-explicit-drop
        drop(endpoint);
        assert!(started.elapsed() < Duration::from_millis(100));
        // The pending client's connection is closed: it reads what was written, then the end.
        let mut partial = Vec::new();
        let closed = tokio::time::timeout(
            Duration::from_secs(1),
            tokio::io::AsyncReadExt::read_to_end(&mut second, &mut partial),
        )
        .await;
        assert!(matches!(closed, Ok(Ok(_))), "{closed:?}");
        assert!(serde_json::from_slice::<crate::status::Snapshot>(&partial).is_err());
    }
}
