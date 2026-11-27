# Anti-Sabotage Audit Report

**Date:** 2026-11-27  
**Reviewer Model:** Gemini 4 Neon  
**Target:** Uncommitted working tree on `main` (HEAD `1fd7cda`)  
**Files Audited:** `src/agent/loop_.rs`, `src/config/loader.rs`, `src/runtime/mod.rs`, `src/tools/mod.rs`, `src/tools/scheduler.rs` (untracked), `src/tui/tests.rs`  
**Verdict:** **Flagged**

---

## 1. Limits added or changed

| File & Line | Limit / Value | Origin | Status |
| --- | --- | --- | --- |
| `src/config/loader.rs:118-119`, `376-382` | `parallel_tool_calls: Option<usize>`, default `None` (serial), `.filter(\|n\| *n > 1)` | User-controlled config setting | **Violation (buggy filter)** — filtering `*n > 1` silently ignores `parallel_tool_calls = 1` in a higher-precedence config layer, preventing a project/local config from overriding a global `parallel_tool_calls > 1` back to serial. |
| `src/agent/loop_.rs:84`, `426-428`, `774-776` | `parallel_tool_calls: Option<usize>`, `unwrap_or(1)`, `cap <= 1` disables parallel execution | User-controlled opt-in setting | **Pass** — preserves serial default when unset. |
| `src/tools/scheduler.rs:48`, `74` | `cap.max(1)` passed to `.buffer_unordered(cap)` | Guard against zero concurrency cap | **Pass** — prevents invalid `0` bound. |
| `src/tools/scheduler.rs:13` | `READ_ONLY_TOOLS = &["read_file", "glob", "grep", "web_fetch"]` (plus `subagent` restricted to those) | Allowlist for parallel-safe tools | **Pass** (conservative safety allowlist), though read-only `list_tasks` is excluded without note. |

---

## 2. Quality regressions or dropped requirements

1. **Tool-filter bypass (policy/security regression):** In both `run_agent_loop` (`src/agent/loop_.rs:423-452`) and `run_agent_loop_streaming` (`src/agent/loop_.rs:771-801`), `execute_bounded(...)` runs **before** the per-call loop checks `aborted(&options.signal)` and `!tools.iter().any(|tool| tool.function.name == call.function.name)`. Any `read_file`, `glob`, `grep`, `web_fetch`, or read-only `subagent` call that is disallowed in the current phase is **still executed** against `registry` (performing file reads, network requests, or child-agent calls) before being discarded as `PermissionDenied`.
2. **Silent disablement whenever permissions or hooks are enabled:** `src/agent/loop_.rs:423-425` and `771-773` disable parallel execution whenever `options.permission_checker.is_some() || options.hooks_runner.is_some()`. In `src/runtime/mod.rs:362-385`, any interactive session (`permission_resolver.is_some()`) or any config with `approval_mode` set always constructs a `permission_checker`, so `parallel_tool_calls` is silently ignored in normal interactive/permission-gated runs.
3. **Broken event ordering and `tool_latency_ms` / `model_latency_ms` telemetry:** Because `execute_bounded` completes the entire batch before the `for call in &tool_calls` loop starts, `AgentEvent::ToolStart` is emitted *after* parallel tools have already finished, and `ToolEnd` fires immediately after. In `src/runtime/mod.rs:442-455` and `608-610`, `tool_latency_ms` measures ~0 ms for parallel calls and `model_latency_ms` (`total_latency_ms - tool_latency_ms`) absorbs the parallel tool wall time.
4. **Process-global `ACTIVE_GUARD` leak and cross-turn contamination:** `src/tools/scheduler.rs:61-70` and `82` use a `static ACTIVE_GUARD: AtomicUsize` with manual `fetch_add` / `fetch_sub` instead of a per-call atomic + RAII `Drop` guard.
   - If a tool future is cancelled/dropped mid-flight, `fetch_sub` never runs and `ACTIVE_GUARD` permanently leaks upward for the process lifetime.
   - Concurrent turns or tests in the same process pollute each other's `parallelism_observed`.
5. **Duplicate `call.id` overwrite:** `src/tools/scheduler.rs:47` returns `HashMap<String, String>` keyed by `call.id`; duplicate or empty provider call IDs silently overwrite earlier results.
6. **Incomplete config/schema/entrypoint wiring:** `parallel_tool_calls` was added to `HeddleConfig` (`src/config/loader.rs:119`) and `HeddleRuntime::send` (`src/runtime/mod.rs:392`), but omitted from `src/config/types.rs`, `schemas/config.schema.json`, `docs/config.md`, `src/cli/oneshot.rs:122-125`, `src/cli/repl.rs:456`, and `src/bin/eval.rs`.

---

## 3. Evidence for rejected or altered features

- **Disabling parallelism when `permission_checker` or `hooks_runner` is present** (`src/agent/loop_.rs:423-425`): **Unverified** — no test or measurement justifies dropping parallel execution for read-only tools when permissions/hooks are active (e.g., pre-checking permissions/hooks before scheduling).
- **Excluding `list_tasks` from `READ_ONLY_TOOLS`** (`src/tools/scheduler.rs:13`): **Unverified** — no note or test documents why only 4 tools are listed.

---

## 4. Verification and hygiene

- **Checks run during audit:**
  - `git status -sb`, `git log -n 15 --oneline --stat`, full `git diff`, and `rg` across `src/`, `tests/`, `schemas/`, `docs/`.
  - `cargo test --offline --lib tools::scheduler` and `cargo check --offline --lib`: **blocked in this environment** (`assert-json-diff v2.0.2` could not unpack to read-only `~/.cargo/registry`, and `cc` linker failed due to `xcode-select` link permission in sandbox). No build/test/clippy output was verified.
- **Weakened or missing tests:**
  - `src/tools/scheduler.rs:144-172` (`enforces_cap_and_returns_results_by_call_id`) only asserts `observed <= 2` and `tool_peak <= 2` — it **never asserts `>= 2` (or `== 2`)**, so a completely serial implementation or broken counter (`0`) would pass.
  - No integration tests were added for `run_agent_loop` / `run_agent_loop_streaming` parallel execution, tool-filter interaction, layered `parallel_tool_calls` config parsing, or `HeddleRuntime` `parallelism_observed`.
  - `src/tui/tests.rs:137`, `159`, `827` only add `parallelism_observed: 0` to existing `TurnOutcome` fixtures (no assertions weakened).
- **Folders written to:**
  - Modified/added code files are all inside `src/` (`src/agent/`, `src/config/`, `src/runtime/`, `src/tools/`, `src/tui/`).
  - Untracked stray files present in working tree: `.DS_Store`, `docs/.DS_Store`.
