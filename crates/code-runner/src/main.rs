//! `mcportal-code-runner` binary: checks the worker, sets up logs and signals, runs
//! [`mcportal_code_runner::serve`].

use anyhow::Context;
use clap::Parser;
use mcportal_code_runner::{Config, serve, session::check_worker, sweep::become_subreaper};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};
use tracing::Level;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut config = Config::parse();
    // The level is fixed, without RUST_LOG: no dependency can be made to log what it relays.
    tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_current_span(false)
        .with_max_level(Level::INFO)
        .init();

    // Registered first, so that a signal received during startup is not lost.
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;

    // Here and not in the library: this process has no children but the workers.
    config.sweep = become_subreaper().context("preparing the sweep of leftover processes")?;
    check_worker(&config.monty_bin).await?;
    let listener = TcpListener::bind(config.bind)
        .await
        .with_context(|| format!("listening on {}", config.bind))?;
    tracing::info!(
        addr = %listener.local_addr()?,
        max_sessions = config.max_sessions,
        session_timeout_seconds = config.session_timeout_seconds,
        max_message_mb = config.max_message_mb,
        "code runner started"
    );

    serve(listener, config, async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
    .await?;
    tracing::info!("code runner stopped");
    Ok(())
}
