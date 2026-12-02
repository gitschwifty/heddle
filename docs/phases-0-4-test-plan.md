# Heddle Phases 0–4 Test Plan

Scope includes the Phase 0 fast-forward `2f26601`, changes through `ebe90e6`, and static-review fixes in `bcb9431`. Run Cargo tests and live smoke only when local execution is authorized.

## Quick / Zero-Build Checks

**Estimate** 1–2 min from the repository root with the pinned toolchain installed.

```sh
git status --short --branch
git log --oneline 2f26601^..bcb9431
git diff --check 2f26601^..bcb9431 && git diff --check && git diff --cached --check
cargo fmt --all --check
test ! -e target
```

**Pass** The six phase commits and review fix are present. Whitespace and formatting checks exit zero, and `target/` is absent. Leave the existing untracked audit file alone.

## Free Local Tests & Hands-On Verification

**Automated estimate** 5–15 min with a warm Cargo cache, 15–30 min for a fresh build. Run the macOS contract from a normal terminal that can apply Seatbelt.

```sh
CARGO_TARGET_DIR="$PWD/target" cargo test --lib --test headless_replay --test headless_send --test runtime_facade --test agent_parallel_tools --test agent_tool_filter_enforcement --test tools_subagent --test config_loader --test schema_drift
CARGO_TARGET_DIR="$PWD/target" cargo test --test workspace_bash_runtime_live -- --nocapture
```

**Pass** IPC replay fixtures match and the supplied hook governs the delegated call. Cancel/resume preserves completed results, records every later call as interrupted in model order, and flushes those records before turn finalization. Read waves respect the parallelism cap, write and Ask barriers, and phase filters. Child terminal failures override interim text, and usage and denial guidance reach the expected consumers. Oversized hooked output uses one artifact with visible feedback. On macOS, any Seatbelt or Xcode skip leaves that contract unverified.

**Hands-on estimate** 15–25 min. Use a running loopback OpenAI-compatible server with streaming and tool calling. Set `HEDDLE_LOCAL_MODEL` to its served model ID and adjust the loopback URL below if needed. Prepare the fixture from the repository root.

```sh
CARGO_TARGET_DIR="$PWD/target" cargo build --bin heddle-tui
heddle_tui="$PWD/target/debug/heddle-tui"
heddle_smoke=$(mktemp -d "${TMPDIR:-/tmp}/heddle-smoke.XXXXXXXX")
mkdir -p "$heddle_smoke/home" "$heddle_smoke/work"
awk 'BEGIN { for (i=0; i<3000; i++) print "artifact smoke payload"; print "ARTIFACT-TAIL" }' > "$heddle_smoke/work/large.txt"
cat > "$heddle_smoke/home/config.toml" <<'TOML'
parallel_tool_calls = 2
approval_mode = "suggest"
[sandbox]
profile = "strict"
runtimes = ["rust", "python", "node", "go"]
[[hooks.post_tool]]
command = "printf smoke-hook-feedback"
matchers = { tool = "read_file" }
TOML
(cd "$heddle_smoke/work" && HEDDLE_HOME="$heddle_smoke/home" HEDDLE_BASE_URL=http://127.0.0.1:8000/v1 OPENROUTER_API_KEY=local-smoke "$heddle_tui" --model "${HEDDLE_LOCAL_MODEL:?set your local model ID}")
```

- **Waves** Request two reads in one batch, then a write to `wave.txt`, then a read of `wave.txt`. Observe overlapping reads, a drained wave before approval, and a final read that sees the approved write. Cancel a second batch mid-wave and check the saved tool result IDs. A model that emits separate calls makes the overlap check inconclusive.
- **Children** Request a read-only delegated read with `tools: ["read_file"]`. Check the approval view shows the subset and `read_only` while hiding the prompt. Observe the running and terminal cards, then check `/status` for parent plus child totals. Try `timeout_secs: 0` and confirm the guard rejects it. Use the mock suite above for deterministic provider failures and iteration exhaustion.
- **Denial** Request a write to `denied.txt`. Press **G**, enter “Propose a patch only”, and submit. Verify the note appears in the denied tool result in session JSONL, the model continues, and `denied.txt` is absent.
- **Artifacts** Ask for `read_file` with `full_file: true` on `large.txt`. Check for one new output file in the session’s adjacent `.artifacts/` directory, one matching `heddle-artifact://` reference, and inline hook feedback. Reopen that reference with `max_bytes: 4096`, following the returned `start_byte` cursor to `ARTIFACT-TAIL`.
- **Bash** On macOS, request `cargo --version; python3 --version; node --version; go version` and approve. Check the installed runtimes resolve. Then request `printf smoke > ../outside.txt` and approve. The strict sandbox must reject the write, and `outside.txt` must be absent.
- **Cleanup** Exit the TUI and stop any loopback server started for this plan. Run `test -n "$heddle_smoke" && trash "$heddle_smoke"`. From the repo root, run `trash target` only if this plan created the directory.

## Paid / Costs-Money Checks

**Optional live provider smoke** 5–10 min, before cleanup. Repeat the child, denial, and artifact checks using a billed, tool-capable OpenRouter model. Set `HEDDLE_PAID_MODEL` and export an authorized `OPENROUTER_API_KEY` first.

```sh
(cd "$heddle_smoke/work" && env -u HEDDLE_BASE_URL HEDDLE_HOME="$heddle_smoke/home" "$heddle_tui" --model "${HEDDLE_PAID_MODEL:?set the billed model ID}")
```

Parent turns and delegated child calls incur provider token charges. Pass when the live run matches the local lifecycle, denial, and artifact signals above.
