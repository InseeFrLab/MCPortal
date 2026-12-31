//! Helpers shared by the runner's tests:
//!
//! - [`Runner`]: the runner inside the test process, through `serve`;
//! - [`RunnerProcess`]: the real binary, to look at its logs, signals and child processes. Its
//!   children are its own, whatever the other tests do at the same time;
//! - [`RawClient`]: a bare gRPC client, which can misbehave.
#![allow(dead_code)]

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::Bytes;
use clap::Parser;
use http::uri::PathAndQuery;
use mcportal_code_runner::{Config, serve};
use monty_proto::grpc::{BytesCodec, Cause, SESSION_PATH};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    net::TcpListener,
    process::{Child, Command},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
    Request, Status, Streaming,
    client::Grpc,
    transport::{Channel, Endpoint},
};

/// Upper bound of every wait: only reached when something is broken.
pub const DEADLINE: Duration = Duration::from_secs(20);

/// Awaits `future`, or fails the test past [`DEADLINE`].
pub async fn within<T>(what: &str, future: impl Future<Output = T>) -> T {
    timeout(DEADLINE, future)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

/// Polls `probe` until it returns something, or fails the test past [`DEADLINE`].
pub async fn eventually<T>(what: &str, mut probe: impl AsyncFnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = probe().await {
            return value;
        }
        assert!(start.elapsed() < DEADLINE, "timed out: {what}");
        sleep(Duration::from_millis(10)).await;
    }
}

/// A fake worker of `tests/workers`.
pub fn fake_worker(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/workers")
        .join(name)
        .with_extension("sh")
}

/// Configuration for tests: random port, a session timeout that does not interfere.
pub fn config(monty_bin: &Path, max_sessions: u32) -> Config {
    let mut config = Config::parse_from(["test", "--bind=127.0.0.1:0"]);
    config.monty_bin = monty_bin.to_owned();
    config.max_sessions = max_sessions;
    config.session_timeout_seconds = 120;
    config
}

/// The runner, in the process of the test.
pub struct Runner {
    pub addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl Runner {
    pub async fn start(config: Config) -> Self {
        let listener = TcpListener::bind(config.bind).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown, signal) = oneshot::channel();
        let task = tokio::spawn(async move {
            // Never shuts down if the test only drops the sender.
            let signal = async {
                if signal.await.is_err() {
                    std::future::pending::<()>().await;
                }
            };
            serve(listener, config, signal).await.unwrap();
        });
        Self {
            addr,
            shutdown: Some(shutdown),
            task,
        }
    }

    pub fn shut_down(&mut self) {
        let _ = self.shutdown.take().unwrap().send(());
    }

    /// Waits for `serve` to return.
    pub async fn stopped(&mut self) {
        within("serve returns", &mut self.task).await.unwrap();
    }
}

/// The runner as a process.
pub struct RunnerProcess {
    pub addr: SocketAddr,
    pub pid: u32,
    child: Child,
    output: Arc<Mutex<Vec<String>>>,
    readers: Vec<JoinHandle<()>>,
}

impl RunnerProcess {
    pub async fn start(monty_bin: &Path, args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_mcportal-code-runner"))
            .arg("--bind=127.0.0.1:0")
            .arg("--monty-bin")
            .arg(monty_bin)
            .args(args)
            .env("RUNNER_TEST_SECRET", "hunter2")
            // Must not raise the log level.
            .env("RUST_LOG", "trace")
            // As a shell does, for `interrupt`.
            .process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let output = Arc::default();
        let readers = vec![
            collect(child.stdout.take().unwrap(), &output),
            collect(child.stderr.take().unwrap(), &output),
        ];
        let mut runner = Self {
            addr: ([127, 0, 0, 1], 0).into(),
            pid: child.id().unwrap(),
            child,
            output,
            readers,
        };
        let started = runner.log("code runner started").await;
        runner.addr = started["addr"].as_str().unwrap().parse().unwrap();
        runner
    }

    /// Everything written so far, on both outputs.
    pub fn output(&self) -> Vec<String> {
        self.output.lock().unwrap().clone()
    }

    /// The log lines with this message.
    pub fn logs(&self, message: &str) -> Vec<Value> {
        let lines = self.output();
        let logs = lines.iter().map(|line| {
            serde_json::from_str::<Value>(line).unwrap_or_else(|_| panic!("not JSON: {line}"))
        });
        logs.filter(|log| log["message"] == message).collect()
    }

    /// Waits for a log line with this message.
    pub async fn log(&self, message: &str) -> Value {
        eventually(message, async || self.logs(message).pop()).await
    }

