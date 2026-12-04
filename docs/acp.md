# ACP stdio

Launch `heddle acp --stdio` from an ACP v1 client. Each stdin or stdout line carries one JSON-RPC 2.0 object. Diagnostics go to stderr. The native `heddle-headless` worker has a separate [IPC contract](headless.md).

Run `heddle doctor --acp` in the target project to check the local router credential, provider construction, permission rules, and configured sandbox runtimes. Success exits zero and prints a JSON object such as:

```json
{"ok":true,"transport":"stdio","protocolVersion":1,"agentCapabilities":{"loadSession":true},"router":"openrouter"}
```

A setup failure exits nonzero. The diagnostic does not send a model request or test external client connectivity.

## Session lifecycle

1. Send `initialize` with a numeric protocol version. Read the negotiated version, agent info, and `agentCapabilities.loadSession`.
2. Send `session/new` with an existing absolute `cwd` and `mcpServers: []`. Save the returned `sessionId`. External MCP servers are unsupported.
3. Send `session/prompt` with the session ID and an ordered array of text blocks. Read `session/update` notifications and answer permission requests while the prompt is outstanding. The prompt response carries `stopReason`.
4. To interrupt, send a `session/cancel` notification with the session ID and **no request ID**. A cancelled turn replies to the outstanding prompt with `{"stopReason":"cancelled"}`. Late permission replies cannot approve a later call. Closing stdin cancels active turns and drains their final responses.
5. On a fresh initialized connection, send `session/load` with the original workspace, exact Heddle session UUID, and empty MCP list. Consume replayed user/assistant chunks and tool call/result updates **before** the empty success result. Send the next prompt on the same ID. A busy session rejects a concurrent prompt or load. Reconnect with the original persona if one was selected.

Example client frames, each on its own line (send the prompt after substituting the returned session ID):

```jsonl
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}
{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/absolute/project","mcpServers":[]}}
{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"SESSION_ID","prompt":[{"type":"text","text":"Review the diff."}]}}
{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"SESSION_ID"}}
{"jsonrpc":"2.0","id":4,"method":"session/load","params":{"cwd":"/absolute/project","sessionId":"SESSION_ID","mcpServers":[]}}
```

Heddle checks the transcript header against the UUID and canonical workspace and reports unreadable or malformed history. Replay includes conversation records across context resets. The model resumes from the active context following the last reset. Interrupted tool calls with missing results are marked as having an unknown outcome. Loading history never executes those calls. Session stores and IDs belong to the agent that created them.

## Structured approvals

For a tool requiring approval the server sends a separate JSON-RPC request. The host correlates the reply by the outer request ID, uses `toolCallId` to group updates, and uses `toolCall.name` for role-policy lookup. Display the title, kind, redacted input, and any explanatory content to the operator. For example:

```json
{"jsonrpc":"2.0","id":"approval-id","method":"session/request_permission","params":{"sessionId":"SESSION_ID","toolCall":{"toolCallId":"call-1","name":"bash","title":"bash","kind":"execute","rawInput":{"command":"pwd"}},"options":[{"optionId":"allow_once","kind":"allow_once","name":"Allow once"},{"optionId":"allow_always","kind":"allow_always","name":"Allow this tool for this session"},{"optionId":"reject_once","kind":"reject_once","name":"Deny"}]}}
```

Reply with a selected option or a cancelled outcome:

```jsonl
{"jsonrpc":"2.0","id":"approval-id","result":{"outcome":{"outcome":"selected","optionId":"allow_once"}}}
{"jsonrpc":"2.0","id":"approval-id","result":{"outcome":{"outcome":"cancelled"}}}
```

Send exactly one response per callback. Unknown selections, malformed responses, and cancelled outcomes deny the operation. An always-allow choice covers that tool in the live session. New processes start with fresh approvals. Normal ACP launches consult the client even for locally allowed top-level tools. Local denials are terminal. `--dangerously-skip-permissions` automatically approves local requests for confirmation. Tool availability, sandbox restrictions, and the configured local policy still apply.

## Roles, sandbox, and client launch settings

- `--agent NAME` loads a discovered Heddle persona. For example, save the file below as `.heddle/agents/reviewer.md` and launch `heddle acp --stdio --agent reviewer --sandbox`.
- `--sandbox` selects the strict sandbox profile, disables ambient command hooks, and takes extra workspace grants only from the host. Repeated `--add-dir ABS_DIR` grants additional existing workspace directories. [Sandbox](sandbox.md) · [Configuration](config.md)
- `--process-per-session` starts an independent Heddle worker for each session on the same client connection. Each worker owns its cwd, runtime, and permission state.
- The stdio server reads Heddle configuration and router credentials in the target session context. A host’s role JSON is separate from Heddle TOML or persona frontmatter.

```markdown
---
name: reviewer
description: Inspect changes and report regressions.
tools: [read_file, glob, grep]
---
Review the requested changes and cite the relevant files.
```

**Conclave.** Select its registered `agy-acp` backend and set the executable for the process that launches agents (including the ACP host when using one). For an installed role named `engineer`:

```sh
CONCLAVE_AGY_BIN=/absolute/path/to/heddle conclave run --role engineer --backend agy-acp "Review the current diff"
```

Conclave maps the role profile’s ACP `agent`, `sandbox`, `add_dirs`, and `dangerously_skip_permissions` to launch flags. Its `tool_permissions` entries match Heddle tool names. A reusable host can request process-per-session isolation. Conclave owns its operator approval and loopback APIs. Heddle communicates with that host over the child’s stdio.

**Dockyard.** Its current `agy-acp` adapter launches `agy acp --stdio --add-dir CWD --sandbox`. Its role option adds `--agent NAME`. When the adapter hardcodes the program name, prepend a private directory to **Dockyard’s** PATH containing an executable named `agy` with this script (replace both absolute paths):

```sh
#!/bin/sh
case "$1" in
  acp) exec /absolute/path/to/heddle "$@" ;;
  *)   exec /absolute/path/to/real/agy "$@" ;;
esac
```

Select the existing adapter in Dockyard. It handles prompt streaming, structured approvals, and cancellation. Its current launch path rejects resume before contacting the agent. Clients that issue `session/load` can use Heddle’s replay directly. The executable installed by this repository is `heddle`; a host that exposes a separate `heddle-acp` backend should map it to the same command and arguments.
