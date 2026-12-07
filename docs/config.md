# Configuration

Heddle uses a two-layer TOML configuration: global settings in `~/.heddle/config.toml` and project-specific overrides in `.heddle/config.toml`. Values merge with last-write-wins: defaults < global < local < env vars.

## Config File Locations

| Location | Purpose |
|---|---|
| `~/.heddle/config.toml` | Global defaults (model, credential reference, system prompt) |
| `.heddle/config.toml` | Project overrides (checked in or gitignored) |

Override the global config directory with `HEDDLE_HOME`:

```bash
HEDDLE_HOME=.heddle-dev cargo run --bin heddle   # use a dev config
```

## Full Reference

```toml
# ── Identity / API ──────────────────────────────────
# Store the actual value in macOS Keychain first:
# security add-generic-password -U -s heddle -a openrouter -w
# Heddle checks keychain:heddle/openrouter by default. `OPENROUTER_API_KEY`
# overrides Keychain/config (useful for CI and headless).
# `api_key = "sk-or-..."` remains supported as a legacy plaintext fallback.

# Select Straitly instead of the default OpenRouter router when needed.
# Its default endpoint is https://api.straitly.ai/v1.

# ── Router endpoint ─────────────────────────────────
# base_url = "https://openrouter.ai/api/v1"       # Custom API base URL (or HEDDLE_BASE_URL)

# ── Model Selection ─────────────────────────────────
model = "openrouter/free"      # Primary model (or HEDDLE_MODEL)
# weak_model = "openrouter/free"             # Cheap model for compaction/summaries (or HEDDLE_WEAK_MODEL)
# editor_model = "openrouter/free"           # Model for edit operations

# Heddle fetches OpenRouter `/models` metadata lazily for cost estimates,
# `/models [query]`, `/model [id]`, and `/context` model-limit reporting.

# ── API Parameters ──────────────────────────────────
max_tokens = 4096              # Max generated response tokens (or HEDDLE_MAX_TOKENS)
temperature = 0.7              # Sampling temperature (or HEDDLE_TEMPERATURE)
openrouter_routing = "balanced" # "balanced" | "nitro" | "exacto"
# A stream can run indefinitely while it remains active. This is the maximum
# idle time between received response bytes; default: 600 seconds (10 minutes).
stream_idle_timeout_secs = 600 # Or HEDDLE_STREAM_IDLE_TIMEOUT_SECS
# Separate deadline for nonempty content/tool deltas, reasoning text or opaque
# reasoning data, and finish events. Comments, role/usage-only chunks, and empty
# deltas do not renew it. Zero uses the default; healthy progress can continue
# beyond the deadline's total duration. Timeout stops the turn without replay.
stream_progress_timeout_secs = 600 # Or HEDDLE_STREAM_PROGRESS_TIMEOUT_SECS

# ── Session Behavior ────────────────────────────────
system_prompt = "You are..."   # Custom system prompt
approval_mode = "suggest"      # "suggest" | "auto-edit" | "full-auto" | "plan" | "yolo"
# instructions = ["CONTRIBUTING.md"]  # Additional instructions appended to system prompt
tools = ["read_file", "write_file", "edit_file", "glob", "grep", "bash"]  # Enabled tools (or HEDDLE_TOOLS)
web_fetch_allow_private_addresses = false  # Allow web_fetch to reach localhost/private IPs

# ── Context Management ──────────────────────────────
doom_loop_threshold = 3        # Identical tool iterations before stopping
parallel_tool_calls = 1        # Concurrent read-only calls per wave (1–8)
budget_limit = 5.0             # Max cost in dollars before stopping
compact_trigger = 0.8          # Context usage ratio that triggers compaction
prune_protect = 40000          # Recent token window protected from pruning
prune_minimum = 4              # Minimum eligible messages for compaction
compact_buffer = 0.5           # Buffer ratio after compaction

[app_attribution]              # Optional OpenRouter dashboard attribution
referer = "https://github.com/gitschwifty/heddle"
title = "Heddle"
categories = "cli-agent"

# ── Feature Flags ───────────────────────────────────
[features]
checkpoints = true             # Session checkpoints
history = true                 # Session history logging
usage_data = true              # Token usage tracking
facets = true                  # System facets in prompt
file_history = true            # File backup before edits
paste_cache = true             # Paste buffer
status_line = true             # Status line display
hooks = true                   # Hook execution (see docs/hooks.md)
tasks = true                   # Task tracking

# ── Permissions ─────────────────────────────────────
[permissions]
allow = ["read(*)", "glob(*)"]         # Always allow
deny = ["bash(rm *)", "write(.env*)"]  # Always deny
ask = ["write(*)", "edit(*)"]          # Prompt for approval

# Only project config can grant additional workspace roots. Relative paths
# resolve from the project directory containing .heddle/.
[workspace]
additional_roots = []

# ── Developer Sandbox ───────────────────────────────
[sandbox]
# Named Bash policy for interactive sessions. The default is "developer".
# Evals always enforce "strict", regardless of this setting. Headless workers
# retain the configured profile (and therefore default to "developer").
profile = "developer"            # "developer" | "strict"
# Curated commands on macOS. An empty list leaves only platform commands in PATH.
runtimes = ["rust", "python", "node", "go"]
# Extra host paths that the experimental developer Bash sandbox must neither
# read nor write. Entries must be absolute; keep personal paths in global
# ~/.heddle/config.toml rather than committing them to project config.
deny_paths = ["/Users/me/private", "/Volumes/work-secrets"]

# Headless workers can read the same TOML shape from an explicit file passed as
# config.runtime.config_path in their init request. This is particularly useful
# with isolated headless mode, which otherwise intentionally avoids ambient
# global and project config discovery.
# By default, headless ignores every TOML credential reference (including this
# one) and uses only the selected router's inherited environment variable.

# ── Hooks ───────────────────────────────────────────
# See docs/hooks.md for full reference
[[hooks.pre_tool]]
# command must name an installed guardrail
command = "my-guardrail"
matchers = { tool = "bash" }

# ── Router credentials (optional override) ───────────
# Heddle defaults to keychain:heddle/openrouter. Keep this table at the end:
# TOML fields after a table header belong to it.
[routers]
active = "straitly" # "openrouter" | "straitly"

[routers.straitly]
credential = "keychain:heddle/straitly"

# To use OpenRouter (the default) with a non-default Keychain item instead:
# [routers.openrouter]
# credential = "keychain:work/openrouter"

# Exclude an unreliable OpenRouter upstream provider everywhere:
# [routers.openrouter]
# ignore_providers = ["relace"]

# Or limit an exclusion to one model. Values are OpenRouter provider slugs and
# are sent as `provider: { ignore: [...] }` on matching requests.
# [routers.openrouter.models."deepseek/deepseek-v4-flash"]
# ignore_providers = ["relace"]
```

