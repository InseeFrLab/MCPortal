# 0011. Cargo workspace for the code mode

- Status: Accepted
- Date: 2026-12-31

## Context

MCPortal is a single crate (*simplicity first*). The code mode (ADR-0010) needs a second binary, the
runner, whose dependencies and image must stay apart from the gateway's. Driving a script (batching
its calls, applying limits) does not depend on the gateway either.

## Decision

The repository becomes a Cargo workspace:

- the root package `mcportal`: binary and image unchanged;
- `crates/code-runner`: the runner binary, which does not link the interpreter;
- `crates/code-mode`: the execution loop used by the gateway. It depends neither on rmcp nor on
  `mcportal`, and defines two traits: `ToolDispatcher` (how a tool is called, implemented by MCPortal
  on `invoke()`) and `CodeRuntime` (the engine: Monty, and a scripted one in the tests).

The tool policy, configuration and metrics stay in MCPortal. The crates are not published.

## Alternatives considered

- **Everything in the root crate**: the runner image would build the whole gateway, and the code
  mode would be coupled to its types.
- **Separate repositories**: the gateway and the runner must be released together.

## Consequences

- Commands take `--workspace`; the Dockerfile copies `crates/`.
- Another Python engine fits behind `CodeRuntime`; another language would also change the guide and
  what the LLM writes.
