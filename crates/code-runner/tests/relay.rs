//! The relay with fake workers (`tests/workers`): no `monty` binary needed. Each test exercises
//! an end of session that a well-behaved client and worker do not produce.

mod common;

use std::{
    net::SocketAddr,
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};

use common::{RawClient, Runner, RunnerProcess, config, fake_worker, within};
use monty_proto::grpc::{Cause, SESSION_PATH};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy, copy_bidirectional},
    net::{TcpListener, TcpStream},
    process::Command,
    sync::oneshot,
    time::timeout,
};
use tonic::Code;

/// Checks that a session is over because its place is free again.
async fn assert_place_is_free(addr: SocketAddr) {
    let mut client = RawClient::open(addr).await.expect("a free place");
    client.requests = None;
    client.end().await;
}

#[tokio::test]
async fn frames_go_both_ways_unchanged() {
    let runner = Runner::start(config(&fake_worker("echo"), 1)).await;
    let mut client = RawClient::open(runner.addr).await.unwrap();
    // The last one is larger than a pipe and than the HTTP/2 windows.
    for message in [b"abc".to_vec(), Vec::new(), vec![7; 5 << 20]] {
        client.send(message.clone()).await;
        assert_eq!(client.receive().await.unwrap().unwrap(), message);
    }
    client.requests = None;
    assert_eq!(client.end().await, None);
    // Without waiting: the stream ends after the permit is released.
    assert_place_is_free(runner.addr).await;
}

#[tokio::test]
async fn refused_at_once_beyond_capacity() {
    let runner = Runner::start(config(&fake_worker("echo"), 2)).await;
    let first = RawClient::open(runner.addr).await.unwrap();
    let _second = RawClient::open(runner.addr).await.unwrap();
    let refused = within("no queue", RawClient::open(runner.addr)).await;
    let status = refused.err().expect("a refusal");
    assert_eq!(Cause::of(&status), Some(Cause::Capacity));
    // Abandon, without closing the stream properly.
    drop(first);
    RawClient::open_when_free(runner.addr).await;
}

#[tokio::test]
async fn timeout_ends_the_session_of_a_client_that_stopped_reading() {
    let mut config = config(&fake_worker("echo"), 1);
    config.session_timeout_seconds = 1;
    let runner = Runner::start(config).await;
    let mut stalled = RawClient::open(runner.addr).await.unwrap();
    // Fill every buffer on the way, until the relay is blocked on a send.
    let requests = stalled.requests.clone().unwrap();
    let fill = async { while requests.send(vec![0; 1 << 20].into()).await.is_ok() {} };
    let _ = timeout(Duration::from_millis(500), fill).await;

    // The place comes back while the client still does not read.
    RawClient::open_when_free(runner.addr).await;
    assert_eq!(stalled.end().await, Some(Cause::SessionTimeout));
}

#[tokio::test]
async fn shutdown_does_not_wait_for_a_client_that_stopped_reading() {
    let mut config = config(&fake_worker("echo"), 1);
    config.session_timeout_seconds = 1;
    let mut runner = Runner::start(config).await;
    let stalled = RawClient::open(runner.addr).await.unwrap();
    let requests = stalled.requests.clone().unwrap();
    let fill = async { while requests.send(vec![0; 1 << 20].into()).await.is_ok() {} };
    let _ = timeout(Duration::from_millis(500), fill).await;
    runner.shut_down();
    runner.stopped().await;
}