## Environment Variable Overrides

| Env Var | Overrides |
|---|---|
| `OPENROUTER_API_KEY` | OpenRouter credential (overrides Keychain/config; useful for CI/headless) |
| `STRAITLY_API_KEY` | Straitly credential when `routers.active = "straitly"` |
| `HEDDLE_MODEL` | `model` |
| `HEDDLE_WEAK_MODEL` | `weak_model` |
| `HEDDLE_BASE_URL` | `base_url` |
| `HEDDLE_MAX_TOKENS` | `max_tokens` |
| `HEDDLE_TEMPERATURE` | `temperature` |
| `HEDDLE_STREAM_IDLE_TIMEOUT_SECS` | `stream_idle_timeout_secs` |
| `HEDDLE_STREAM_PROGRESS_TIMEOUT_SECS` | `stream_progress_timeout_secs` |
| `HEDDLE_OPENROUTER_ROUTING` | `openrouter_routing` |
| `HEDDLE_APP_REFERER` + `HEDDLE_APP_TITLE` | `app_attribution.referer` + `app_attribution.title` |
| `HEDDLE_APP_CATEGORIES` | `app_attribution.categories` |
| `HEDDLE_APPROVAL_MODE` | `approval_mode` |
| `HEDDLE_TOOLS` | `tools` (comma-separated) |
| `HEDDLE_WEB_FETCH_ALLOW_PRIVATE_ADDRESSES` | `web_fetch_allow_private_addresses` |
| `HEDDLE_HOME` | Global config directory |

For OpenRouter credentials, the order is `OPENROUTER_API_KEY` → a usable
credential reference (default: `keychain:heddle/openrouter`) → legacy
`api_key`. If the default or configured reference cannot be read, Heddle keeps
checking the remaining sources and reports no credential only when none is
available. Env vars always win over file config.

## Headless Router Credentials

Headless workers deliberately do **not** read ambient Keychain references by
default. Their `init.config.credential_source` is optional and defaults to:

```json
{ "source": "environment" }
```

In that mode, Heddle uses only `OPENROUTER_API_KEY` or `STRAITLY_API_KEY` for
the selected router. A supervisor such as Orboros should resolve its own
credential and pass it to the worker through that environment variable; raw
credentials must never be included in the JSONL protocol.

