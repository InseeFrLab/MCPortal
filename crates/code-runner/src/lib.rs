//! Code mode runner: relays each gRPC stream of the gateway to its own `monty subprocess`
//! (see `docs/adr/0010-code-mode-separate-runner.md`).
//!
//! The protocol is Monty's own (`monty-proto`): one gRPC message is one frame,
//! `[u32 LE length][bytes]`, on the standard input or output of the worker. The runner never
//! decodes a message and does not link the interpreter.
//!
//! - [`config`]: options and environment variables.
//! - [`server`]: gRPC server, admission (capacity, shutdown) and drain.
//! - [`session`]: one worker process, from its launch to its death.
//! - [`sweep`]: the processes that a worker leaves behind.

pub mod config;
pub mod server;
pub mod session;
pub mod sweep;

pub use config::Config;
pub use server::serve;