/// A connection that goes silent without being closed, like a pod or a node that vanishes.
#[tokio::test]
async fn place_of_a_vanished_client_is_released() {
    let mut config = config(&fake_worker("echo"), 1);
    config.keepalive = Duration::from_millis(500);
    let runner = Runner::start(config).await;

    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    let (vanish, vanished) = oneshot::channel::<()>();
    let upstream = runner.addr;
    tokio::spawn(async move {
        let (mut client, _) = proxy.accept().await.unwrap();
        let mut server = TcpStream::connect(upstream).await.unwrap();
        tokio::select! {
            _ = copy_bidirectional(&mut client, &mut server) => {}
            _ = vanished => {}
        }
        // Both sockets stay open, and nothing goes through any more.
        std::future::pending::<()>().await;
    });

    let mut client = RawClient::open(proxy_addr).await.unwrap();
    client.send("ping").await;
    assert_eq!(client.receive().await.unwrap().unwrap(), "ping");
    vanish.send(()).unwrap();
    RawClient::open_when_free(runner.addr).await;
}

/// Same client as above, but alive: its HTTP/2 implementation answers the pings. Its session is
/// over, but the last messages would stay in memory for as long as it stays connected.
#[tokio::test]
async fn connection_of_a_client_that_stopped_reading_is_cut() {
    let mut config = config(&fake_worker("echo"), 1);
    config.session_timeout_seconds = 1;
    config.keepalive = Duration::from_millis(500);
    config.connection_grace = Duration::from_secs(3);
    let runner = Runner::start(config).await;

    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    let upstream = runner.addr;
    let cut = tokio::spawn(async move {
        let (client, _) = proxy.accept().await.unwrap();
        let start = Instant::now();
        let server = TcpStream::connect(upstream).await.unwrap();
        let (mut from_client, mut to_client) = client.into_split();
        let (mut from_server, mut to_server) = server.into_split();
        tokio::spawn(async move { copy(&mut from_client, &mut to_server).await });
        // Ends when the runner closes the connection, cleanly or not.
        let _ = copy(&mut from_server, &mut to_client).await;
        start.elapsed()
    });
    let stalled = RawClient::open(proxy_addr).await.unwrap();
    let requests = stalled.requests.clone().unwrap();
    let fill = async { while requests.send(vec![0; 1 << 20].into()).await.is_ok() {} };
    let _ = timeout(Duration::from_millis(500), fill).await;

    let elapsed = within("the connection is cut", cut).await.unwrap();
    // Not by the pings, which would have cut it after one second without an answer; and never
    // before a session opened within the grace has had its full time.
    assert!(elapsed >= Duration::from_millis(3900), "{elapsed:?}");
    drop(stalled);
}

/// The HTTP/2 limit announced by the runner is one more than its sessions: the stream in excess
/// reaches it and is refused, instead of waiting in the client.
#[tokio::test]
async fn streams_of_a_connection_are_limited() {
    const MAX_CONCURRENT_STREAMS: u16 = 3;
    let runner = Runner::start(config(&fake_worker("echo"), 2)).await;
    let mut connection = TcpStream::connect(runner.addr).await.unwrap();
    // Preface and empty SETTINGS frame; the runner answers with its own SETTINGS.
    let hello = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0";
    connection.write_all(hello).await.unwrap();
    let mut header = [0; 9];
    let read = connection.read_exact(&mut header);
    within("SETTINGS header", read).await.unwrap();
    assert_eq!(header[3], 4, "SETTINGS comes first");
    let mut settings = vec![0; usize::from(u16::from_be_bytes([header[1], header[2]]))];
    let read = connection.read_exact(&mut settings);
    within("SETTINGS", read).await.unwrap();
    let limit = settings.as_chunks::<6>().0.iter().find_map(|setting| {
        let [high, low, value @ ..] = *setting;
        (u16::from_be_bytes([high, low]) == MAX_CONCURRENT_STREAMS)
            .then_some(u32::from_be_bytes(value))
    });
    assert_eq!(limit, Some(3));
}

#[tokio::test]
async fn capacity_is_a_refusal_on_a_shared_connection_too() {
    let runner = Runner::start(config(&fake_worker("echo"), 2)).await;
    let channel = common::connect(runner.addr).await.unwrap();
    let open = || RawClient::open_on(channel.clone(), SESSION_PATH);
    let _first = open().await.unwrap();
    let _second = open().await.unwrap();
    let refused = within("no wait", open()).await.err().expect("a refusal");
    assert_eq!(Cause::of(&refused), Some(Cause::Capacity));
}

