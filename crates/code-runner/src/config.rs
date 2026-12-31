//! Options of the runner. Each one is also an environment variable.

use std::{net::SocketAddr, path::PathBuf, time::Duration};

use clap::Parser;

/// Default of [`Config::keepalive`].
const KEEPALIVE: Duration = Duration::from_secs(10);

/// Runs the code mode scripts of MCPortal, one `monty` process per script.
#[derive(Debug, Clone, Parser)]
#[command(version)]
pub struct Config {
    /// Address to listen on. There is no authentication: only the gateway must reach it.
    #[arg(long, env = "CODE_RUNNER_BIND", default_value = "127.0.0.1:50051")]
    pub bind: SocketAddr,

    /// Path of the `monty` binary, which must be executable.
    #[arg(
        long,
        env = "CODE_RUNNER_MONTY_BIN",
        default_value = "/usr/local/bin/monty"
    )]
    pub monty_bin: PathBuf,

    /// Scripts running at the same time. Beyond, a script is refused at once.
    #[arg(long, env = "CODE_RUNNER_MAX_SESSIONS", default_value_t = 4,
          value_parser = clap::value_parser!(u32).range(1..))]
    pub max_sessions: u32,

    /// Longest life of a session, in seconds. The worker is killed past it.
    #[arg(long, env = "CODE_RUNNER_SESSION_TIMEOUT_SECONDS", default_value_t = 120,
          value_parser = clap::value_parser!(u64).range(1..))]
    pub session_timeout_seconds: u64,

    /// Interval of the HTTP/2 pings, and how long to wait for their answer: a client that
    /// vanished without closing its connection is noticed within twice this. Not an option.
    #[arg(skip = KEEPALIVE)]
    pub keepalive: Duration,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Config, clap::Error> {
        Config::try_parse_from([&["mcportal-code-runner"], args].concat())
    }

    #[test]
    fn defaults() {
        let config = parse(&[]).unwrap();
        assert_eq!(config.bind.to_string(), "127.0.0.1:50051");
        assert_eq!(config.monty_bin, PathBuf::from("/usr/local/bin/monty"));
        assert_eq!(config.max_sessions, 4);
        assert_eq!(config.session_timeout_seconds, 120);
        assert_eq!(config.keepalive, KEEPALIVE);
    }

    #[test]
    fn options_of_the_helm_chart() {
        let config = parse(&[
            "--bind=0.0.0.0:50051",
            "--max-sessions=2",
            "--session-timeout-seconds=65",
        ])
        .unwrap();
        assert_eq!(config.bind.to_string(), "0.0.0.0:50051");
        assert_eq!(config.max_sessions, 2);
        assert_eq!(config.session_timeout_seconds, 65);
    }

    #[test]
    fn zero_is_refused() {
        assert!(parse(&["--max-sessions=0"]).is_err());
        assert!(parse(&["--session-timeout-seconds=0"]).is_err());
    }
}
