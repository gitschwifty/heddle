# ACP stdio

Launch `heddle acp --stdio` from an ACP v1 client. Each stdin or stdout line carries one JSON-RPC 2.0 object. Diagnostics go to stderr. The native `heddle-headless` worker has a separate [IPC contract](headless.md).

Run `heddle doctor --acp` in the target project to check the local router credential, provider construction, permission rules, and configured sandbox runtimes. Success exits zero and prints a JSON object such as:

```json
{"ok":true,"transport":"stdio","protocolVersion":1,"agentCapabilities":{"loadSession":true},"router":"openrouter"}
```

A setup failure exits nonzero. The diagnostic does not send a model request or test external client connectivity.

## Trace a launch

```sh
heddle acp --stdio --trace-acp ./heddle-acp.jsonl
heddle acp --stdio --trace-acp - 2>heddle-acp.stderr
```

Pass the option in the host’s agent launch arguments. A relative path resolves in the launch directory. Heddle creates a new file with owner-only permissions on Unix and reports an error if the path already exists. With `-`, trace records share stderr with diagnostics. Stdout carries only ACP traffic.

Each trace line contains `direction` (`in` from the client, `out` from Heddle) and the parsed JSON-RPC `frame`. Outbound records are written before delivery. Malformed JSON produces an inbound `parseError` record with line and column. Write and flush failures end the connection with an error. The outer server records each frame once, including when using isolated session workers.

Traces include prompt and tool content. Heddle applies its credential redaction to strings and credential-named fields. Treat traces as private conversation data. The [replay fixture](../tests/fixtures/acp/permission-turn.jsonl) shows the record format for an approved turn followed by a rejected turn. Its placeholders bind the workspace, agent version, and actual permission request ID during replay.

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

**Conclave.** Select the native backend for the installed executable. For an installed engineer role:

```sh
CONCLAVE_HEDDLE_BIN=/absolute/path/to/heddle conclave run --role engineer --backend heddle-acp "Review the current diff"
CONCLAVE_AGY_BIN=/absolute/path/to/agy conclave run --role engineer --backend agy-acp "Review the current diff"
```

Conclave maps the role profile’s ACP settings to launch flags and matches tool permissions against `toolCall.name`. Its reusable host can request process-per-session isolation. Conclave owns its operator approval and loopback APIs.

**Dockyard.** Select **Heddle ACP** or **agy ACP** in the runtime catalogue. The adapter launches the corresponding executable with `acp --stdio --add-dir CWD --sandbox`. Its role option adds `--agent NAME`. When resuming, the adapter checks `loadSession` and sends the saved session ID. A missing Heddle transcript produces a correlated invalid-params error (−32602, `session not found`), allowing Dockyard to announce its fallback to a new session. Corrupt transcripts and workspace mismatches produce distinct diagnostics.
