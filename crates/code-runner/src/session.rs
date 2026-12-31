//! One session: a worker process of its own, its relay, and its end.
//!
//! Whatever ends a session, the order is the same: the worker is killed and reaped, the line is
//! logged, the permit is released, and only then the stream ends. So a permit never covers for a
//! process that still runs, and a client that saw its stream end finds the place free.
//!
//! The worker's standard error is discarded. A panic message can quote the script or a tool
//! result, and nothing tells it apart from a harmless line. The exit code is logged instead, and
//! Monty also reports a panic to the client, in the protocol.

use std::{
    io,
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::Context;
use bytes::Bytes;
use monty_proto::{MAX_FRAME_LEN, grpc::Cause};
use monty_types::OOM_EXIT_CODE;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{OwnedSemaphorePermit, mpsc},
    time::{sleep, timeout},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Code, Status, Streaming};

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
    stdin: ChildStdin,
    stdout: ChildStdout,
    started: Instant,
}

impl Session {
    /// Launches a worker for a script.
    pub(crate) fn launch(bin: &Path, permit: OwnedSemaphorePermit) -> io::Result<Self> {
        let started = Instant::now();
        let mut child = worker_command(bin)
            .arg("subprocess")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(io::Error::other("worker without pipes"));
        };
        Ok(Self {
            child,
            permit,
            stdin,
            stdout,
            started,
        })
    }

    /// Relays in the background until the session ends. Returns the stream sent to the client.
    pub(crate) fn start(
        self,
        inbound: Streaming<Bytes>,
        limit: Duration,
    ) -> ReceiverStream<Result<Bytes, Status>> {
        // One slot for a frame (up to MAX_FRAME_LEN), one reserved for the final status: sending
        // that one never waits, even for a client that stopped reading.
        let (frames, outbound) = mpsc::channel(2);
        let last = frames.clone().try_reserve_owned().ok();
        tokio::spawn(async move {
            let status = self.run(inbound, frames, limit).await;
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
    ) -> Option<Status> {
        // The limit covers the whole exchange, a blocked send and the wait for an exit included.
        let end = tokio::select! {
            end = write_requests(self.stdin, inbound) => end,
            end = relay_frames(self.stdout, &frames, &mut self.child) => end,
            () = frames.closed() => End::Disconnected,
            () = sleep(limit) => End::SessionTimeout,
        };

        // Fails if the worker has already been reaped. `wait` returns only once it is gone.
        let _ = self.child.kill().await;
        if let Err(error) = self.child.wait().await {
            tracing::error!(%error, "cannot wait for the worker");
        }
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
    /// The client announced a message over [`MAX_FRAME_LEN`].
    RequestTooLarge,
    /// The worker announced a frame over [`MAX_FRAME_LEN`].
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
            Self::RequestTooLarge => Some(Cause::ProtocolViolation.status("message too large")),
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
        // Already bounded by tonic; the frame format relies on it.
        let Some(len) = frame_len(message.len()) else {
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
) -> End {
    loop {
        match read_frame(&mut stdout).await {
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

/// Reads a frame, or returns `None` if its announced length exceeds [`MAX_FRAME_LEN`]: nothing
/// is allocated for it then.
async fn read_frame(input: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<Bytes>> {
    let announced = input.read_u32_le().await?;
    let Some(len) = frame_len(announced as usize) else {
        return Ok(None);
    };
    let mut frame = vec![0; len as usize];
    input.read_exact(&mut frame).await?;
    Ok(Some(frame.into()))
}

/// `len` as a frame length, if it is allowed.
fn frame_len(len: usize) -> Option<u32> {
    u32::try_from(len).ok().filter(|len| *len <= MAX_FRAME_LEN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_is_read_whole() {
        let mut input: &[u8] = b"\x03\0\0\0abc\0\0\0\0";
        assert_eq!(read_frame(&mut input).await.unwrap().unwrap(), "abc");
        assert_eq!(read_frame(&mut input).await.unwrap().unwrap(), "");
        assert!(read_frame(&mut input).await.is_err());
    }

    #[tokio::test]
    async fn oversize_frame_is_refused_from_its_header() {
        // Only the header is there: reading or allocating the body would fail or block.
        for len in [MAX_FRAME_LEN + 1, u32::MAX] {
            let mut input: &[u8] = &len.to_le_bytes();
            assert!(read_frame(&mut input).await.unwrap().is_none());
        }
        assert_eq!(frame_len(MAX_FRAME_LEN as usize), Some(MAX_FRAME_LEN));
        assert_eq!(frame_len(MAX_FRAME_LEN as usize + 1), None);
        assert_eq!(frame_len(usize::MAX), None);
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
        let error = check_worker(Path::new("/bin/false")).await.unwrap_err();
        assert!(error.to_string().contains("failed"), "{error:#}");
        check_worker(Path::new("/bin/true")).await.unwrap();
    }
}
