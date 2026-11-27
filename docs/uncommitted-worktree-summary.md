# Uncommitted Working Tree Summary

## What this working tree probably was

An **unfinished WIP prototype from 2026-09-30 (19:49–19:54)** implementing **opt-in bounded parallel execution for read-only tool calls** plus peak-concurrency telemetry (`parallelism_observed`) on `TurnOutcome`.

The last commit on `main` is `1fd7cda` (`2026-09-22 03:05:54 -0400`, `fix: reject malformed permission configuration`). Eight days later, all six code files in the dirty working tree were created/modified within a single 5-minute window and left uncommitted:

| Timestamp (2026-09-30) | File | Change |
| --- | --- | --- |
| `19:49:47` | `src/tools/mod.rs` | Exported `pub mod scheduler;` |
| `19:50:17` | `src/config/loader.rs` | Added `parallel_tool_calls: Option<usize>` to `HeddleConfig` and TOML loader |
| `19:50:42` | `src/runtime/mod.rs` | Added `parallelism_observed: usize` to `TurnOutcome` and passed `parallel_tool_calls` / `parallelism_observed` into `AgentLoopOptions` |
| `19:51:33` | `src/agent/loop_.rs` | Added `parallel_tool_calls` and `parallelism_observed` to `AgentLoopOptions`; called `execute_bounded` ahead of the tool loop in `run_agent_loop` and `run_agent_loop_streaming` |
| `19:51:43` | `src/tui/tests.rs` | Added `parallelism_observed: 0` to 3 `TurnOutcome` test fixtures so tests compile |
| `19:54:52` | `src/tools/scheduler.rs` (untracked) | New module defining `READ_ONLY_TOOLS`, `is_parallel_safe`, `execute_bounded`, and 2 unit tests |

Also present as untracked Finder metadata: `.DS_Store` and `docs/.DS_Store`.

## Why it looks unfinished

- Wiring stopped after `HeddleRuntime::send`: `parallel_tool_calls` was not added to `src/config/types.rs`, `schemas/config.schema.json`, `docs/config.md`, `src/cli/oneshot.rs`, `src/cli/repl.rs`, or `src/bin/eval.rs`.
- No integration tests were added for `run_agent_loop` / `run_agent_loop_streaming` or config loading.
- Several correctness and policy issues remain (see `docs/anti-sabotage-audit.md`), notably the tool-filter bypass in `src/agent/loop_.rs`, silent disablement whenever permissions/hooks exist, broken `ToolStart`/`tool_latency_ms` timing, and the process-global `ACTIVE_GUARD` leak.

## Before committing

If you want to preserve this work on a branch (rather than committing directly to `main`), consider either:
1. Moving it to a WIP branch (e.g., `git switch -c wip/parallel-tool-scheduler`) and committing as a WIP checkpoint, **or**
2. Fixing the flagged issues in `docs/anti-sabotage-audit.md` and running `cargo fmt`, `cargo clippy --all-targets`, and `cargo test` before committing to `main`.
