# MCPortal architecture

This document describes the code layout and the internals of the gateway. For usage, see
the [README](README.md). Design choices and their rationale are recorded as
[Architecture Decision Records](docs/adr/README.md), summarized in
[Design decisions](#design-decisions).

Guiding principle: **simplicity first**. The whole gateway in one crate, an immutable shared
state, no lock on the request path, and the MCP protocol delegated to the official SDK
[`rmcp`](https://crates.io/crates/rmcp).

## Overview

```text
                       ┌──────────────────────── MCPortal ────────────────────────┐
                       │                                                          │
 MCP client ──HTTP──▶  │  server.rs ──▶ gateway.rs (rmcp ServerHandler)            │
 (downstream) :8000    │  /mcp /health    ├─ search_tools ──▶ search.rs (BM25)      │
                       │  /ready          ├─ call_tool ─────▶ limits.rs ──┐         │
                       │                  ├─ send_feedback ─▶ logs        │         │
                       │                  └─ resources ─────▶ catalog.rs  │         │
                       │                                      guide.rs    ▼         │
                       │  state.rs  AppState ─────────────────────▶ upstream.rs ───┼──HTTP──▶ upstreams
                       │   ├─ config (fixed)                        (rmcp client)  │
                       │   ├─ upstreams (fixed)                                    │
                       │   └─ catalog: ArcSwap<ToolCatalog>  ◀── refresh          │
                       │                                         loop              │
 Prometheus ──HTTP──▶  │  /metrics :9090  ◀── telemetry.rs                         │
                       └──────────────────────────────────────────────────────────┘
```

## Layout

```text
.
├── Cargo.toml               package `mcportal` (the gateway) and workspace root
├── registry.yaml            demo registry
├── guide-ssp.md             deployment-specific guide (served after the generic guide)
├── src/
│   ├── main.rs              binary: reads the config, sets up logs and metrics, runs server::serve
│   ├── lib.rs               library root, suggested reading order
│   ├── config.rs            YAML registry types + validation (pure, no network)
│   ├── upstream.rs          one upstream server: connection, calls, health, tool cache
│   ├── state.rs             AppState, tool catalog, refresh loop
│   ├── search.rs            BM25 index (ToolIndex trait)
│   ├── gateway.rs           exposed MCP server: tools and resources
│   ├── catalog.rs           JSON content of the catalog://… resources
│   ├── guide.rs             guide assembly + guards against drift
│   ├── guide.md             generic guide, compiled into the binary
│   ├── limits.rs            concurrency semaphores
│   ├── server.rs            axum routers, /health, /ready, /metrics, graceful shutdown
│   └── telemetry.rs         tracing logs (JSON) + Prometheus export, metric names
├── crates/
│   └── code-runner/         `mcportal-code-runner`: runs the scripts of the code mode
│       ├── src/main.rs      binary: options, worker check, logs, signals
│       ├── src/config.rs    options and environment variables
│       ├── src/server.rs    gRPC server, admission, drain
│       ├── src/session.rs   one worker process: launch, relay, kill
│       ├── src/sweep.rs     kills the processes that a worker leaves behind
│       └── tests/           relay.rs (fake workers), monty.rs (real Monty)
├── tests/
│   ├── common/mod.rs        mock MCP upstream, gateway startup, test client
│   ├── gateway.rs           end-to-end tests (client → gateway → mock upstream)
│   ├── guide_drift.rs       consistency of the deployment guide with the real registry
│   └── chart_registry.rs    the gateway accepts the registry rendered by the Helm chart
├── benches/overhead.rs      overhead measurement (criterion)
├── deploy/
│   ├── helm/mcportal/       Helm chart (ConfigMap, Deployment, Service, Ingress…)
│   └── values-ssp.yaml      values of the SSP Cloud deployment
└── Dockerfile
```

All the logic lives in the **library** (`src/lib.rs`); `main.rs` only wires things
together. This is what lets the tests and the benchmark start a real in-memory gateway.

The repository is a Cargo workspace
([ADR-0011](docs/adr/0011-code-mode-crates.md)). The root package is the gateway, and the only
one built by default and shipped in the image; `--workspace` covers the crates in `crates/`
too. `mcportal-code-runner` runs the scripts of the code mode (see [Code runner](#code-runner));
the gateway does not use it yet.

## Modules

### `config`: the registry

`serde` types for the YAML file (`Config`, `GatewayConfig`, `UpstreamConfig`…) with
`deny_unknown_fields` and a default value for every key. `Config::load` resolves
`guide_path` relative to the registry file and checks that it exists. `Config::from_yaml`
allows testing without touching the disk.

### `upstream`: talking to an upstream server

One `Upstream` per registry server. It holds:

- **one rmcp connection shared** by all users. With Streamable HTTP, every call is an
  independent POST: a single client is enough for concurrent calls. The connection is
  opened when first needed and reopened if the transport closes. It is read lock-free
  (`ArcSwapOption`); a mutex only serializes connection attempts;
- **a semaphore** with `max_concurrency` permits;
- **the health state** (consecutive failures, last error, timestamps) and counters;
- **the tool list cache**, timestamped to honor `cache_ttl`.

The protocol version is negotiated in `Auto` mode: `server/discover` (2026-07-28) first,
then a fallback to `initialize` for older upstreams.

Every upstream error is translated into an `UpstreamError` (`Unavailable`, `Timeout`,
`Protocol`). A transport error invalidates the connection, which is reopened on the next
call. Only the connection that failed is invalidated: a late error on an old connection
does not close the one that replaced it.

The `timeout` of an operation covers **everything**, including waiting for a connection:
no call lasts longer than `timeout`. After a failed connection attempt, the failure is kept
for 5 seconds (`RECONNECT_COOLDOWN`): the calls waiting for this attempt, and those that
arrive during that window, fail immediately instead of each retrying in turn. Without it,
N calls to an upstream that accepts TCP connections but never answers would wait
N × `timeout`.

### `state`: the shared state

`AppState` is created once and shared through an `Arc`. It separates:

| Data | Lifetime | Access |
| --- | --- | --- |
| `config`, `upstreams`, `limits` | pod lifetime | direct read |
| `catalog: ArcSwap<ToolCatalog>` | replaced when an upstream changes its tools | lock-free `load()` |
| `ready: AtomicBool` | changes at startup and shutdown | atomic |

The `ToolCatalog` is **immutable**: the `exposed name → ToolEntry` table (a `BTreeMap`, for
a deterministic `tools/list` order) and the BM25 index. Each `ToolEntry` holds the exposed
definition (renamed to `{server}_{tool}`), the upstream name, the JSON Schema validator
compiled from `inputSchema` (used to validate `call_tool` arguments) and, when the tool
declares one, the validator compiled from `outputSchema` (`output_validator`). Schemas are
compiled at rebuild time, off the request path, whatever their root (object, array,
primitive: SEP-2106); a schema that cannot be compiled is logged with its server and tool,
and leaves the validator empty, without hiding the tool. `output_validator` is not used to
validate `call_tool` responses, which are relayed as is. `jsonschema` is built without
`resolve-http` and `resolve-file`: an external `$ref` makes the compilation fail instead of
being fetched.

To change the catalog, `rebuild_catalog` builds a new one alongside, then publishes it in
one go with `store()`. In-flight requests keep the old version until they finish: none of
them sees a half-built catalog. A lock serializes rebuilds, so that a stale version is
never published after a newer one.

### `search`: BM25 search

`Bm25ToolIndex` relies on the `bm25` crate with a French tokenizer (accents removed, stop
words, stemming). Quality mostly comes from the document indexed for each tool:

- the exposed name, split on `_` and repeated (to give it more weight);
- the server's name, domain, tags and description;
- the tool's description;
- the names and descriptions of its parameters.

The module depends only on `rmcp::model::Tool`, behind the `ToolIndex` trait, so it can be
extracted (separate crate or contribution to rmcp).

### `gateway`: the exposed MCP server

`Gateway` implements `ServerHandler` **by hand** rather than with the `#[tool]` macros,
because the tool list depends on the upstreams. The arguments of the gateway's tools are
`serde` + `schemars` structs (`SearchToolsArgs`, `CallToolArgs`, `SendFeedbackArgs`); their
`///` comments become the JSON Schema descriptions seen by the LLM.

`CallToolArgs` mirrors the protocol shape exactly (`name` + `arguments` as a JSON object):
the target tool's arguments are only known at runtime, so they are not typed.

Relaying a call is split in two. `Gateway::invoke` resolves, validates, limits, calls and
records; it returns the upstream response untouched, or an `InvokeError` whose `Display` is
the message written for the LLM. `Gateway::forward` adapts a client request to it
(cancellation token, progress token, MRTR fields) and turns the error into an `isError`
result.

Each `search_tools` result carries the exposed name, server, title, description, full
`input_schema`, `annotations` and BM25 `score`, plus `output_schema` (the upstream's
`outputSchema`, as declared) when the tool declares one; the key is omitted otherwise. The
`catalog://servers/{name}/tools` inventory returns the same `output_schema` field.

### `catalog` and `guide`: the resources

`catalog.rs` produces the resources' JSON from the current state, on every read: there is
no second source of truth. `guide.rs` assembles `catalog://guide`: the generic guide
(`src/guide.md`, compiled into the binary), then the deployment guide re-read from disk. It
can also extract the servers and tools cited by a guide, which the drift tests use.

### `limits`: concurrency

One semaphore **per server** (`max_concurrency`), acquired within `acquire_timeout_seconds`.
There is no global limit: it would couple the servers to one another (see
[ADR-0004](docs/adr/0004-per-server-concurrency-limits.md)). Permits are released automatically when the `CallPermit` is dropped, including on error or
cancellation. Past the timeout, the call is rejected with a readable message.

### `server` and `main`: HTTP and lifecycle

`router()` mounts rmcp's MCP service on `gateway.http.path`, with:

- `legacy_session_mode(false)`: every request is handled without a session;
- `json_response(true)`: plain JSON response when the tool emits no notification (rmcp
  switches back to SSE otherwise);
- a `Host` header check, disabled by default (suited to running behind an ingress).

`serve()` starts the background tasks (initial load, refresh, metrics port) and handles
shutdown.

### `telemetry`: logs and metrics

`tracing` logs on standard output, as flattened JSON. Metrics through the `metrics` facade,
aggregated by the Prometheus recorder. All metric names are grouped in
`telemetry::metric`.

## Lifecycle of a `call_tool` call

```text
client ──tools/call {name: "call_tool", arguments: {name, arguments}}──▶ rmcp ──▶ Gateway::call_tool
  1. parse CallToolArgs                     failure → JSON-RPC invalid_params error
  2. catalog.load()                         lock-free read of the current version
  3. resolve the exposed name               unknown → isError + close names (BM25)
  4. JSON Schema validation                 invalid → isError + list of errors
  5. limits.acquire (server permit)         timeout exceeded → isError "saturated"
  6. upstream.call_tool                     timeout, cancellation, progress relay
  7. upstream result returned as is         upstream error → readable isError
  8. metrics + "tool call" log
```

Steps 2 to 8 are `Gateway::invoke`, called through `Gateway::forward`, which turns an
`InvokeError` into the `isError` result. A direct call to `{server}_{tool}` skips step 1.

The upstream result (`content`, `structuredContent`, `isError`, `_meta`) is never
re-wrapped: images, embedded resources and structured content go through untouched.

### Two levels of error

| Situation | Response |
| --- | --- |
| Malformed request (arguments of our tools cannot be deserialized) | JSON-RPC error |
| Anything the LLM can fix or work around: unknown tool, invalid arguments, saturation, unreachable upstream, timeout, tool error | `CallToolResult` with `isError: true` and an actionable message |

This is what the MCP spec recommends: clients often display JSON-RPC errors opaquely,
whereas an `isError` is read by the LLM.

### Relaying to the upstream: tricky points

- **Cancellation**: if the downstream client cancels (`context.ct`) or the timeout expires,
  the call's future is dropped and `notifications/cancelled` is sent upstream.
- **Progress**: the rmcp client imposes its own `progressToken` on every request (a counter
  per connection). So we send the request, read the chosen token
  (`RequestHandle::progress_token`), then register the "upstream token → downstream client"
  route in the `ProgressRouter` **of that connection**. A notification without a route is
  dropped: either the client asked for no progress (rmcp still sends a token upstream), or,
  in theory, it arrived in the few microseconds between the send and the registration,
  which is negligible next to an HTTP round trip. The downstream client receives its own
  token.
- **Multi-round-trip requests (MRTR)**: an upstream `InputRequiredResult` is returned as is
  to the downstream client. When the client calls `call_tool` again with `inputResponses` /
  `requestState`, these fields are forwarded upstream. The gateway keeps no state between
  rounds.

## Upstream refresh and health

```text
startup ──▶ initial_load: all upstreams in parallel ──▶ ready = true
                                                                │
              one task per upstream, every probe_interval_seconds
                                                                ▼
              cache older than cache_ttl? ──yes──▶ full tools/list
                     │                              └─ list changed? ──▶ rebuild_catalog
                     no
                     └──▶ lightweight probe (first page of tools/list)
              then: record_probe → health, mcportal_upstream_up metric
```

An upstream becomes `unavailable` after `failure_threshold` consecutive failures. Its last
known tools stay in the catalog; a call is still attempted, which allows the upstream to be
recovered without waiting for the next probe.

## Concurrency and threads

Multi-threaded `tokio` runtime; each HTTP request is a task. Rules followed:

- no blocking call on the request path (the guide is read with `tokio::fs`);
- `std::sync::Mutex` only for very short critical sections, without `await`;
- `ArcSwapOption` for the upstream connection (lock-free read on every call), and a
  `tokio::sync::Mutex` held only while connecting, so that two simultaneous requests open
  only one connection;
- `ArcSwap` for data read everywhere and written rarely (the catalog).

## Startup and shutdown

```text
startup : Config::load ─▶ logs ─▶ Prometheus ─▶ listen on ports ─▶ /health = 200
          ─▶ initial_load (in the background) ─▶ /ready = 200

SIGTERM : /ready = 503 ─▶ axum stops accepting connections and waits for in-flight requests
          ─▶ background tasks cancelled ─▶ exit
```

`/health` does not depend on the upstreams: a failing upstream must not cause the gateway
to restart. `/ready` waits for the first tool load, so that a new pod does not receive
traffic with an empty catalog during a rolling update.

In Kubernetes, the Helm chart passes the registry through unchanged, except
`gateway.http.bind` (always `0.0.0.0:8000`) and, when a guide is given,
`gateway.catalog.guide_path`. A hash of the ConfigMap in the pod annotations
(`checksum/config`) turns every config change into a rolling update. The chart derives the
termination grace period and the ingress read timeout from the largest `timeout` of the
enabled servers, so that a deployment does not cut in-flight calls.

## Code runner

`mcportal-code-runner` ([ADR-0010](docs/adr/0010-code-mode-separate-runner.md)) relays each gRPC
stream to a `monty subprocess` of its own. The protocol is Monty's (`monty-proto`): one gRPC
message is one `[u32 LE length][bytes]` frame on the worker's standard input or output. The runner
decodes no message and does not link the interpreter.

```text
stream opened ──▶ permit? ──no──▶ refused at once (cause `capacity`, or `server_shutdown`)
                    │ yes
                    ▼
        launch `monty subprocess`, empty environment, no shell
                    ▼
        relay both ways, until the first of: client closed or lost, worker ended,
                    │                        frame too large, session timeout
                    ▼
        kill and reap the worker ──▶ sweep ──▶ log line ──▶ release the permit ──▶ end the stream
```

- **The permit outlives the worker**, and the stream ends last: a client that saw its stream end
  finds the place free. One exception, below: a killed worker that cannot be reaped.
- **Leftover processes**: Monty starts none, but a script that escaped it could, and `setsid()` would
  keep them out of reach. The binary is a child subreaper, so such a process becomes its child when
  the worker dies. The sweep kills and reaps every child that is not a live worker, until none is
  left or for 2 s. It runs at the end of each session, and in the background when a worker cannot be
  launched, since leftovers may have used up the pids. Linux only, and off when the library is
  embedded, as in the tests.
  **This is defence in depth, not a guarantee**: an escaped process has the uid of the runner, so it
  can attack the runner itself, read the other workers through `/proc`, or fork faster than the
  sweep. The container is the boundary.
- **The end of a session is bounded**: normally a few milliseconds, at most 7.5 s. A process started
  by an escaped worker can trace it (`ptrace`), and the dead worker cannot be reaped until that one
  dies too. So the wait lasts 500 ms, followed by a sweep, three times at most. After that, an error
  is logged, the permit is released, and the wait goes on in the background.
- **Runner killed by SIGKILL**: nothing is cleaned up, and a worker that is computing can outlive it.
  In a container, the kernel kills every process with the main one; elsewhere, look for remaining
  `monty subprocess` processes.
- **The session timeout covers the whole exchange**, including a send to a client that stopped
  reading. A slot of the outgoing channel is reserved for the final status, so sending it never waits.
- **Message size**: at most `--max-message-mb`, checked on the announced length before any
  allocation, by tonic from the client and by `read_frame` from the worker. Past it, the session ends
  with the cause `protocol_violation`, in both directions, and a message that says which side sent
  it. `monty-pool` reports it as `PoolError::Disconnected` with this cause.
- **Memory**: the runner itself holds up to 6.5 times `--max-message-mb` per session, measured with a
  client that sends without reading: about 105 MiB per session by default, on top of the workers.
- **Stalled client**: a client that answers the pings but does not read keeps the last messages of
  its session in memory after the end. Its connection is cut 30 s after the session timeout, counted
  from its opening. A session must thus be opened within these 30 s to have its full time: clients
  open one connection per execution, and use it at once. Meanwhile, `--max-sessions` does not limit
  this memory, since the place is already free: each ended session was measured at up to about 5.4
  times `--max-message-mb`. Only the cut of the connections does, and the fact that the gateway is
  the only client.
- **Streams per connection**: `--max-sessions` + 1, so that the one in excess is refused with a cause
  instead of waiting in the client.
- **Vanished gateway**: HTTP/2 pings every 10 s, with 10 s to answer. Its workers are freed within
  20 s, without waiting for the session timeout.
- **Startup**: `<monty-bin> --version` must succeed, otherwise the runner exits with an error.
- **SIGTERM, Ctrl-C**: new sessions are refused, those in progress finish, then the process exits.
  Connections still open 5 s after the last session are cut. In the worst case, this takes the
  session timeout + 7.5 s (end of session) + 5 s: 132.5 s by default. Workers have their own process
  group, so Ctrl-C in a terminal does not reach them.
- **Logs**: JSON on standard output, level fixed at `info` (`RUST_LOG` is ignored). They never carry
  the content of a message. The worker's standard error is discarded for the same reason: a panic
  message can quote the script.

| Option | Variable | Default | |
| --- | --- | --- | --- |
| `--bind` | `CODE_RUNNER_BIND` | `127.0.0.1:50051` | listening address; no authentication, only the gateway must reach it |
| `--monty-bin` | `CODE_RUNNER_MONTY_BIN` | `/usr/local/bin/monty` | the `monty` binary |
| `--max-sessions` | `CODE_RUNNER_MAX_SESSIONS` | `4` | scripts at the same time, at least 1; beyond, refused at once |
| `--session-timeout-seconds` | `CODE_RUNNER_SESSION_TIMEOUT_SECONDS` | `120` | longest life of a session, at least 1 |
| `--max-message-mb` | `CODE_RUNNER_MAX_MESSAGE_MB` | `16` | largest message in either direction, in MiB, from 1 to 256 (limit of the protocol). The gateway's `max_tool_result_mb` must stay well below: an encoded result was measured at up to 3.5 times its JSON, and one message can carry several results |

Each stream, refused ones included, produces one `"message": "session"` line:

| Field | Content |
| --- | --- |
| `outcome` | `closed` (by the client: normal end, or a script it gave up on), `disconnected`, `worker_exited`, `out_of_memory`, `session_timeout`, `frame_too_large` (from the worker), `protocol_violation` (message too large from the client); refused: `capacity`, `server_shutdown`, `worker_unavailable` |
| `duration_ms` | life of the session, 0 if refused |
| `exit_code` | only when the worker ended by itself; absent if a signal killed it |

## Observability

| Metric | Type | Labels |
| --- | --- | --- |
| `mcportal_tool_calls_total` | counter | server, tool, status |
| `mcportal_tool_call_duration_seconds` | histogram | server |
| `mcportal_gateway_overhead_seconds` | histogram | — |
| `mcportal_upstream_up` | gauge | server |
| `mcportal_inflight` | gauge | server |
| `mcportal_ratelimit_rejections_total` | counter | scope (always `server`) |
| `mcportal_search_queries_total` | counter | — |
| `mcportal_catalog_tools` | gauge | — |
| `mcportal_feedback_total` | counter | server |

`status` values: `ok`, `tool_error`, `upstream_error`, `timeout`, `rejected`, `invalid`,
`cancelled`. No metric carries a user identifier or a value chosen by the client, to avoid
a cardinality explosion: a call to a name missing from the catalog is counted with
`server="unknown"` and `tool="unknown"`, and the requested name (truncated to 128
characters) only appears in the log (`requested_tool`).

Each relayed call produces a `"message": "tool call"` log with `server`, `tool`, `status`,
`via` (`direct` for a client request), `duration_ms` and `upstream_ms`. Feedback from
`send_feedback` carries `"label": "FEEDBACK"`.

The endpoint is public and unauthenticated, so free text is capped: `search_tools.query`
at 500 characters, `send_feedback.author` at 200 and `send_feedback.feedback` at 4000. A
longer value is rejected with a tool error that tells the LLM to shorten it.

## Testing strategy

| Level | Where | What is checked |
| --- | --- | --- |
| Unit | `#[cfg(test)]` in each module | config, BM25, semaphores, extraction of guide citations, schema compilation, error messages of a relayed call |
| Integration | `tests/gateway.rs` | end to end with real mock MCP servers: search (including `output_schema`), calls, structured results relayed as is, errors, timeout, saturation, catalog, guide, progress, older clients, graceful shutdown |
| Guide drift | `tests/guide_drift.rs` (ignored by default) | cited servers enabled in the registry; cited tools present on the real upstreams |
| Helm chart | `.github/workflows/chart.yml`, `tests/chart_registry.rs` (ignored by default) | rendered manifests valid for Kubernetes, computed timeouts, only the MCP path exposed; rendered registry accepted by `Config::load`; pods replaced on a config change (kind) |
| Code runner, relay | `crates/code-runner/tests/relay.rs` | fake workers and a bare gRPC client: every abnormal end of a session frees its place (stalled or vanished client, hung worker, oversize message, stalled connection), leftover processes killed without harm to the other sessions, worker that cannot be reaped, no message content in the logs |
| Code runner, Monty | `crates/code-runner/tests/monty.rs` (ignored by default, needs `MONTY_BIN`) | real `monty` and `monty-pool` client: script, capacity, abandon, session timeout, oversize message, no process left, empty environment, SIGTERM during a script |
| Performance | `benches/overhead.rs` | direct call vs through the gateway |

## Design decisions

The **why** behind the structural choices is recorded as Architecture Decision Records in
[`docs/adr/`](docs/adr/README.md), so that each decision can be challenged, and superseded,
with full knowledge of the trade-offs. Summary:

| ADR | Decision | Main rejected option |
| --- | --- | --- |
| [0002](docs/adr/0002-mcp-2026-07-28-stateless.md) | MCP 2026-07-28, stateless: any pod serves any request | MCP sessions (would require sticky sessions) |
| [0003](docs/adr/0003-no-configuration-hot-reload.md) | Config change = rolling update | Hot reload (pointless without sessions) |
| [0004](docs/adr/0004-per-server-concurrency-limits.md) | Concurrency limit per server | Global limit (couples the servers without protecting the gateway) |
| [0005](docs/adr/0005-no-authentication-in-v1.md) | No authentication, no per-user limit in V1 | Per-IP limit (ineffective with Claude.ai connectors) |
| [0006](docs/adr/0006-bm25-search.md) | BM25 search with the `bm25` crate | tantivy / DuckDB (oversized) |
| [0007](docs/adr/0007-catalog-as-resources.md) | Catalog exposed as resources | Catalog tools, hand-written inventory |
| [0008](docs/adr/0008-prometheus-metrics.md) | Prometheus metrics on a private port | Metrics computed from logs |
| [0009](docs/adr/0009-no-upstream-sse-transport.md) | No upstream `sse` transport | Implementing a deprecated transport |
| [0010](docs/adr/0010-code-mode-separate-runner.md) | Code mode scripts run by Monty in a separate runner | Monty subprocess in the gateway pod |
| [0011](docs/adr/0011-code-mode-crates.md) | Cargo workspace for the code mode | Everything in the root crate |

## Overhead measurement

Measured locally with `cargo bench --bench overhead`:

| Path | Median time |
| --- | --- |
| client → upstream | ~0.95 ms |
| client → gateway → upstream | ~1.8 ms |
| `search_tools` (no upstream) | ~0.87 ms |

The overhead (~0.9 ms) mostly comes from the extra HTTP hop; the gateway's own processing
(resolution, validation, semaphores) is negligible. Plain JSON responses rather than an SSE
stream (`json_response`) reduced it by about 20%.
