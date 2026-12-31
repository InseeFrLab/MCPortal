# 0010. Code mode: scripts run by Monty in a separate runner

- Status: Accepted
- Date: 2026-12-31

## Context

Through `call_tool`, every intermediate result crosses the LLM's context. "Code mode" lets the
LLM write a short script that calls tools as functions and returns only its final result. rmcp
offers nothing for it.

Constraints: the endpoint is public and unauthenticated (ADR-0005); the gateway is stateless
(ADR-0002) and runs in small pods (256 Mi); a script must not bypass the validation, limits and
timeouts of `call_tool` (ADR-0004).

## Decision

- A new tool, `execute_code`, **disabled by default**. Scripts use the Python subset of
  [Monty](https://pydantic.dev/docs/monty/) (Rust, MIT, exact version pin).
- Scripts run in a **separate deployment, the runner**, shared by all clients, with one fresh
  `monty` process per script. It has no secret, no network egress, and accepts connections from the
  gateway only.
- The gateway drives the execution and makes every tool call itself, through the same `invoke()` as
  `call_tool`. The runner only asks for calls.
- Gateway and runner speak Monty's own public gRPC protocol. The runner is a relay to
  `monty subprocess` that does not decode messages. The gateway opens one connection per execution,
  so that the Kubernetes Service spreads scripts across runner pods.
- The runner bounds each message (`--max-message-mb`, 16 by default) well below the 256 MiB of the
  protocol: it holds several copies of a message per session, so its memory depends on this limit.
- The runner is a child subreaper and, at the end of each session, kills the processes that a worker
  left behind. This is defence in depth, on Linux only: an escaped process has the uid of the runner
  and can attack it, so the container remains the boundary. The system calls come from `rustix`,
  which avoids `unsafe` code.
- Callable tools: `inputSchema` and `outputSchema` must both compile (not configurable), and the tool
  must be read-only by default (`tool_policy`, overridable per server). Responses are validated
  against the `outputSchema` before the script reads them.

## Alternatives considered

- **Monty subprocess in the gateway pod**: nothing more to deploy, but an escape would reach the
  gateway's process, network and memory. A process boundary contains crashes, not escapes.
- **One pod per script or per client**: stronger isolation, but a warm pool of pods to maintain, and
  there is no client identity today. Reconsider if an upstream serves confidential data.
- **A separate MCP server using the gateway as a client**: no gateway change, but the tool policy
  and limits would live outside it.
- **Client-side execution**: complementary; it depends on each client having a sandbox.
- **Monty's commercial server**: same protocol, closed source. Remains a drop-in replacement.
- **Other engines** (QuickJS in WASM, V8, gVisor or microVM sandboxes with CPython): heavier to
  build or run for scripts that only orchestrate tool calls.

## Consequences

- A second image, Deployment, Service and NetworkPolicy. Isolation depends on the cluster actually
  enforcing NetworkPolicies.
- If the runner is down or full, only `execute_code` fails.
- Concurrent scripts share a runner pod: accepted while upstream data is public.
- One client can occupy every worker until per-client quotas exist (ADR-0005). Scripts also share the
  per-server permits (ADR-0004) with `call_tool`, so heavy use can get direct calls rejected.
- Requires Rust 1.98. Gateway and runner are released together.
- `outputSchema` being mandatory excludes some useful tools whose shape depends on the query; to be
  reviewed with usage data.
