# Heddle

<p align="center">
  <img src="docs/assets/heddle-icon.png" alt="Heddle circuit mark" width="256">
</p>

Rust LLM API harness — tool execution, streaming, edits, context management.

Heddle gives LLMs the ability to read, write, edit, and search files, run shell commands, and maintain persistent conversation sessions. Built on OpenRouter's OpenAI-compatible API with a headless JSON-over-stdio mode for embedding in other applications.

## Quick Start

```bash
cargo build --release

# Store your API key in the macOS login Keychain (the command prompts for it)
security add-generic-password -U -s heddle -a openrouter -w

# Run the interactive CLI
./target/release/heddle
```

The default model is `openrouter/free`. Override it with `HEDDLE_MODEL` or in your config file.

Use `heddle` for the REPL, one-shot prompts, ACP stdio, and diagnostics. The workspace also builds `heddle-tui`, `heddle-headless`, `eval`, and `export-schemas`.

## Changes from v2.1 through v2.9

| Version | User-visible behavior |
|---|---|
| v2.1 | The REPL and TUI share cached OpenRouter model discovery. Browse with `/models [query]` and inspect or switch with `/model [id]`. |
| v2.2 | A TUI permission denial can include guidance for the model. The transcript records the decision and its scope. [Permission denial steering](docs/permission-denial-steering.md) |
| v2.3 | TUI `/status` shows provider-reported prompt cache usage when available. |
| v2.4 | TUI turn summaries and `/changes` show file mutations from the current turn. |
| v2.5 | Stable system prefixes and sorted tool definitions support provider caching. The TUI reports prefix changes and tool wave progress. |
| v2.6 | `/provider [turn-id]` in either interactive frontend shows persisted provider-call telemetry. |
| v2.7 | Interrupted turns preserve partial assistant text. Resume repairs missing tool results with an explicit unknown outcome. Verify side effects before retrying an interrupted tool. |
| v2.8 | ACP stdio supports initialization, new sessions, streamed prompt updates, permission callbacks, and cancellation. |
| v2.9 | ACP clients can reload workspace-bound sessions, select a persona and sandbox, and resolve structured tool approvals. `heddle doctor --acp` checks local setup. [ACP and host integration](docs/acp.md) |

### Running inside Herdr

Launch `heddle` or `heddle-tui` directly in a Herdr pane. A Herdr build with Heddle integration shows when a turn is running or waiting for approval. With Herdr's session restore enabled, it reopens the active conversation in the same frontend.

The TUI collects streamed updates between draws on a 30 ms frame cadence. Keyboard input is polled between batches, and pending text and tool events stay queued in arrival order.

## Requirements

- The repository pins Rust 1.96.0 in `rust-toolchain.toml`.
- Configure a credential for the selected router, OpenRouter or Straitly.

## Configuration

Heddle applies defaults, global `~/.heddle/config.toml`, project `.heddle/config.toml`, and supported environment overrides in that order. Set `HEDDLE_HOME` to relocate the global directory. The TOML schema covers router credentials and model routing, generation and stream settings, permissions, workspace roots, sandbox profiles, context management, feature flags and hooks. [Configuration reference](docs/config.md) · [Config schema](schemas/config.schema.json) · [Hooks schema](schemas/hooks.schema.json)

Personas are Markdown files in discovered `.heddle/agents/` directories. The body supplies system instructions. Optional YAML fields are `name`, `description`, `model`, and `tools`. The filename stem provides the default name. For ACP, the tools list restricts the session and its child tool registry. Conclave role IDs and Heddle persona names are configured separately. [Discovery](docs/discovery.md) · [Role example and launch mapping](docs/acp.md)

## CLI usage

