//! The runner with the real Monty: `MONTY_BIN` is the path of the `monty` binary, in the version
//! of `Cargo.toml` (see CONTRIBUTING). The client is `monty-pool`, as in the gateway.
//!
//! "In the middle of a script" means suspended on a call to `tool()`, which the test has not
//! answered: no sleep, and the test decides when the script goes on.

mod common;

use std::{
    net::SocketAddr,
    path::PathBuf,
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
use common::RunnerProcess;
use common::{Runner, config, eventually};
use monty_pool::{
    Checkout, Pool, PoolConfig, PoolError, RemoteCause, ReplConfig, ResumeValue, TurnEvent,
    on_print_sync,
};
use monty_types::MontyObject;

fn monty_bin() -> PathBuf {
    std::env::var_os("MONTY_BIN")
        .expect("MONTY_BIN: path of the monty binary")
        .into()
}

/// A connection and its session, as the gateway opens for each script.
async fn checkout(addr: SocketAddr) -> Result<(Pool, Checkout), PoolError> {
    let mut config = PoolConfig::remote(format!("http://{addr}"));
    config.max_processes = 1;
    config.request_timeout = Some(common::DEADLINE);
    let pool = Pool::new(config).await?;
    let session = pool.checkout(&ReplConfig::default()).await?;
    Ok((pool, session))
}

async fn feed(session: &mut Checkout, code: &str) -> Result<TurnEvent, PoolError> {
    let mut on_print = on_print_sync(|_, _: &str| {});
    session
        .feed(code, vec![], vec![], false, &mut on_print)
        .await
}

/// Runs a script that calls no tool.
async fn run(addr: SocketAddr, code: &str) -> Result<MontyObject, PoolError> {
    let (_pool, mut session) = checkout(addr).await?;
    match feed(&mut session, code).await? {
        TurnEvent::Complete(value) => Ok(value),
        other => panic!("unexpected event: {other:?}"),
    }
}

/// A script stopped in the middle, on its call to `tool()`.
struct Suspended {
    session: Checkout,
    _pool: Pool,
}

impl Suspended {
    async fn start(addr: SocketAddr) -> Self {
        let (pool, mut session) = checkout_when_free(addr).await;
        let event = feed(&mut session, "tool() + 1").await.unwrap();
        assert!(matches!(event, TurnEvent::FunctionCall { .. }), "{event:?}");
        Self {
            session,
            _pool: pool,
        }
    }

    /// Answers the call: the script returns `value + 1`.
    async fn resume(mut self, value: i64) -> MontyObject {
        let value = ResumeValue::Return(MontyObject::int(value));
        let mut on_print = on_print_sync(|_, _: &str| {});
        match self.session.resume(value, &mut on_print).await.unwrap() {
            TurnEvent::Complete(value) => value,
            other => panic!("unexpected event: {other:?}"),
        }
    }
}

fn is_at_capacity(error: &PoolError) -> bool {
    matches!(error, PoolError::Refused { refusal, .. }
        if refusal.cause == Some(RemoteCause::Capacity))
}

/// [`checkout`], as soon as there is a free place.
async fn checkout_when_free(addr: SocketAddr) -> (Pool, Checkout) {
    eventually("a place is free", async || match checkout(addr).await {
        Ok(session) => Some(session),
        Err(error) => {
            assert!(is_at_capacity(&error), "{error:?}");
            None
        }
    })
    .await
}

#[tokio::test]
#[ignore = "requires MONTY_BIN"]
async fn simple_script() {
    let runner = Runner::start(config(&monty_bin(), 1)).await;
    let value = run(runner.addr, "sum(i * i for i in range(4))").await;
    assert_eq!(value.unwrap(), MontyObject::int(14));
    let value = Suspended::start(runner.addr).await.resume(41);
    assert_eq!(value.await, MontyObject::int(42));
}

#[tokio::test]
#[ignore = "requires MONTY_BIN"]
async fn refused_beyond_capacity() {
    let runner = Runner::start(config(&monty_bin(), 2)).await;
    let first = Suspended::start(runner.addr).await;
    let second = Suspended::start(runner.addr).await;
    let error = run(runner.addr, "1 + 1").await.unwrap_err();
    assert!(is_at_capacity(&error), "{error:?}");
    // The scripts in progress are not disturbed.
    assert_eq!(first.resume(1).await, MontyObject::int(2));
    assert_eq!(second.resume(2).await, MontyObject::int(3));
}

#[tokio::test]
#[ignore = "requires MONTY_BIN"]
async fn place_is_free_after_an_abandon() {
    let runner = Runner::start(config(&monty_bin(), 1)).await;
    drop(Suspended::start(runner.addr).await);
    checkout_when_free(runner.addr).await;

    // Also while the script is computing, not only when it waits.
    let (pool, mut session) = checkout_when_free(runner.addr).await;
    let endless = feed(&mut session, "while True:\n    pass");
    let gave_up = tokio::time::timeout(Duration::from_millis(200), endless).await;
    assert!(gave_up.is_err());
    drop((session, pool));
    checkout_when_free(runner.addr).await;
}

#[tokio::test]
#[ignore = "requires MONTY_BIN"]
async fn session_timeout() {
    let mut config = config(&monty_bin(), 1);
    config.session_timeout_seconds = 1;
    let runner = Runner::start(config).await;
    let start = Instant::now();
    let error = run(runner.addr, "while True:\n    pass").await.unwrap_err();
    let PoolError::Disconnected { remote, .. } = &error else {
        panic!("unexpected error: {error:?}");
    };
    let cause = remote.as_ref().and_then(|remote| remote.cause);
    assert_eq!(cause, Some(RemoteCause::SessionTimeout));
    assert!(start.elapsed() >= Duration::from_secs(1));
    // Without waiting: the stream ends after the permit is released.
    checkout(runner.addr).await.unwrap();
}

/// A result over the limit is a clear refusal for the gateway, not a crash.
#[tokio::test]
#[ignore = "requires MONTY_BIN"]
async fn oversize_message_is_named() {
    let mut config = config(&monty_bin(), 1);
    config.max_message_mb = 1;
    let runner = Runner::start(config).await;
    run(runner.addr, "len('x' * 1_100_000)").await.unwrap();
    // From the worker, then from the client.
    let script = format!("len('{}')", "x".repeat(1_100_000));
    for code in ["'x' * 1_100_000", &script] {
        let (_pool, mut session) = checkout_when_free(runner.addr).await;
        let error = feed(&mut session, code).await.unwrap_err();
        let PoolError::Disconnected { remote, .. } = &error else {
            panic!("unexpected error: {error:?}");
        };
        let remote = remote.as_ref().unwrap();
        assert_eq!(remote.cause, Some(RemoteCause::ProtocolViolation));
        let message = remote.status_message.as_deref().unwrap();
        assert!(message.ends_with("too large"), "{message}");
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires MONTY_BIN"]
async fn no_process_left() {
    let runner = RunnerProcess::start(&monty_bin(), &["--session-timeout-seconds=8"]).await;
    let suspended = Suspended::start(runner.addr).await;
    let abandoned = Suspended::start(runner.addr).await;
    assert_eq!(runner.children().len(), 2, "one process per script");

    assert_eq!(suspended.resume(1).await, MontyObject::int(2));
    drop(abandoned);
    run(runner.addr, "1 / 0").await.unwrap_err();
    let endless = run(runner.addr, "while True:\n    pass").await;
    endless.unwrap_err();
    eventually("no process left", async || {
        runner.children().is_empty().then_some(())
    })
    .await;
    // Each one is accounted for.
    let sessions = eventually("one line per session", async || {
        let sessions = runner.logs("session");
        (sessions.len() >= 4).then_some(sessions)
    })
    .await;
    let mut outcomes: Vec<_> = sessions.iter().map(|log| &log["outcome"]).collect();
    outcomes.sort_by_key(|outcome| outcome.as_str());
    assert_eq!(outcomes, ["closed", "closed", "closed", "session_timeout"]);
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires MONTY_BIN"]
async fn environment_of_the_runner_is_invisible() {
    let runner = RunnerProcess::start(&monty_bin(), &[]).await;
    // Otherwise the check below would prove nothing.
    let environment = |pid: u32| std::fs::read_to_string(format!("/proc/{pid}/environ")).unwrap();
    assert!(environment(runner.pid).contains("RUNNER_TEST_SECRET"));

    let suspended = Suspended::start(runner.addr).await;
    let children = runner.children();
    assert_eq!(children.len(), 1);
    assert_eq!(environment(children[0]), "");
    assert_eq!(suspended.resume(1).await, MontyObject::int(2));
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires MONTY_BIN"]
async fn sigterm_lets_the_script_finish() {
    let mut runner = RunnerProcess::start(&monty_bin(), &[]).await;
    let suspended = Suspended::start(runner.addr).await;
    runner.terminate().await;
    runner.log("draining: new sessions refused").await;

    run(runner.addr, "1 + 1").await.unwrap_err();
    assert_eq!(runner.children().len(), 1, "the script is still there");
    assert_eq!(suspended.resume(41).await, MontyObject::int(42));

    assert!(runner.exited().await.success());
    let sessions = runner.logs("session");
    assert!(sessions.iter().any(|log| log["outcome"] == "closed"));
    assert_eq!(runner.logs("code runner stopped").len(), 1);
}