#[tokio::test]
async fn worker_that_cannot_be_launched_gives_its_place_back() {
    // `serve` does not check the worker: this is a binary that disappears after the startup.
    let runner = Runner::start(config(Path::new("/nonexistent"), 1)).await;
    for _ in 0..2 {
        let refused = RawClient::open(runner.addr).await.err().expect("a refusal");
        // The second time, it would be `Capacity` if the place were still taken.
        assert_eq!(Cause::of(&refused), Some(Cause::WorkerUnavailable));
    }
}

#[tokio::test]
async fn ctrl_c_lets_the_sessions_finish() {
    let mut runner = RunnerProcess::start(&fake_worker("echo"), &[]).await;
    let mut client = RawClient::open(runner.addr).await.unwrap();
    client.send("before").await;
    assert_eq!(client.receive().await.unwrap().unwrap(), "before");
    runner.interrupt().await;
    runner.log("draining: new sessions refused").await;
    client.send("after").await;
    assert_eq!(client.receive().await.unwrap().unwrap(), "after");
    client.requests = None;
    assert_eq!(client.end().await, None);
    assert!(runner.exited().await.success());
}

#[tokio::test]
async fn memory_exit_code_becomes_a_cause() {
    let runner = Runner::start(config(&fake_worker("out_of_memory"), 1)).await;
    let mut client = RawClient::open(runner.addr).await.unwrap();
    assert_eq!(client.end().await, Some(Cause::OutOfMemory));
}

#[tokio::test]
async fn oversize_frame_of_the_worker_ends_the_session() {
    let mut config = config(&fake_worker("oversize_frame"), 1);
    config.max_message_mb = 1;
    let runner = Runner::start(config).await;
    let mut client = RawClient::open(runner.addr).await.unwrap();
    assert_eq!(client.end().await, Some(Cause::ProtocolViolation));
    assert_place_is_free(runner.addr).await;
}

#[tokio::test]
async fn oversize_message_of_the_client_is_refused_from_its_header() {
    let mut config = config(&fake_worker("echo"), 1);
    config.max_message_mb = 1;
    let runner = Runner::start(config).await;
    let mut client = RawClient::open(runner.addr).await.unwrap();
    // The limit itself goes through, in both directions.
    client.send(vec![0; 1 << 20]).await;
    assert_eq!(client.receive().await.unwrap().unwrap().len(), 1 << 20);
    client.send(vec![0; (1 << 20) + 1]).await;
    let status = client.receive().await.unwrap_err();
    assert_eq!(Cause::of(&status), Some(Cause::ProtocolViolation));
    // Not relayed to the worker, which would send it back and be the one refused.
    assert_eq!(status.message(), "message from the client too large");
    assert_place_is_free(runner.addr).await;
}

/// A worker that closes a pipe but does not exit must not hold its place until the timeout.
#[tokio::test]
async fn worker_that_hangs_after_closing_a_pipe_is_killed() {
    for worker in ["closed_stdin", "closed_stdout"] {
        let runner = Runner::start(config(&fake_worker(worker), 1)).await;
        let mut client = RawClient::open(runner.addr).await.unwrap();
        // The first write may win the race against the closing of the pipe.
        let requests = client.requests.clone().unwrap();
        tokio::spawn(async move { while requests.send(vec![0; 1 << 20].into()).await.is_ok() {} });
        assert_eq!(client.end().await, None, "{worker}");
        assert_place_is_free(runner.addr).await;
    }
}

#[tokio::test]
async fn unknown_method_is_refused_without_a_worker() {
    let runner = Runner::start(config(&fake_worker("echo"), 1)).await;
    let status = RawClient::open_path(runner.addr, "/monty.v1.MontySession/Other").await;
    assert_eq!(status.err().unwrap().code(), Code::Unimplemented);
}