| Command | Purpose and flags |
|---|---|
| `heddle` | REPL. Use `--resume ID_OR_NAME` or `--fork ID_OR_NAME`. Piped stdin selects non-interactive mode. Use `--interactive` to force the REPL. |
| `heddle -p TEXT` or `heddle --prompt TEXT` | One-shot prompt. Optional `--agent NAME`, `--json`, and `--quiet`. |
| `heddle acp --stdio` | ACP v1 over stdin/stdout. Accepts `--agent NAME`, repeated `--add-dir ABS_DIR`, `--sandbox`, `--dangerously-skip-permissions`, `--process-per-session`, and `--trace-acp PATH` (use `-` for stderr). |
| `heddle doctor --acp` | Check local ACP configuration and provider setup. |
| `heddle-tui` | Terminal UI. Accepts `--resume ID`, `--fork ID`, `--model ID`, and `--session-name NAME`. |
| `heddle-headless` | Heddle’s native JSONL worker. Send configuration in its `init` request. [Headless protocol](docs/headless.md) |
| `eval list\|run\|aggregate\|compare` | Discover evaluations, run them, aggregate results, or compare runs. Use `eval <subcommand> --help` for option values and defaults. [Evaluation reference](docs/evals.md) |
| `export-schemas` | Write the checked-in config and hook schemas from Rust types. |

Use `heddle --help`, `heddle acp --help`, or `heddle-tui --help` for launch syntax.

### Slash Commands

| Command | Description |
|---------|-------------|
| `/help` | List available commands |
| `/clear` | Clear conversation context |
| `/exit`, `/quit` | Exit heddle |
| `/cost` | Show token usage and cost |
| `/status` | Show session status |
| `/context` | Show context size estimate and known model limit |
| `/models [query]` | List matching OpenRouter models with price/context metadata |
| `/model [name]` | Switch model or show current model details |
| `/tools` | List available tools |
| `/history [--limit N] [--search term]` | Show message history |
| `/compact` | Force context compaction |
| `/sessions` | List recent sessions |
| `/name <name>` | Name the current session |
| `/fork` | Fork the current session |
| `/restore <file> [version]` | Restore a file from backup |

Other REPL commands include `/provider [turn-id]`, `/workdirs`, `/add-workdir PATH`, `/remove-workdir PATH`, `/rewind list`, `/rewind to N [code|convo]`, `/tasks [clear]`, `/agents`, `/agent NAME` (inspect a persona), `/plan list`, `/plan load NAME`, `/stats [project]`, and `/paste [list|clear]`. Discovered skills also appear in `/help`.

The TUI command set is `/help`, `/status`, `/provider [turn-id]`, `/changes`, `/models [query]`, `/model [id]`, `/clear`, `/copy last`, `/copy turn`, `/export transcript`, `/quit`, and `/exit`.

Model metadata comes from OpenRouter's `/models` registry and is fetched lazily
the first time `/models`, `/model`, or `/context` needs it. If the registry is
unavailable, `/model <id>` warns and falls back to the existing switch behavior
so aliases, provider-native ids, and routed models can still be used. When
OpenRouter reports a different served model, the REPL prints it as
`[model: provider/model-id]`.

### Shell Commands

| Prefix | Behavior |
|--------|----------|
| `!command` | Run shell command, print output (not added to context) |
| `!!command` | Run shell command, print output and inject into agent context |

### Mentions

Reference files with `@` to inject their contents into your message:

```
you> Can you refactor @src/config/loader.rs to use async file reads?
  [injected] src/config/loader.rs (159 lines)
```

## Tools

The core tools are listed below. Session features and policy also control task, planning, and subagent tools.

| Tool | Category | Description |
|------|----------|-------------|
| `read_file` | read | Read file contents |
| `write_file` | write | Write/overwrite a file (creates parent dirs) |
| `edit_file` | write | Find-and-replace with fuzzy matching fallback |
| `glob` | read | Find files by glob pattern |
| `grep` | read | Search file contents by regex |
| `bash` | execute | Run shell commands |
| `web_fetch` | network | Fetch and extract content from URLs |
| `ask_user` | read | Ask the user a question (interactive only) |
| `save_memory` | write | Save persistent notes to project memory |

