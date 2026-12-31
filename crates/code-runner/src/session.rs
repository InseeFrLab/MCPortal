//! One session: a worker process of its own, its relay, and its end.
//!
//! Whatever ends a session, the order is the same: the worker is killed and reaped, then what it
//! left behind ([`crate::sweep`]), the line is logged, the permit is released, and only then the
//! stream ends. So a free permit means that the worker is dead, and a client that saw its stream
//! end finds the place free. The processes that an escaped worker started are gone too, but only as
//! far as the sweep can: it is bounded in time, and exists only in the binary, on Linux.
//!
//! All this needs the runner to be alive. If it is killed by SIGKILL, a worker that is computing
//! can outlive it; in a container, the kernel kills everything with the main process.
//!
//! The worker's standard error is discarded. A panic message can quote the script or a tool
//! result, and nothing tells it apart from a harmless line. The exit code is logged instead, and
//! Monty also reports a panic to the client, in the protocol.

use std::{
    io,
    path::Path,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Context;
use bytes::Bytes;
use monty_proto::grpc::Cause;
use monty_types::OOM_EXIT_CODE;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{OwnedSemaphorePermit, mpsc},
    time::{sleep, timeout},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Code, Status, Streaming};

use crate::sweep::Workers;

/// Time left to a worker that closed a pipe to exit by itself, so that its exit code is known.
const EXIT_GRACE: Duration = Duration::from_secs(2);

/// Time left to the worker to answer the startup check.
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// The worker binary, always launched with an empty environment and never through a shell.
fn worker_command(bin: &Path) -> Command {
    let mut command = Command::new(bin);
    command
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Ctrl-C in a terminal signals the whole group: only the runner must receive it, to drain.
        .process_group(0)
        .kill_on_drop(true);
    command
}

/// Runs `<bin> --version`: fails if the worker cannot be executed (missing file, permissions,
/// architecture, libraries), so that the runner does not start only to refuse every script.
pub async fn check_worker(bin: &Path) -> anyhow::Result<()> {
    let status = timeout(CHECK_TIMEOUT, worker_command(bin).arg("--version").status())
        .await
        .with_context(|| format!("--monty-bin {}: no answer", bin.display()))?
        .with_context(|| format!("--monty-bin {}: cannot be executed", bin.display()))?;
    anyhow::ensure!(
        status.success(),
        "--monty-bin {}: `--version` failed ({status})",
        bin.display()
    );
    Ok(())
}

/// Logs the one line of a stream, admitted or not. It must never carry message content.
pub(crate) fn log(outcome: &str, duration: Duration, exit_code: Option<i32>) {
    let duration_ms = duration.as_millis() as u64;
    tracing::info!(outcome, duration_ms, exit_code, "session");
}

/// A running worker and the permit it occupies.
pub(crate) struct Session {
    // Dropped in this order if the task is itself dropped (runtime shutdown): kill, then release.
    child: Child,
    permit: OwnedSemaphorePermit,
    pid: u32,
    workers: Arc<Workers>,
    stdin: ChildStdin,
    stdout: ChildStdout,
    started: Instant,
}

impl Session {
    /// Launches a worker for a script.
    pub(crate) fn launch(
        bin: &Path,
        workers: Arc<Workers>,
        permit: OwnedSemaphorePermit,
    ) -> io::Result<Self> {
        let started = Instant::now();
        let mut command = worker_command(bin);
        command
            .arg("subprocess")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let (mut child, pid) = workers.spawn(&mut command)?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(io::Error::other("worker without pipes"));
        };
        Ok(Self {
            child,
            permit,
            pid,
            workers,
            stdin,
            stdout,
            started,
        })
    }

    /// Relays in the background until the session ends: `limit` is its longest life, `max_len`
    /// the largest message, in both directions. Returns the stream sent to the client.
    pub(crate) fn start(
        self,
        inbound: Streaming<Bytes>,
        limit: Duration,
        max_len: u32,
    ) -> ReceiverStream<Result<Bytes, Status>> {
        // One slot for a frame (up to `max_len`), one reserved for the final status: sending
        // that one never waits, even for a client that stopped reading.
        let (frames, outbound) = mpsc::channel(2);
        let last = frames.clone().try_reserve_owned().ok();
        tokio::spawn(async move {
            let status = self.run(inbound, frames, limit, max_len).await;
            if let (Some(last), Some(status)) = (last, status) {
                last.send(Err(status));
            }
        });
        ReceiverStream::new(outbound)
    }

    /// Runs the session to its end, worker dead and permit released. Returns the status to end
    /// the stream with, if it is not a plain end.
    async fn run(
        mut self,
        inbound: Streaming<Bytes>,
        frames: mpsc::Sender<Result<Bytes, Status>>,
        limit: Duration,
        max_len: u32,
    ) -> Option<Status> {
        // The limit covers the whole exchange, a blocked send and the wait for an exit included.
        let end = tokio::select! {
            end = write_requests(self.stdin, inbound) => end,
            end = relay_frames(self.stdout, &frames, &mut self.child, max_len) => end,
            () = frames.closed() => End::Disconnected,
            () = sleep(limit) => End::SessionTimeout,
        };

        // Fails if the worker has already been reaped. `wait` returns only once it is gone.
        let _ = self.child.kill().await;
        if let Err(error) = self.child.wait().await {
            tracing::error!(%error, "cannot wait for the worker");
        }
        // In this order: until it is reaped, a sweep of another session must not touch the worker;
        // and what it started becomes a child of the runner only when it dies.
        self.workers.reaped(self.pid);
        self.workers.sweep().await;
        let exit_code = match end {
            End::WorkerExited(code) => code,
            End::OutOfMemory => Some(OOM_EXIT_CODE),
            _ => None,
        };
        log(end.outcome(), self.started.elapsed(), exit_code);
        drop(self.permit);
        end.status()
    }
}

