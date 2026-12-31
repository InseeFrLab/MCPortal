//! The relay with fake workers (`tests/workers`): no `monty` binary needed. Each test exercises
//! an end of session that a well-behaved client and worker do not produce.

mod common;

use std::{net::SocketAddr, process::Stdio, time::Duration};

use common::{RawClient, Runner, RunnerProcess, config, fake_worker, within};
use monty_proto::{MAX_FRAME_LEN, grpc::Cause};
use tokio::{
    io::copy_bidirectional,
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

#[tokio::test]
async fn memory_exit_code_becomes_a_cause() {
    let runner = Runner::start(config(&fake_worker("out_of_memory"), 1)).await;
    let mut client = RawClient::open(runner.addr).await.unwrap();
    assert_eq!(client.end().await, Some(Cause::OutOfMemory));
}

#[tokio::test]
async fn oversize_frame_of_the_worker_ends_the_session() {
    let runner = Runner::start(config(&fake_worker("oversize_frame"), 1)).await;
    let mut client = RawClient::open(runner.addr).await.unwrap();
    assert_eq!(client.end().await, None);
    assert_place_is_free(runner.addr).await;
}

#[tokio::test]
async fn oversize_message_of_the_client_is_refused_from_its_header() {
    let runner = Runner::start(config(&fake_worker("echo"), 1)).await;
    let mut client = RawClient::open(runner.addr).await.unwrap();
    client.send(vec![0; MAX_FRAME_LEN as usize + 1]).await;
    assert_eq!(client.end().await, Some(Cause::ProtocolViolation));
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