Tools can be filtered via the `tools` config field or `HEDDLE_TOOLS` env var.
See [Workspace Bash Sandbox](docs/sandbox.md) for the execution boundary and
the macOS runtime validation command.

### Large-file reads

`read_file` accepts optional 1-based, inclusive `start_line` and `end_line`
arguments. A range returns its exact requested and returned spans, the file's
total line and byte counts, and—when capped—a `next_start_line` continuation
hint. An unbounded read of a file over 200 lines receives the same bounded
result. Use `full_file: true` only when the entire file is genuinely needed;
it cannot be combined with a line range.

### Search backend

The `grep` tool prefers [ripgrep (`rg`)](https://github.com/BurntSushi/ripgrep)
when it is installed, and otherwise uses a compatible native Rust search.
Ripgrep is recommended for faster, more reliable large-repository search, but
is not a Heddle dependency and is never installed automatically.

Both paths use ripgrep's default Rust-regex syntax: literals, character
classes, grouping, repetition, alternation such as `one|two`, Unicode and
shorthand classes, and supported inline flags. Look-around, backreferences,
and PCRE2 syntax are not supported. Search results are bounded with a
refinement hint; `.env*` files are excluded from agent-visible results. See
[ripgrep's regex syntax](https://docs.rs/regex/latest/regex/#syntax). Results
are ordered by path and then line number on both search paths.

### Fuzzy Edit Matching

The `edit_file` tool tries 4 match levels when an exact match fails:

1. **Exact** — literal string match
2. **Whitespace-normalized** — collapse runs of whitespace
3. **Indent-flexible** — ignore leading indentation differences
4. **Line-fuzzy** — fuzzy per-line matching

If all levels fail, it reports the closest match with line number.

## Sessions

Sessions are persisted as JSONL files in `~/.heddle/projects/{encoded-path}/sessions/`.
Each subagent invocation also writes an event-level child transcript to
`~/.heddle/projects/{encoded-path}/sessions/subagents/{parent-session-id}/`.
These logs retain the child prompt, messages, tool calls and results, permission
decisions, provider telemetry, usage, and terminal errors for debugging.

### Resume / Fork a Session

Use `/sessions` to list recent sessions, `/name <name>` to label the current session, and `/fork` to branch the current session into a new one. Session JSONL files are written under `~/.heddle/projects/{encoded-path}/sessions/`; the headless mode can read them back via session APIs.

### Session Commands

- `/sessions` — list recent sessions with message counts and first user message
- `/name my-feature` — name the current session for easy recall
- `/fork` — fork the current session into a new one

## Context Management

Heddle manages context automatically to stay within model limits.

### Pruning

Old tool result messages are replaced with `[pruned — original: N chars]` placeholders. Recent messages within a protection window are preserved. Pruning is automatic after each agent turn.

### Compaction

When context usage exceeds the `compact_trigger` ratio (default 80%), heddle summarizes older messages using the `weak_model` into a `[Context Summary]` anchor message. This preserves key decisions, file paths, and tool outcomes while dramatically reducing token count.

- Automatic: triggers after each agent turn if a `weak_model` is configured
- Manual: use `/compact` to force compaction
- Depth cap: only one level of summarization (existing summaries are included in new ones, not nested)

## Memory

The `save_memory` tool lets the agent persist notes across sessions. Memory is stored as MEMORY.md files:

- **Project memory:** `~/.heddle/projects/{encoded-path}/memory/MEMORY.md`
- **Global memory:** `~/.heddle/memory/MEMORY.md`

Both are automatically loaded into the system prompt at session start (global first, then project).

## File History

Before every `write_file` or `edit_file` operation, heddle backs up the file's current contents. Backups are stored per-project using UUID-based versioning:

```
~/.heddle/projects/{path}/file-history/
  meta.json                    # maps UUID -> file path + version count
  {uuid}/v1.bak               # first backup
  {uuid}/v2.bak               # second backup (after content changed)
```

- Identical content is deduplicated (no new version if hash matches latest)
- Use `/restore <file>` to list available versions
- Use `/restore <file> <version>` to restore a specific version
- Old backups are cleaned up automatically (100MB default limit, oldest first)

## Permissions

The `approval_mode` setting controls which tool categories require user approval:

| Mode | Read | Network | Write | Execute |
|------|------|---------|-------|---------|
| `plan` | allow | allow | deny | deny |
| `suggest` | allow | allow | ask | ask |
| `auto-edit` | allow | allow | allow | ask |
| `full-auto` | allow | allow | allow | allow |
| `yolo` | allow | allow | allow | allow |

Workspace boundaries, the sandbox profile, and interactive approval rules also affect execution. [Interactive policy](docs/interactive-policy.md) · [Sandbox profiles](docs/sandbox.md)

When a tool requires approval, the CLI prompts with `[y/n/always]`. Choosing "always" approves that tool for the rest of the session.

## AGENTS.md

Heddle loads `AGENTS.md` files by walking up from the working directory to the home directory, plus `~/.heddle/AGENTS.md`. Files are concatenated farthest-first into the system prompt, so project-level instructions take precedence.

## Execution Modes

| Mode | Entry Point | Feature Defaults |
|------|-------------|------------------|
| **Interactive** | `heddle` | All features enabled |
| **Non-interactive** | `heddle` with piped stdin | history, status line and checkpoints off |
| **Headless** | `heddle-headless` | history, facets, status line, paste cache and checkpoints off |

See [docs/headless.md](docs/headless.md) for the headless JSON-over-stdio protocol.

## Architecture

```
src/
  types.rs          # Core message/tool types
  bin/              # heddle (CLI) and heddle-headless entry points
  config/           # TOML config loading, paths, feature flags
  provider/         # LLM API client (OpenRouter)
  agent/            # Agent loop (streaming + non-streaming)
  tools/            # Tool implementations + registry
  session/          # JSONL session persistence, resume, fork
  context/          # Pruning + compaction
  memory/           # Agent memory loader
  file_history/     # File backup, restore, cleanup
  history/          # Cross-session message history
  commands/         # Slash command framework
  permissions/      # Tool approval + permission checking
  cost/             # Token cost tracking + pricing
  cli/              # Interactive REPL (rustyline)
  headless/         # JSON-over-stdio adapter
  ipc/              # IPC types, codec, protocol versioning
  agents/           # Agent persona loading
  plans/            # Plan storage
  tasks/            # Task storage
  usage/            # Usage collector
  hooks/            # Pre/post-tool and prompt hooks
```

**Agent loop:** Send messages to the LLM. If it responds with tool calls, execute them, append results, and send again. Repeat until the LLM responds with text only. Both streaming (`run_agent_loop_streaming`) and non-streaming (`run_agent_loop`) variants live in `agent::loop_`.

**Types:** Message, tool, and IPC types are `serde`-derived structs in `src/types.rs` and `src/ipc/types.rs`. Tool parameter schemas are JSON values (OpenAI function format) stored on each `HeddleTool`.

## Development

Build, test, lint, and contributor docs live in [DEVELOPMENT.md](DEVELOPMENT.md). Quick recap:

```bash
cargo build --release
cargo test
cargo clippy --all-targets   # 0 warnings required
```

Integration tests against the real OpenRouter API are env-gated — see [DEVELOPMENT.md](DEVELOPMENT.md#integration--live-model-tests).

## Dependencies

- **[tokio](https://tokio.rs)** — async runtime
- **[reqwest](https://docs.rs/reqwest)** — HTTP client (rustls)
- **[serde](https://serde.rs) / serde_json / toml / serde_yaml** — serialization
- **[rustyline](https://docs.rs/rustyline)** — interactive line editor for the REPL
- **[dotenvy](https://docs.rs/dotenvy)** — `.env` loading
- **[wiremock](https://docs.rs/wiremock)** (dev) — HTTP mocking for provider tests

## License

MIT