/// Why a session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// The client closed its side: the normal end, or a script it gave up on.
    Closed,
    /// The stream was reset or the connection lost.
    Disconnected,
    /// The client announced a message over the limit.
    RequestTooLarge,
    /// The worker announced a frame over the limit.
    FrameTooLarge,
    /// The worker ended by itself, with this exit code if it is known.
    WorkerExited(Option<i32>),
    /// The worker exceeded its memory limit.
    OutOfMemory,
    /// The session outlived its limit.
    SessionTimeout,
}

impl End {
    /// Value of `outcome` in the logs.
    fn outcome(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Disconnected => "disconnected",
            Self::FrameTooLarge => "frame_too_large",
            Self::WorkerExited(_) => "worker_exited",
            Self::RequestTooLarge => Cause::ProtocolViolation.as_str(),
            Self::OutOfMemory => Cause::OutOfMemory.as_str(),
            Self::SessionTimeout => Cause::SessionTimeout.as_str(),
        }
    }

    /// Status that ends the stream. `None` is a plain end: the client asked for it, or treats it
    /// as a crashed worker.
    fn status(self) -> Option<Status> {
        match self {
            // The same cause both ways: the only one that no other end of session uses, and
            // monty-pool passes it on with the message. It turns `OutOfMemory` into a
            // `MemoryError` about the worker's memory, which would be false.
            Self::RequestTooLarge => {
                Some(Cause::ProtocolViolation.status("message from the client too large"))
            }
            Self::FrameTooLarge => {
                Some(Cause::ProtocolViolation.status("message from the worker too large"))
            }
            Self::OutOfMemory => {
                Some(Cause::OutOfMemory.status("worker exceeded its memory limit"))
            }
            Self::SessionTimeout => Some(Cause::SessionTimeout.status("session timeout")),
            _ => None,
        }
    }
}

/// Client to worker, until the client leaves or the worker stops reading.
async fn write_requests(mut stdin: ChildStdin, mut inbound: Streaming<Bytes>) -> End {
    loop {
        let message = match inbound.message().await {
            Ok(Some(message)) => message,
            Ok(None) => return End::Closed,
            // Raised by tonic from the announced length, before it allocates.
            Err(status) if status.code() == Code::OutOfRange => return End::RequestTooLarge,
            Err(_) => return End::Disconnected,
        };
        // Already bounded by tonic.
        let Ok(len) = u32::try_from(message.len()) else {
            return End::RequestTooLarge;
        };
        let written = async {
            stdin.write_all(&len.to_le_bytes()).await?;
            stdin.write_all(&message).await
        };
        if written.await.is_err() {
            // The worker is dying: its last frames and its exit code come from the other
            // direction, which ends the session first unless the worker hangs.
            sleep(EXIT_GRACE).await;
            return End::WorkerExited(None);
        }
    }
}

/// Worker to client, until the worker ends.
async fn relay_frames(
    mut stdout: ChildStdout,
    frames: &mpsc::Sender<Result<Bytes, Status>>,
    child: &mut Child,
    max_len: u32,
) -> End {
    loop {
        match read_frame(&mut stdout, max_len).await {
            Ok(Some(frame)) => {
                if frames.send(Ok(frame)).await.is_err() {
                    return End::Disconnected;
                }
            }
            Ok(None) => return End::FrameTooLarge,
            // End of the output, possibly in the middle of a frame.
            Err(_) => {
                let status = timeout(EXIT_GRACE, child.wait()).await;
                let code = status.ok().and_then(Result::ok).and_then(|s| s.code());
                return if code == Some(OOM_EXIT_CODE) {
                    End::OutOfMemory
                } else {
                    End::WorkerExited(code)
                };
            }
        }
    }
}

/// Reads a frame, or returns `None` if its announced length exceeds `max_len`: nothing is
/// allocated for it then.
async fn read_frame(
    input: &mut (impl AsyncRead + Unpin),
    max_len: u32,
) -> io::Result<Option<Bytes>> {
    let len = input.read_u32_le().await?;
    if len > max_len {
        return Ok(None);
    }
    let mut frame = vec![0; len as usize];
    input.read_exact(&mut frame).await?;
    Ok(Some(frame.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_is_read_whole() {
        let mut input: &[u8] = b"\x03\0\0\0abc\0\0\0\0";
        // The limit itself is allowed.
        assert_eq!(read_frame(&mut input, 3).await.unwrap().unwrap(), "abc");
        assert_eq!(read_frame(&mut input, 3).await.unwrap().unwrap(), "");
        assert!(read_frame(&mut input, 3).await.is_err());
    }

    #[tokio::test]
    async fn oversize_frame_is_refused_from_its_header() {
        // Only the header is there: reading or allocating the body would fail or block.
        for len in [4, u32::MAX] {
            let mut input: &[u8] = &len.to_le_bytes();
            assert!(read_frame(&mut input, 3).await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn worker_that_cannot_be_executed_is_refused() {
        let not_executable = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        for bin in [not_executable, env!("CARGO_MANIFEST_DIR"), "/nonexistent"] {
            let error = check_worker(Path::new(bin)).await.unwrap_err();
            assert!(
                error.to_string().contains("cannot be executed"),
                "{error:#}"
            );
        }
        let workers = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/workers");
        let error = check_worker(&workers.join("failure.sh")).await.unwrap_err();
        assert!(error.to_string().contains("failed"), "{error:#}");
        check_worker(&workers.join("echo.sh")).await.unwrap();
    }
}