Select the actual request router directly in the same `init.config` object:

```json
{ "router": "straitly" }
```

The only supported values are `"openrouter"` and `"straitly"`. This takes
precedence over any TOML router selection, so an isolated worker does not need
a config file merely to choose its gateway. It is separate from optional
`routing` metadata such as `upstream_provider` or `grouping_id`.

Keychain use is an explicit opt-in per worker:

```json
{
  "source": "keychain",
  "reference": "keychain:heddle/straitly"
}
```

The reference is non-secret metadata. With this choice, Heddle resolves only
that Keychain item for the selected router. An unavailable opted-in reference
causes initialization to fail with its service/account diagnostic; it never
falls back to ambient TOML credentials.

`balanced` leaves OpenRouter's default provider routing intact. `nitro` prefers
highest-throughput providers. `exacto` requests OpenRouter's quality-first
provider variant, which is useful when tool-call reliability matters more than
price or speed. Heddle already sends tools for agent turns, so OpenRouter's
Auto Exacto may apply under `balanced`; use `exacto` to request it explicitly
for every request, including summaries and compaction.

## Model Registry UX

In the interactive CLI and TUI, `/models [query]` lists matching OpenRouter model IDs
with input/output price per million tokens, context length, max output, and
modality. `/model` with no arguments shows the active model plus known registry
metadata. `/model <id>` looks up the requested id before switching; known models
show price/context details, unknown models warn, and registry fetch failures
warn without blocking the switch. For other routers, `/model <id>` switches
directly on the current router without consulting OpenRouter.
[OpenRouter model catalog API](https://openrouter.ai/docs/api/api-reference/models/get-models)

The registry fetch starts on demand and times out after 10 seconds. A successful
result stays in memory for the session. Interactive sessions using the official
OpenRouter endpoint also save a snapshot under `$HEDDLE_HOME/cache/` (default
`~/.heddle/cache/`). If a later session cannot fetch the catalog, it labels and
uses that snapshot. Custom endpoints use their own session cache. Missing
pricing is shown as unknown. Registry prices are estimates for the listed models.

`max_tokens` remains an explicit override. When it is unset, CLI `/context`
reports the registry context length when available, and compaction can use
metadata already loaded in the session. Routed IDs such as `openrouter/free`,
`openrouter/auto`, or fallback `models` arrays may be served by a different
underlying model; when OpenRouter includes that model id in a response, Heddle
prints it in the REPL as `[model: provider/model-id]`. The TUI status line and
`/status` command show this as `configured-model:routed-model`, for example
`openrouter/free:openai/gpt-oss-120b`.

### Provider prompt prefixes

Heddle reuses the serialized, name-sorted tool schemas across turns in a session. Each request uses the definitions allowed by its active tool filter. The prefix tracker checks the leading system messages and effective tool definitions for changes independently of appended conversation history. Stable inputs allow the upstream provider to reuse a matching prefix; cache availability and reported hits depend on the router and model.

## JSON Schema / Taplo Autocomplete

Generated JSON schemas live in `schemas/`:

- `schemas/config.schema.json` — full config schema
- `schemas/hooks.schema.json` — hooks config schema

The `.taplo.toml` at repo root associates `.heddle/config.toml` files with the config schema, giving you autocomplete and validation in editors that support taplo.

Regenerate schemas after changing config schema definitions:

```bash
cargo run --bin export-schemas
```

## Merge Order

```
defaults → ~/.heddle/config.toml → .heddle/config.toml → env vars
```

For most fields, last value wins. Exceptions:

- **Permissions**: Kept as separate layers for precedence resolution (deny takes priority across all layers, including in yolo mode). Session initialization rejects malformed rules, unknown names, empty patterns, invalid path/host globs, and non-string entries. Diagnostics identify the layer (starting at 1), rule list, and entry index (starting at 0), without printing the pattern.
- Global hooks apply directly. To authorize reviewed workspace hooks, add a key under `[trusted_hook_workspaces]` in the global config. The quoted key is the canonical project directory and the value is the lowercase SHA-384 digest of the exact local `.heddle/config.toml` bytes (`shasum -a 384 .heddle/config.toml`). Editing the local file invalidates the grant.
- The global config and launch environment control authenticated provider URLs, credential references, router selection, approval mode and private-address fetching. Set launch variables explicitly when moving settings from a project dotenv file.
- **Instructions**: Local replaces global (not concatenated)
