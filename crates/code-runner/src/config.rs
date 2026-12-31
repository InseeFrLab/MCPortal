//! Options of the runner. Each one is also an environment variable.

use std::{net::SocketAddr, path::PathBuf, time::Duration};

use clap::Parser;
use monty_proto::MAX_FRAME_LEN;

/// Default of [`Config::keepalive`].
const KEEPALIVE: Duration = Duration::from_secs(10);

/// Default of [`Config::connection_grace`].
const CONNECTION_GRACE: Duration = Duration::from_secs(30);

/// Highest [`Config::max_message_mb`]: the protocol allows no more (256 MiB).
const MAX_MESSAGE_MB: i64 = (MAX_FRAME_LEN >> 20) as i64;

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

    /// Largest message in either direction, in MiB (1 to 256). A larger one ends the session.
    ///
    /// The runner can hold several copies of a message for each session, so its memory depends on
    /// this. The gateway's `max_tool_result_mb` must stay below, with a margin: the limit applies
    /// to the encoded message, measured at up to 3.5 times the JSON (lists of short numbers), and
    /// one message can carry the results of several calls.
    #[arg(long, env = "CODE_RUNNER_MAX_MESSAGE_MB", default_value_t = 16,
          value_parser = clap::value_parser!(u32).range(1..=MAX_MESSAGE_MB))]
    pub max_message_mb: u32,

    /// Interval of the HTTP/2 pings, and how long to wait for their answer: a client that
    /// vanished without closing its connection is noticed within twice this. Not an option.
    #[arg(skip = KEEPALIVE)]
    pub keepalive: Duration,

    /// A connection is cut this long after the session timeout, counted from its opening. This is
    /// the time a client has to open its session, and the session to end. Not an option.
    #[arg(skip = CONNECTION_GRACE)]
    pub connection_grace: Duration,

    /// Kill every child of this process that is not a worker, at the end of each session. Only for
    /// a process that has no other children, after [`crate::sweep::become_subreaper`]. Not an
    /// option.
    #[arg(skip)]
    pub sweep: bool,
}

impl Config {
    /// [`Self::max_message_mb`] in bytes, at most [`MAX_FRAME_LEN`].
    pub(crate) fn max_message_len(&self) -> u32 {
        self.max_message_mb
            .saturating_mul(1 << 20)
            .min(MAX_FRAME_LEN)
    }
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
        assert_eq!(config.max_message_mb, 16);
        assert_eq!(config.keepalive, KEEPALIVE);
        assert_eq!(config.connection_grace, CONNECTION_GRACE);
        assert!(!config.sweep, "never on by default: it kills processes");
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
    fn message_limit_never_exceeds_the_protocol() {
        let config = parse(&["--max-message-mb=256"]).unwrap();
        assert_eq!(config.max_message_len(), MAX_FRAME_LEN);
        let config = parse(&["--max-message-mb=1"]).unwrap();
        assert_eq!(config.max_message_len(), 1 << 20);
        assert!(parse(&["--max-message-mb=0"]).is_err());
        assert!(parse(&["--max-message-mb=257"]).is_err());
    }

    #[test]
    fn zero_is_refused() {
        assert!(parse(&["--max-sessions=0"]).is_err());
        assert!(parse(&["--session-timeout-seconds=0"]).is_err());
    }
}