    /// The runner's child processes, zombies included.
    #[cfg(target_os = "linux")]
    pub fn children(&self) -> Vec<u32> {
        children_of(self.pid)
    }

    pub async fn terminate(&self) {
        self.kill(&["-TERM", &self.pid.to_string()]).await;
    }

    /// Ctrl-C in a terminal: a signal to the whole process group.
    pub async fn interrupt(&self) {
        self.kill(&["-INT", "--", &format!("-{}", self.pid)]).await;
    }

    async fn kill(&self, args: &[&str]) {
        let status = Command::new("kill").args(args).status().await;
        assert!(status.unwrap().success());
    }

    /// Waits for the runner to exit and for the end of its output.
    pub async fn exited(&mut self) -> ExitStatus {
        let status = within("the runner exits", self.child.wait()).await.unwrap();
        for reader in self.readers.drain(..) {
            within("end of the output", reader).await.unwrap();
        }
        status
    }
}

/// The child processes of `parent`, zombies included.
#[cfg(target_os = "linux")]
pub fn children_of(parent: u32) -> Vec<u32> {
    let processes = std::fs::read_dir("/proc").unwrap().filter_map(|entry| {
        let pid = entry.ok()?.file_name().to_str()?.parse().ok()?;
        (stat(pid)?.0 == parent).then_some(pid)
    });
    processes.collect()
}

/// Parent and session of a process, or `None` if it is gone.
#[cfg(target_os = "linux")]
pub fn stat(pid: u32) -> Option<(u32, u32)> {
    // `pid (name) state ppid pgrp session …`
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(1);
    let parent = fields.next()?.parse().ok()?;
    let session = fields.nth(1)?.parse().ok()?;
    Some((parent, session))
}

fn collect(
    input: impl AsyncRead + Unpin + Send + 'static,
    output: &Arc<Mutex<Vec<String>>>,
) -> JoinHandle<()> {
    let output = output.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(input).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            output.lock().unwrap().push(line);
        }
    })
}

pub async fn connect(addr: SocketAddr) -> Result<Channel, Status> {
    let endpoint = Endpoint::from_shared(format!("http://{addr}")).unwrap();
    let connected = endpoint.connect().await;
    connected.map_err(|error| Status::from_error(error.into()))
}

/// One session stream, whose messages are opaque.
pub struct RawClient {
    /// `None` once the client has closed its side.
    pub requests: Option<mpsc::Sender<Bytes>>,
    pub events: Streaming<Bytes>,
}

impl RawClient {
    /// Opens a session on a connection of its own.
    pub async fn open(addr: SocketAddr) -> Result<Self, Status> {
        Self::open_path(addr, SESSION_PATH).await
    }

    /// Same as [`Self::open`], for any method of the server.
    pub async fn open_path(addr: SocketAddr, path: &'static str) -> Result<Self, Status> {
        Self::open_on(connect(addr).await?, path).await
    }

    /// Same as [`Self::open_path`], on a connection that other sessions can share.
    pub async fn open_on(channel: Channel, path: &'static str) -> Result<Self, Status> {
        let mut grpc = Grpc::new(channel).max_decoding_message_size(usize::MAX);
        grpc.ready().await.unwrap();
        let (requests, outbound) = mpsc::channel(1);
        let request = Request::new(ReceiverStream::new(outbound));
        let path = PathAndQuery::from_static(path);
        let response = grpc.streaming(request, path, BytesCodec).await?;
        Ok(Self {
            requests: Some(requests),
            events: response.into_inner(),
        })
    }

    /// Opens a session as soon as the runner has a free place.
    pub async fn open_when_free(addr: SocketAddr) -> Self {
        eventually("a place is free", async || match Self::open(addr).await {
            Ok(client) => Some(client),
            Err(status) => {
                assert_eq!(Cause::of(&status), Some(Cause::Capacity), "{status:?}");
                None
            }
        })
        .await
    }

    pub async fn send(&self, message: impl Into<Bytes>) {
        let requests = self.requests.as_ref().unwrap();
        within("send", requests.send(message.into())).await.unwrap();
    }

    pub async fn receive(&mut self) -> Result<Option<Bytes>, Status> {
        within("receive", self.events.message()).await
    }

    /// The cause of the status that ends the stream, frames skipped. `None` for a plain end.
    pub async fn end(&mut self) -> Option<Cause> {
        loop {
            match self.receive().await {
                Ok(Some(_)) => {}
                Ok(None) => return None,
                Err(status) => {
                    let cause = Cause::of(&status);
                    return Some(cause.unwrap_or_else(|| panic!("no cause: {status:?}")));
                }
            }
        }
    }
}