#[tokio::test]
async fn message_content_is_never_logged() {
    let secret = "c0nfidential";
    for (worker, outcome) in [("leaky", "session_timeout"), ("echo", "closed")] {
        let args = ["--session-timeout-seconds=1"];
        let mut runner = RunnerProcess::start(&fake_worker(worker), &args).await;
        let mut client = RawClient::open(runner.addr).await.unwrap();
        client.send(secret).await;
        if worker == "echo" {
            assert_eq!(client.receive().await.unwrap().unwrap(), secret);
            client.requests = None;
        }
        client.end().await;
        runner.terminate().await;
        assert!(runner.exited().await.success());

        let sessions = runner.logs("session");
        assert_eq!(sessions.len(), 1, "{sessions:?}");
        assert_eq!(sessions[0]["outcome"], outcome);
        assert!(sessions[0]["duration_ms"].is_u64());
        let output = runner.output().join("\n");
        assert!(!output.contains(secret), "{output}");
    }
}

#[tokio::test]
async fn does_not_start_with_a_worker_that_cannot_run() {
    let output = Command::new(env!("CARGO_BIN_EXE_mcportal-code-runner"))
        .args(["--bind=127.0.0.1:0", "--monty-bin=/dev/null"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = within("the runner exits", output).await.unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("cannot be executed"), "{error}");
}

/// What a worker leaves behind. These tests read `/proc`, and the sweep is for Linux only.
#[cfg(target_os = "linux")]
mod leftovers {
    use super::*;
    use common::{children_of, eventually, stat};

    /// Opens a session of the `escaped` worker. Returns the processes that it started, once they have
    /// left its session, each in one of its own.
    async fn open_escaped(runner: &RunnerProcess) -> (RawClient, u32, Vec<u32>) {
        let before = runner.children();
        let client = RawClient::open(runner.addr).await.unwrap();
        let worker = runner.children().into_iter().find(|p| !before.contains(p));
        let worker = worker.expect("a new worker");
        let started = eventually("the worker started its processes", async || {
            let first = children_of(worker).pop()?;
            let second = children_of(first).pop()?;
            let started = vec![first, second];
            let escaped = started.iter().all(|p| stat(*p).is_some_and(|s| s.1 == *p));
            escaped.then_some(started)
        })
        .await;
        (client, worker, started)
    }

    #[tokio::test]
    async fn process_that_left_the_worker_dies_with_the_session() {
        let mut runner = RunnerProcess::start(&fake_worker("escaped"), &[]).await;
        let (mut ended, worker, started) = open_escaped(&runner).await;
        let (mut other, other_worker, other_started) = open_escaped(&runner).await;

        ended.requests = None;
        assert_eq!(ended.end().await, None);
        // Without waiting: the stream ends after the sweep. Not even a zombie is left.
        for pid in started.iter().chain([&worker]) {
            assert_eq!(stat(*pid), None, "{pid} is still there");
        }
        assert_eq!(runner.children(), [other_worker]);
        assert!(other_started.iter().all(|pid| stat(*pid).is_some()));
        other.send("unharmed").await;
        assert_eq!(other.receive().await.unwrap().unwrap(), "unharmed");

        // Same for a session that ends during a shutdown.
        runner.terminate().await;
        runner.log("draining: new sessions refused").await;
        other.requests = None;
        assert_eq!(other.end().await, None);
        assert!(runner.exited().await.success());
        assert!(other_started.iter().all(|pid| stat(*pid).is_none()));
        let killed = runner.logs("killed processes left behind by a worker");
        assert_eq!(killed.len(), 2);
    }

    /// Sessions start while others end and sweep. A worker killed before it is registered, or an exit
    /// status taken from tokio, would change the end of a session or log an error.
    #[tokio::test]
    async fn sweeps_do_not_disturb_the_other_sessions() {
        for worker in ["out_of_memory", "echo"] {
            let runner = RunnerProcess::start(&fake_worker(worker), &["--max-sessions=16"]).await;
            let addr = runner.addr;
            let clients: Vec<_> = (0..16)
                .map(|_| {
                    tokio::spawn(async move {
                        for _ in 0..25 {
                            let mut client = RawClient::open(addr).await.unwrap();
                            let mut expected = Some(Cause::OutOfMemory);
                            if worker == "echo" {
                                client.send("ping").await;
                                assert_eq!(client.receive().await.unwrap().unwrap(), "ping");
                                client.requests = None;
                                expected = None;
                            }
                            assert_eq!(client.end().await, expected);
                        }
                    })
                })
                .collect();
            for client in clients {
                client.await.unwrap();
            }
            assert!(runner.children().is_empty());
            let output = runner.output().join("\n");
            assert!(!output.contains("ERROR"), "{output}");
            assert!(!output.contains("left behind"), "{output}");
        }
    }

    /// Without a sweep, leftovers that use up the pids would prevent every launch for ever: no
    /// session would start, so none would end and sweep.
    #[tokio::test]
    async fn failed_launch_sweeps() {
        let dir = std::env::temp_dir().join(format!("code-runner-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("worker");
        std::os::unix::fs::symlink(fake_worker("orphan"), &bin).unwrap();
        let runner = RunnerProcess::start(&bin, &[]).await;
        let mut client = RawClient::open(runner.addr).await.unwrap();
        client.send("ping").await;
        client.receive().await.unwrap().unwrap();
        // The worker, and the process that it abandoned, already a child of the runner.
        let children = eventually("the orphan is there", async || {
            Some(runner.children()).filter(|children| children.len() == 2)
        })
        .await;

        // The worker can no longer be launched.
        std::fs::remove_dir_all(&dir).unwrap();
        let refused = RawClient::open(runner.addr).await.err().expect("a refusal");
        assert_eq!(Cause::of(&refused), Some(Cause::WorkerUnavailable));
        let left = eventually("the orphan is gone", async || {
            Some(runner.children()).filter(|children| children.len() == 1)
        })
        .await;
        assert!(children.contains(&left[0]));
        client.send("unharmed").await;
        assert_eq!(client.receive().await.unwrap().unwrap(), "unharmed");
    }

    /// The worker is dead but cannot be reaped, because a process that it started traces it: the
    /// sweep kills that one.
    #[cfg(target_arch = "x86_64")]
    #[tokio::test]
    async fn traced_worker_does_not_hold_its_place() {
        let mut runner = RunnerProcess::start(&fake_worker("traced"), &["--max-sessions=1"]).await;
        let mut client = RawClient::open(runner.addr).await.unwrap();
        client.send("traced").await;
        assert_eq!(client.receive().await.unwrap().unwrap(), "traced");
        client.requests = None;
        assert_eq!(client.end().await, None);
        assert!(runner.children().is_empty());
        RawClient::open(runner.addr).await.expect("a free place");
        runner.terminate().await;
        assert!(runner.exited().await.success());
        assert!(!runner.output().join("\n").contains("ERROR"));
    }

    /// Same, but nothing kills the process that traces, since there is no sweep in the library.
    #[cfg(target_arch = "x86_64")]
    #[tokio::test]
    async fn worker_that_cannot_be_reaped_does_not_hold_its_place() {
        let mut runner = Runner::start(config(&fake_worker("traced"), 1)).await;
        let mut client = RawClient::open(runner.addr).await.unwrap();
        client.send("traced").await;
        assert_eq!(client.receive().await.unwrap().unwrap(), "traced");
        client.requests = None;
        assert_eq!(client.end().await, None);
        drop(RawClient::open(runner.addr).await.expect("a free place"));
        runner.shut_down();
        runner.stopped().await;
    }
}
