# Astynomux local protocol 1.12

The daemon owns sessions, processes, terminal grids, live UI trees, conversations, per-pane agent state, per-session mailboxes and configured schedules. A connection is one control transaction or one opt-in stream: terminal rows, a retained tree, a conversation, global agent state or one addressed mailbox. A connection is not the lifetime of a session.

## Endpoint, framing and versions

The daemon listens only on its private **filesystem AF_UNIX stream socket**. There is no TCP listener, HTTP, relay, TLS, login or daemon handshake. Access grants control of the daemon user's processes. Do not expose this socket on a network listener. `socket_path` defaults to `data_dir/astynomux.sock`, with `data_dir` defaulting to `~/.local/share/astynomux`. Local clients and the daemon must select the same config (default `~/.config/astynomux/config.toml`, or `--config PATH`).

For direct SSH, one authenticated SSH exec channel (no PTY) runs `astynomux-cli ssh-stdio` on the daemon host. The helper connects one local socket, copies stdin to the socket and socket replies to stdout, and writes diagnostics only to stderr. It neither launches the daemon nor interprets records. Open a fresh channel wherever this document calls for a fresh connection. The version, framing, stream semantics, and authority of a socket holder are identical.

For relay, the daemon still listens only on its private socket. An explicitly started `astynomux-cli relay-serve` pairs outbound through the relay, authenticates the desktop's pinned key, then bridges that circuit to one fresh daemon socket. There is no relay request type. Disconnect releases viewers, not processes. Re-subscribing yields fresh snapshots, not replay of uncertain inputs or a log of output the daemon no longer retains.

Each record is one UTF-8 JSON **object** followed by LF (`0a`). Escape newlines inside strings. Do not pretty-print, use a BOM, send blank lines, or repeat object keys. JSON whitespace, including CR immediately before LF, is accepted. Read through LF, not to the end of one socket read: a record can span reads, and a read can contain several records. EOF before LF is truncation, even if the pending JSON would otherwise parse. A **request** may contain at most 1,048,576 bytes before LF (including any CR/whitespace). An oversize request is rejected without waiting for LF. Replies, especially initial snapshots, may exceed 1 MiB. Read attached streams incrementally rather than reading until EOF or accumulating all frames.

Every request, reply, stream frame and terminal event has these **top-level** fields:

| Field | Meaning |
|---|---|
| `version` | Object with required unsigned 64-bit integer `major` and `minor`. Current control writers use `{"major":1,"minor":12}`. Plain terminal frames, `ended` and `detached` retain 1.0; Kitty frames retain 1.4 and retained-tree snapshots/updates retain 1.8. |
| `type` | Required case-sensitive string identifying the request or reply. Values below are literal. |

All other fields are siblings of `type`, except for explicitly nested objects below. JSON field order does not matter. Receivers validate the version **before dispatching the payload**; an unknown major in a syntactically valid envelope gets `unsupported_version` even if the type is unfamiliar or its fields do not match v1. An ill-formed/missing version is `invalid_message`. Replies to incompatible requests use the daemon's own version.

Within a major, accept every minor and ignore unknown record fields. Minor revisions may add optional/defaulted fields or new opt-in requests; they cannot remove or repurpose fields, change defaults, add a new color variant to an existing stream, or introduce a mandatory event into it. Do not send a new operation and assume an older peer implements it: an unknown request type is `invalid_message`. Unknown error codes are still failures. Incompatible grammar, ordering or semantic changes require a new major. There is no negotiation or downgrade on an established connection.

Counts, positions, daemon session/pane/item IDs and revisions are JSON integers, never decimal strings. IDs, revisions and history positions are unsigned 64-bit; handle them without rounding (particularly in JavaScript). Harness tool IDs, option IDs and native generation keys are opaque **strings**. `cols`, `rows` and physical-column coordinates are unsigned 16-bit. Strings, including paths and argv, are Unicode. Paths use the host's native syntax. Session and pane IDs are local to a daemon's data directory and survive restart with that directory's [checkpoint](PERSISTENCE.md). Stream revisions are not restart tokens.

The local desktop may start a bundled or independently selected core with a separate, private supervisor. Its per-launch authority is kept in private config-scoped storage, never in the public socket protocol, argv or the environment inherited by sessions. Graceful stop compares the confirmed activity fingerprint again at admission shutdown. After an explicit timeout, only that supervisor can force its still-owned child; a PID or executable name is not proof. A legacy, manual, PATH, overridden or remote daemon is never an update target. `astynomux-core --release-info` prints `{version,protocol_major,protocol_minor}` for a trusted binary without starting it.

## Requests and one-shot replies

Open a **fresh connection for each control request**. Write one request and read one reply, then close. No request IDs, pipelining or unsolicited events on control connections. `attach`, `subscribe`, `subscribe_tree`, `subscribe_conversation` and `inbox` are viewer streams; `launch_harness` is a foreground process lease, not a viewer. Use separate controls while subscribed. Wait for the preceding reply if ordering matters. Concurrent controls from independent clients have no client-defined ordering.

| Request `type` | Payload fields | Success reply |
|---|---|---|
| `core_info` (1.12) | Read-only capability probe. Optional 32-byte random `challenge`. | `core_info`: `release` (package version), `activity` (`active_sessions`, display sample `names`, opaque `fingerprint`), optional `proof` bound to this launch, challenge, version and activity. No stop operation is available on the daemon socket, including via SSH or relay. |
| `list` | None. | `sessions` |
| `create` | `name`: required string. `repo`: optional absolute path string or `null` (default). `command`: array of strings (default `[]`); nonempty = executable followed by literal argv. `cols`, `rows`: initial dimensions, default 80, 24. | `created` |
| `create_acp` (1.5) | `name`; **exactly one** of `cwd` (existing workspace) and `repo` (new managed worktree), both absolute paths. `command`: executable and literal arguments; absent or `[]` means `["omp","acp","--offline"]`, restricting omp's auxiliary services. | `created`, only after the agent has initialized and opened a session |
| `create_acp_adapter` (1.7) | Same `name` and exclusive `cwd`/`repo` as `create_acp`; required `adapter`: `"claude"` or `"codex"`. `command`: optional native executable and literal native flags; defaults to the selected CLI on PATH. The daemon appends its stdio transport arguments. | `created`, after native initialization and session setup |
| `prompt` (1.5) | `session`, optional `pane`, `text`: nonblank text without NUL. | `ok` once the host sends the prompt; **not** completion of the turn |
| `subscribe_conversation` (1.5) | `session`, optional `pane`. In 1.6, optional `controls: true` opts in to live input/model state (default false). | `conversation_snapshot`, then the [conversation stream](#conversation-stream) |
| `subscribe_tree` (1.8) | `session`, optional `pane`. Pins the resolved **terminal pane** and its generation; does not enable negotiation. | `tree_snapshot`, then the [tree stream](#retained-ui-tree-stream-18) |
| `tree_input` (1.8) | `session`, **required** `pane`, `tree_id`, `node` and `input` (semantic gesture below). | `ok` after writing one native event, not after the UI has changed |
| `answer_permission` (1.6) | `session`, optional `pane`, `request_key`: live numeric key, `option_id`: exact string offered on **that request**. | `ok` after sending the ACP selection and publishing the resolved item |
| `cancel_turn` (1.6) | `session`, optional `pane`, `turn_id`: active numeric turn key from this pane's controls. | `ok` after sending cancellation, not confirmation that the agent has stopped |
| `set_model` (1.6) | `session`, optional `pane`, `model_id`: offered model ID. Between turns only. | `ok` after the harness confirms the switch |
| `kill` | `session`: session ID. Terminate the owned session and release its PTYs. Does **not** remove a branch or worktree. | `ok` |
| `attach` | `session`: session ID; `pane`: optional pane ID or `null`. Optional `graphics: true` (1.4; default false) requests image resources and placements on this stream. | `frame` first, then stream described below |
| `detach` | None. Valid **only on that attached connection**. | `detached`, then close |
| `input` | `session`, optional `pane`; `input`: tagged object below. | `ok` after writing input, not an acknowledgement that the application has processed it |
| `resize` | `session`, optional `pane`; required `cols`, `rows`: desired size of that pane in cells. | `ok` |
| `inspect` (1.1) | `session`: session ID. | `session` (details below) |
| `split` (1.1) | `session`, optional `pane`, `axis`: `"horizontal"` (left/right) or `"vertical"` (top/bottom), `command`: argv, default `[]`. New child uses the target's launch directory and session worktree. | `created` with the same session ID and newly focused pane ID |
| `close_pane` (1.1) | `session`, optional `pane`. Collapse the parent split; closing the last leaf removes the session. Never removes a worktree. | `ok` |
| `close_split_pane` (1.11) | `session`, required `pane`, optional `launch`: close only this leaf and its inspected foreground. Requires a surviving sibling and an exact foreground ID match (`null`/absent means no foreground reservation). A `conflict` changes nothing. Never substitute `close_pane` on older hosts. | `ok` |
| `respawn` (1.1) | `session`, optional `pane`. Explicitly re-run the stopped pane's saved launch command. A running target is a `conflict`. | `ok` |
| `subscribe` (1.2) | None. Global; includes future sessions and panes. | `subscribed` (atomic snapshot), then the [agent stream](#agent-state-stream) |
| `observe` (1.2; producer only) | `run`: opaque pane-generation string; `observation`: `{state, detail?}` after native normalization. | `ok` after applying the observation, including a duplicate state |
| `follow_log` (1.2; producer only) | `run`; `path`: absolute path to one existing native NDJSON file dedicated to this generation. | `ok` once positioned at the original EOF and registered; `conflict` for a second active log observer |
| `handoff` (1.3) | `source`, `name`, `harness`, `task`, `context_summary`, `definition_of_done`, optional `files_changed` (default `[]`). | `handed_off` |
| `send_message` (1.3) | `from`, `to`: existing session IDs; `text`: string. This is **not** `input`. | `sent` with recipient's `sequence` |
| `inbox` (1.3) | `session`; optional `after`: last processed recipient sequence (default `0`). | `inbox_ready`, then [private deliveries](#addressed-mail-and-coordinators) |
| `spawn_helper` (1.3) | `coordinator`: existing session ID; `name`, `harness`, `task`; optional absolute `repo`. | `created` |
| `helper_start` (1.3) | `run`: native generation of the original helper pane. Explicit acknowledgement that the helper has started work. | `ok` |
| `helper_report` (1.3) | `run`; `report`: nonblank result string. The helper must be working. | `ok` after both Done and addressed report have been published |
| `list_schedules` (1.3) | None. Read-only; does not run a schedule. | `schedules` |
| `set_native_ui` (1.9) | `enabled`: boolean. Controls **future intercepted launches** daemon-wide; starts false. The desktop sends its saved preference on connect/reconnect and on change. Enabling does not expand `intercept_harnesses` (default: `["omp"]`). | `ok` |
| `launch_harness` (1.9; shell helper only) | `token`: live shell generation; `harness`: registered command name; `executable`, `cwd`: absolute paths as resolved in that shell; `env`: the shell's string-to-string exported environment. Local and transient; do not log or persist this request. | `launch_raw` **or** `ok`, then `ended`/`error` |
| `close_foreground` (1.9) | `session`, `pane`, `launch`: the exact live `foreground.id` from inspect. Does not close a pane. | `ok` after closing the owned harness |
| `foreground_input` (1.9) | `session`, `pane`, `launch`, ordinary terminal `input` object. Physical input to the named foreground PTY only. | `ok` |
| `set_settled` (1.10) | `session`, `settled`: boolean. Transition in place; settling removes a pin. | `ok` |
| `undo_settlement` (1.10) | `session`, `token`: exact `settlement.undo.token` from the roster. One use, expires five seconds after the transition. | `ok`; `conflict` when stale |
| `set_pinned` (1.10) | `session`, `pinned`: boolean. Only active sessions can be pinned. | `ok` |
| `set_auto_settle_disabled` (1.10) | `session`, `disabled`: boolean. Applies only to automatic settlement, not manual settlement or cleanup. | `ok` |
| `set_stop_on_settle` (1.10) | `session`, optional `pane`, `enabled`: boolean. Mark a terminal action for stopping on settle. Integrated agent shells and ACP panes are not action terminals. | `ok` |
| `link_pull_request` (1.10) | `session`; `link`: `{"repository":"OWNER/REPO","number":42}`. Requires a managed Git branch. Watches this exact GitHub PR on the daemon host. | `ok` |
| `get_settling_rules` / `set_settling_rules` (1.10) | Get has no fields; set takes `rules` with `inactivity_days`, `settle_closed_pr`, `cleanup_merged_pr`, `cleanup_after_days` (integer or `null`). | `settling_rules` / `ok` after saving app config and applying live |

In 1.8, `create` and `split` also accept `tsp: true` for the **new terminal pane**. Default false: old clients must keep getting the row renderer even when launching omp. The flag offers a host; `inspect.panes[].tsp` is the saved launch choice, not proof a tree is visible. It is independent of `adapter` and not an ACP mode. Check a control reply's version before relying on the flag: a pre-1.8 daemon ignores it.

For `attach`, `input`, `resize`, `split`, `close_pane` and `respawn`, an omitted/`null` `pane` resolves to the focused pane at request time. A supplied ID must belong to `session`. Attachment pins its resolved pane, not a moving focus. One pane can have any number of independent viewers. A successful structural control (including resize and respawn) is acknowledged only after a durable checkpoint covers the change. A save error is `operation_failed`; inspect before retrying since the in-memory change may already have happened.

In 1.2, `create` and `split` also accept optional `adapter`: `"claude"`, `"codex"`, `"pi"` (also oh-my-pi) or `"opencode"`. Omitted or `null` selects the screen adapter. Unknown names are `invalid_request`. The choice applies only to the **new** pane, not its siblings. A 1.1 peer would ignore this optional field. Probe `subscribe` on a separate connection before relying on native observation; the CLI does so before launching. `inspect` includes optional `panes[].adapter` (native launch recipe) and `panes[].agent` (last classified AgentEvent, absent if unknown).

`inspect.panes[].model` is optional presentation metadata, **not** an agent event or a launch option. When available it is the current ACP model ID confirmed by the peer (never an in-flight request), or the name on the visible TSP composer's model chip. A native foreground supplies its own model rather than the shell's. Older daemons and panes without a reported model omit this field; do not infer one from a command, a highlighted picker option or screen text.

For a running terminal, `inspect.panes[].tsp_visible: true` means a negotiated native TSP surface is currently being presented, independent of whether that surface names a model. Omitted means no such evidence, including for older daemons. A saved `tsp: true` launch offer alone does not identify an agent. Clients can identify a running agent from a dedicated ACP mode, bound native adapter, native foreground harness, or visible TSP surface without inventing an activity state.

**Create and worktrees.** `name` is 1–64 ASCII characters: first alphanumeric, then alphanumerics, `-` or `_`. A live session name must be unique. With `repo`, Git must be installed, the repository must supply a usable `HEAD`, and `name` must also be available as a new Git branch. The daemon adds a linked worktree at `data_dir/worktrees/name`, on a **new branch named exactly `name`**, starting at the repo's `HEAD` (not uncommitted working-copy contents). The child starts in that worktree. Conflicting branch/path is an error, not permission to reuse, reset or overwrite it. An empty `command` starts the platform's default shell; otherwise no implicit shell, quoting, globbing or interpolation is performed. Without `repo`, the child uses the PTY launcher's default working directory. Closing clients, killing the session or restarting the daemon never deletes the worktree or branch. If child launch fails after Git has created them, inspect them manually. The user manages and removes worktrees using normal Git tools.

**Resize.** Minimum 10 columns × 3 rows per leaf; canvas dimensions at most 32,767 each and at most 1,048,576 cells total. Layout owns both sizes and reflow, not a view. The requested leaf size determines a session canvas preserving split proportions and odd-cell bias; siblings may resize too. Reject impossible geometry. All viewers see the same resulting size. Last successful resize wins; attach is not exclusive. Newly created sessions start with one pane.

**Restart and respawn.** Reattach normally to read the last saved view of a stopped pane; its first `frame` contains the full retained history and screen. Restart never starts a child, performs Git checkout or implies an exit code. Input cannot be delivered until there is a live child. Successful `respawn` replaces that pane's old terminal with a **fresh** PTY/grid at its current dimensions; the pane ID, creation time, argv, cwd, worktree and siblings do not change. Existing views of that pane receive `ended`; attach again. A missing cwd, wrong worktree branch or failed spawn is an error, not permission to fall back to another directory or erase the saved grid.

### `input` object

| `input.type` | Other fields | Effect |
|---|---|---|
| `text` | `text`: string | Exact UTF-8 bytes. No appended Enter, shell quoting, newline translation or implicit bracketed-paste delimiters. |
| `bytes` | `bytes`: array of integers 0–255 | Exact PTY input (not base64). Suitable for raw keyboard input, including escape sequences and non-UTF-8 data. |
| `key` | `key`: string | One logical key encoded against the target's current application-cursor mode. |

Key strings: `up`, `down`, `right`, `left`, `home`, `end` produce `ESC [` followed respectively by `A`, `B`, `C`, `D`, `H`, `F`; in application-cursor mode use `ESC O` instead. `insert`, `delete`, `page_up`, `page_down` produce `ESC [ 2~`, `ESC [ 3~`, `ESC [ 5~`, `ESC [ 6~` (no literal spaces). `enter` = CR, `tab` = HT, `back_tab` = `ESC [ Z`, `backspace` = DEL, `escape` = ESC, `interrupt` = ETX (input byte, not a daemon kill or signal request).

For example, these are **separate** requests on two connections:

```jsonl
{"version":{"major":1,"minor":0},"type":"input","session":1,"input":{"type":"text","text":"pwd"}}
{"version":{"major":1,"minor":0},"type":"input","session":1,"input":{"type":"key","key":"enter"}}
```

## Reply types

| `type` | Payload fields | Meaning |
|---|---|---|
| `sessions` | `sessions`: array of SessionInfo, possibly empty | Current sessions. |
| `created` | `session`: SessionInfo | New session or successful split; `pane` identifies the newly focused leaf. |
| `session` (1.1) | `session`: SessionDetails | One session's canvas, topology, launch metadata and observed process status. No grid transfer. |
| `ok` | None | Successful control request. |
| `frame` | `frame`: Frame | First snapshot or live replacement and history splice (below). |
| `detached` | None | Cleanly released this view, not the session. Last event. |
| `ended` | None | This pane/session is no longer available to stream. Last event. Not a child exit status. |
| `subscribed` (1.2) | `states`: array of AgentEvents | Complete set of currently classified panes at the subscription cut. An empty array is a successful subscription. |
| `agent_event` (1.2) | `event`: AgentEvent | One observed transition; replace that pane's record. |
| `agent_cleared` (1.2) | `session`, `pane` | Forget that pane's record (removal or successful respawn). Not a sixth agent state. |
| `conversation_snapshot` (1.5) | `session`, `pane`, `revision`, `items`: ordered conversation items; optional `controls` (1.6 opt-in) | Complete state at the subscription cut. Replace prior state, including when empty. |
| `conversation_update` (1.5) | `session`, `pane`, `revision`, `change` | The next numbered change to this conversation generation. |
| `conversation_controls` (1.6, opt-in only) | `session`, `pane`, `controls` | Complete replacement of input/model state, not a transcript edit. Does **not** advance `revision`. |
| `tree_snapshot` (1.8) | `session`, `pane`, `revision`, `tree`: normalized tree or `null` for rows | Complete visible state at the subscription cut. |
| `tree_update` (1.8) | `session`, `pane`, `revision`, `change` | Next visible change: `show`, `patch` or `rows`. |
| `handed_off` (1.3) | `session`: recipient SessionInfo; `payload`: [Handoff v1](#handoff-v1) | New runtime launched with this payload as starting context. Not a claim about model output. |
| `sent` (1.3) | `sequence`: positive `u64` | Mail accepted into the addressed mailbox; not a read receipt. |
| `inbox_ready` (1.3) | `session`, `after` | First record, before replay or live deliveries. |
| `delivery` (1.3) | `message`: Mail | Exactly one record from this recipient's sequence. |
| `inbox_closed` (1.3) | `session` | Recipient session removed. End of stream. |
| `schedules` (1.3) | `schedules`: array of [Schedule v1](#schedule-v1) declarations | In daemon config order, paths resolved on the daemon host. |
| `error` | `code`: machine-readable string; `message`: human-readable diagnostic | Request/stream failed. Terminal for this connection. Do not match the diagnostic prose. |

**SessionInfo:** `id`: session ID; `name`: session name; `pane`: currently focused pane ID; `worktree`: absolute path string, or `null` for a non-worktree session. The 1.1 field `running` is true if **any** pane has a running primary, false when none do. Its absence from a 1.0 peer means unknown, not stopped.

In 1.10, `list` and `inspect` return `settlement`: `settled_at_ms` and `reactivated_at_ms` (Unix epoch milliseconds or `null`), `pinned`, `auto_settle_disabled`, and `undo` (`null` or `{token,expires_at_ms}`). Missing from older peers means active and unpinned. The latest transition wins; undo restores the prior settled state and pin, not stopped processes or dismissed approvals. A new addressed message or successful prompt reactivates a settled session. Lifecycle transitions are independent of agent events and discovered through the roster. `inspect` also returns `linked_pull_request` when a link exists. After cleanup `worktree` is `null` but `branch` retains the assigned Git branch, and the stopped pane's history remains available.

**SessionDetails:** the SessionInfo fields plus `branch` (assigned Git branch or `null`), `created_at_ms` (Unix epoch milliseconds), `cols` and `rows` (canvas extent), `layout` and `panes`. A layout leaf is `{"pane":id}`; a split is `{"axis":"horizontal"|"vertical","children":[first,second]}`. The first child gets the floor half. `panes` is in tree order; each entry has `id`, `running` (this pane's primary only), `created_at_ms`, `cwd` (absolute launch directory), `command` (nonempty argv, executable first) and `default_shell` (true for a resolved host-default shell). These are launch recipes, not shell command history, PIDs or captured environments. Example create reply:

```json
{"version":{"major":1,"minor":1},"type":"created","session":{"id":1,"name":"build","pane":2,"worktree":null,"running":true}}
```

**Error codes:** `unsupported_version` (unrecognized major); `invalid_message` (malformed JSON, encoding, header, unknown type/key, missing/wrongly typed field, or incomplete record); `message_too_large` (request exceeds framing limit); `io_error` (transport read failure); `invalid_request` (valid message but invalid in this state or invalid operation arguments); `not_found` (no such session or target pane in session); `conflict` (operation collides with existing state); `operation_failed` (underlying PTY, OS, Git or other operation failed). A broken connection may yield EOF or an I/O error instead of any reply. In that case the outcome of a previously sent mutating control is unknown; do not blindly retry it.

## Handoff v1

`handoff` creates a **new session**, not a respawn, transcript replay or rename. The caller supplies the task, summary of completed work, and acceptance condition. The daemon supplies the source checkout identity and actual changed paths. The new harness receives a starting instruction and one compact JSON object, as one literal argv element before its PTY starts. It does not race a terminal paste against a startup screen. Example `handed_off.payload`:

```json
{"version":1,"task":"Check the ledger totals","context_summary":"The importer now rejects blank rows.","worktree":"/worktrees/import","branch":"import","files_changed":["src/import.rs"],"definition_of_done":"The fixture balances and the regression test passes."}
```

`task`, `context_summary` and `definition_of_done` are required nonblank strings without NUL. `files_changed` accepts relative UTF-8 file paths, never absolute paths, `..` or a `.git` component.

`worktree` and `branch` identify the **source**, both `null` without a managed checkout. `files_changed` is the sorted union of net committed paths since the original task fork, staged/working changes, nonignored untracked paths, and caller-named paths. For a checkout restored from 1.1/1.2 the original fork commit is unknown; supply any relevant committed paths explicitly. This list is not a patch. The receiver works in **its own** `session.worktree` on its new `name` branch. With no managed worktree it starts in the source pane's recorded launch directory; there is no Git snapshot in that case. Check the payload's integer `version` before consuming it independently of this wire envelope.

For a managed checkout, hand off at a **quiescent** point: stop edits, Git commands and background writers first. The daemon pins the source HEAD and carries staged, unstaged and nonignored untracked Git-visible work into a separate worktree, without committing, resetting, stashing, moving or killing the source. This is not an atomic filesystem snapshot against concurrent external writers. Ignored files, empty directories and non-Git filesystem metadata are not deliverables. Unsupported index entries, submodules and unrepresentable paths are errors, not permission to omit work. On an error after reserving a worktree, inspect the retained branch/directory before retrying.

`harness` is `claude`, `codex`, `pi` (oh-my-pi) or `opencode`. The same launch recipes are used for handoff, delegation and schedules; see [configuration](docs/configuration.md). An argv launch is subject to the host's process argument limits even if its request fits the wire limit. Starting input becomes part of the ordinary local launch recipe visible to `inspect` and the checkpoint. Don't put secrets in it. Model inference and harness hooks are configured by the operator, not by a daemon service.

## Addressed mail and coordinators

A Mail record has `sequence`, `from`, `to`, and a `kind`. `text` mail has a `text` string. `report` mail has a `report` string and the exact normalized `event` that completed the task. This schema is versioned by the enclosing 1.3 wire envelope. Use a **separate** `inbox` connection; neither kind is ever injected into terminal frames or broadcast as mail on `subscribe`.

```jsonl
{"version":{"major":1,"minor":3},"type":"inbox_ready","session":1,"after":0}
{"version":{"major":1,"minor":3},"type":"delivery","message":{"sequence":1,"from":3,"to":1,"kind":"text","text":"The fixture is ready."}}
{"version":{"major":1,"minor":3},"type":"delivery","message":{"sequence":2,"from":3,"to":1,"kind":"report","report":"All four readings balance.","event":{"session":3,"pane":4,"previous":"working","state":"done","timestamp_ms":1800000000500,"source":"pi","confidence":"high"}}}
```

* Per recipient, the daemon numbers accepted messages starting at 1. `inbox(session, after)` returns **every** retained record strictly after `after`, then future records in that same order. `after` ahead of the tail is `invalid_request`. No polling window between replay and follow. Keep the write half open; close to unsubscribe.
* Reading is not acknowledgement or deletion. Multiple readers of the **same** mailbox can replay independently, including after a disconnect or a slow read. Retention costs memory proportional to accepted mail until that session is removed or the daemon stops. On restart the mailbox is empty; discard old cursors. `send_message` to/from a nonexistent session is `not_found`.
* Addressing is a routing boundary, not authentication. There is one user: a holder of the private control socket can explicitly open a named mailbox, just as it can attach to a named pane or kill a session. A subscriber to a *different* mailbox does not see this traffic.
* A coordinator is an ordinary session ID. `spawn_helper` creates a separate session and branch, from the supplied repo HEAD, or from the coordinator's worktree HEAD if available. This does **not** copy dirty files; use a handoff for that. Without either repo it uses the normal launch directory. `inspect` on the helper adds optional `helper: {"coordinator":id,"pane":id}`; inspect its pane's `agent`, or use the normal 1.2 snapshot/transition stream to check activity.
* The helper can acknowledge its task with `helper_start` and submit `helper_report` before the end of its working turn. Both are bound to the original helper pane's **current native generation**, not its session's current focus. A successful report commits Working → Done through the same reducer as native observation. `subscribe` sees the ordinary Done event **without report text**. The coordinator's inbox retains that event **with** the result, even if no one was listening or subsequent turns changed the pane state. An ordinary native Done alone is not a task report.
* `astynomux-cli wait-report COORDINATOR HELPER [AFTER]` reads this mailbox until a matching `report`. Unrelated messages remain replayable. Waiting does not cause a helper to finish, and closing the wait does not cancel the task. Use `inspect` for liveness; a helper that exits without reporting has not fulfilled the contract.
* All pane commands inherit `ASTYNOMUX_SESSION` and `ASTYNOMUX_CONTROL_SOCKET`. The CLI resolves `self` and uses that control socket unless explicitly given `--config`. These are not producer credentials. Only a native pane gets `ASTYNOMUX_ADAPTER`, `ASTYNOMUX_RUN` and `ASTYNOMUX_SOCKET` for native ingress; `start-task` and `report TEXT` require the generation, and never accept a session ID as a substitute.

## Schedule v1

`list_schedules` exposes the daemon's loaded `[[schedules]]` TOML as JSON, including each declaration's own integer `version: 1`, `name`, `cron`, `harness`, `task` and resolved absolute `repo` (a repository or worktree). No client timer and no imperative “run missed jobs” operation. Config changes take effect on daemon restart.

Use unique names of at most 48 bytes with the session-name grammar. `harness` is a known launch recipe; `task` must be nonblank, NUL-free text. Version 1 uses [Croner](https://docs.rs/croner/5/) calendar expressions: Sunday is `0`, and a restricted day-of-month and day-of-week match **either** by default. For example, `30 9 * * MON-FRI` fires at 09:30 UTC on weekdays. No system `crontab` is read or modified.

The clock is **UTC**. Five fields mean minute, hour, day of month, month, day of week; six fields add seconds first. A live occurrence uses `<name>-<UTC Unix seconds>` as its session and new branch name. The declared task is the literal starting input. Success and failure go to daemon stderr. A durable next-occurrence cursor prevents replay on restart; an unchanged declaration with an overdue cursor produces a **missed/skipped diagnostic**, not one child per missed slot. New or edited declarations start in the future. The cursor is advanced before launch: a crash in between can skip a run, never promise exactly-once execution. See the [checkpoint contract](PERSISTENCE.md) and [config example](docs/configuration.md#scheduled-tasks).

## Agent state stream

Send `{"version":{"major":1,"minor":2},"type":"subscribe"}` on a new connection. The daemon registers the subscriber and captures the current records under one lock. **Replace** the cache with `subscribed.states`, then apply `agent_event` and `agent_cleared` in wire order. No transition between the snapshot and subscription is missed. The stream carries no terminal frames, raw hooks, prompts, tool output or past transcript. Layouts, mods and other consumers all use this API, never a harness log.

```jsonl
{"version":{"major":1,"minor":2},"type":"subscribed","states":[]}
{"version":{"major":1,"minor":2},"type":"agent_event","event":{"session":1,"pane":2,"previous":null,"state":"working","timestamp_ms":1800000000000,"source":"codex","confidence":"high"}}
{"version":{"major":1,"minor":2},"type":"agent_event","event":{"session":1,"pane":2,"previous":"working","state":"waiting_for_input","timestamp_ms":1800000000120,"source":"codex","confidence":"high","detail":"approval requested"}}
{"version":{"major":1,"minor":2},"type":"agent_cleared","session":1,"pane":2}
```

**AgentEvent:** `session` and `pane` are existing IDs. `state` is `working` (active turn), `waiting_for_input` (ready for a prompt, question or human decision), `done` (turn finished), `blocked` (cannot currently proceed), or `error` (observed failure). `previous` is the state before this transition, `null` on first classification in a terminal generation. `timestamp_ms` is the daemon's wall-clock Unix epoch milliseconds at observation, **not** a unique sequence number. `source` is an open producer identifier; `confidence` is `high` for direct native evidence and `low` for `screen`. Optional `detail` is a short diagnostic category, not arbitrary captured content. Unknown state is represented by **absence**, never an invented working/done transition. Equal-state samples leave both the record and timestamp unchanged.

* A selected native source is exclusive from launch. Its helper inherits `ASTYNOMUX_ADAPTER`, `ASTYNOMUX_SOCKET` and `ASTYNOMUX_RUN`. The daemon binds the run to the exact session, pane and generation, supplies the source/confidence/time and rejects retired runs with `not_found`. No focus lookup or global “newest log” lookup. Run keys are for correlation, not security against another local socket owner. Do not expose them. Without a native binding, a read-only observer samples the atomic **live** grid on revisions, even with no viewers. Screen redraws can coalesce; no inference from a quiet timer.
* Native command hooks submit one JSON object on stdin to `astynomux-cli hook`. A process-private event stream can feed `astynomux-cli ingest` (one UTF-8 JSON object + LF per record). `astynomux-cli follow FILE` asks the daemon to follow new appends to that exact regular file; existing bytes are not replayed and must end at a record boundary. Bind before the first event. Temporary EOF retains partial lines. Use a fresh file per run, not a rotating, truncated, shared or symlinked log. Malformed/oversize log records stop that observer with a daemon diagnostic; no invented agent error. Native input limit: 16 MiB per object. Only normalized `observe` messages cross the producer socket (detail at most 256 UTF-8 bytes, no controls). The daemon never launches a harness to inspect it or sends a response to a permission prompt.
* Keep the write half open and send no more requests on this connection. EOF/disconnect releases only the subscription. Live transitions do not coalesce in the bus; a client falling behind its bounded queue (256 changes) gets terminal `error` code `event_lagged`, not a silent hole. On that error or disconnect, subscribe afresh. No cursor, persistent event journal or replay across restarts.
* A primary exit leaves an inspectable last observation; `panes[].running` answers a different question. Successful respawn invalidates the previous generation and clears any known state before new observations. Restart restores the native **selection**, never a stale active state, token, log follower or observer of the saved grid. A stopped restored pane has no classification until explicitly respawned.

**TSP source (1.8).** `source:"tsp"`, `confidence:"high"` uses the same reducer. A visible working indicator or pending composer means working; an available composer, picker or explicit user decision can mean waiting for input. Historic transcript text is not work evidence. There is no synthetic completion on silence or surface close. Screen classification pauses while a tree is visible; when it hands back to rows the daemon clears stale tree evidence with `agent_cleared`, then resumes the configured observation source. This does not add a state or change the ACP stream.

**ACP source (1.5).** `source:"acp"`, `confidence:"high"` uses the same pane-generation reducer as native observations. A ready agent can be waiting for a prompt; an active prompt or tool reports working; a permission request reports waiting for input. Other parallel activity does not clear an outstanding approval. Normal end of turn reports done, an unmet prerequisite or execution limit can report blocked, and turn/transport failure can report error. Content and permission options are **not** AgentEvent details; read the addressed conversation stream.

## Shell foregrounds (1.9)

The primary stays a terminal. `inspect.panes[].foreground` is absent while the shell is idle, while a command runs raw, and during an ACP handshake. When present it is `{id,harness,cwd,mode}`: `mode:"acp"` for an initialized stdio conversation, `"terminal"` for omp's separate TSP-capable PTY. The numeric `id` is per invocation; pin close and foreground keyboard input to it. Reinspect and remount streams when it changes, even for the same harness. `panes[].mode`, `command`, `cwd`, `tsp` and `running` still describe the **primary**. `foreground.cwd` is the working directory at the actual shell command, not the primary's saved launch directory. A foreground is not a new session or split and never becomes the respawn recipe.

* Only bare commands in the daemon's `intercept_harnesses` list are eligible for automatic launch. By default this is **omp only**. Unlisted commands execute in the shell; a helper from an older shell requesting a registered but unlisted route receives `launch_raw`. Explicit `create_acp` and `create_acp_adapter` are independent of this list.
* The integrated shell waits on a foreground helper. Its private `launch_harness` connection stays open in **both directions**. Only `launch_raw` authorizes that helper to execute the original command; do not run it again on a protocol failure or ambiguous disconnect. A helper disconnect ends just that launch. Disconnecting a **viewer** does not. Harness exit or `close_foreground` releases the helper. An old close ID cannot close the shell or a later foreground. Ordinary `close_pane` conflicts while the shell has a foreground reservation. Explicit `kill` still terminates the whole session.
* An ACP foreground uses the same addressed conversation stream, prompt, permission decision, cancellation and model controls as a dedicated ACP primary. For omp, open `subscribe_tree` and `attach` against the foreground PTY; `tree_input` checks the tree handle as usual. A missing tree means show its **real rows**. Plain `input` cannot type into a shell waiting on a foreground. Existing attachments are not silently rebound.
* `prompt` and `set_model` accept an optional numeric `launch`: a request painted for a foreground must not submit to its successor. The desktop supplies it. `answer_permission` and `cancel_turn` already carry non-reused approval/turn keys.
* Primary PTY hooks (`adapter`) and an explicit `tsp:true` offer retain their launch contracts. The desktop uses a plain primary PTY with 1.9: only a matched interactive omp launch gets the additional TSP offer. An old client gets no new mandatory events.
* Foregrounds survive viewer/tab detach, not daemon restart. A checkpoint saves the shell's terminal, layout and original launch recipe, never a foreground, shell token, environment, or an actionable permission. Dedicated `create_acp` sessions retain their existing transcript persistence.

## Conversation stream

A `create_acp` session has one stdio agent and one pane in the ordinary `list` and `inspect` roster. `inspect.panes[].mode` is `"acp"` for this pane; omitted means `"terminal"`. Its adapter field is absent: ACP is a **process mode**, not a PTY observation adapter. The session and pane IDs are daemon IDs, not the agent's session handle. A client can launch a configured, trusted ACP executable directly, without changing the daemon or starting a shell. The `create` default remains a terminal; using an unknown opt-in operation on an older daemon fails rather than accidentally starting a PTY.

For a non-ACP CLI, use `create_acp_adapter`. This is a separate operation so a pre-1.7 daemon rejects it instead of launching the wrong program. `inspect` additionally reports `panes[].acp_adapter` for a translated session; `command` is the operator's native launch recipe. The older PTY `adapter` field and hooks are not used. Translation takes place in the daemon at the stdio boundary of the owned child. Dedicated creates select the adapter explicitly, not by executable name. For Gemini CLI, use `create_acp` with `command:["gemini","--acp"]`; it needs no translator. For commands typed into terminals, see [shell foregrounds](#shell-foregrounds-19).

`prompt` is for a live conversation only. It never types into a PTY. A second prompt while the first is in flight returns `conflict`, including while approval is pending; no queuing, cancelling or automatic retry. Disconnecting does not stop the turn. `attach`, terminal `input` and `split` are invalid for this session. `resize` changes its logical layout only; there is no terminal screen. `kill` or `close_pane` ends the agent and the stream without answering a pending permission. A stopped conversation remains inspectable. Explicit `respawn` opens a **new, empty** agent session in place after a successful handshake. It never replays an old prompt or grants a saved permission.

Open `subscribe_conversation` on a dedicated connection. The first snapshot and registration for updates are taken under the same lock. An omitted pane addresses focus; an explicit pane must belong to the named session. Revisions increase by exactly one per update in this generation. Keep the write half open; close the socket to unsubscribe. The stream carries only this pane's normalized content, not terminal frames, raw JSON-RPC or global state. Ordinary child exit does not erase the transcript. Removal or successful respawn sends `ended`. Overrunning the 256-change live buffer sends terminal `error` code `event_lagged`. After a gap, disconnect or restart, subscribe for a new snapshot; never continue using an old revision. Across the separate state and conversation sockets there is no network arrival-order guarantee.

`change` is one of:

* `{"type":"put","item":…}` — replace the item with this numeric `id` **in its existing position**, or append it at the end if it is new.
* `{"type":"append_text","id":4,"text":" crates"}` — append exactly these bytes of UTF-8 text to the addressed message. This is a delta, not the whole accumulated message.

| Item `type` | Payload in addition to positive `id` |
|---|---|
| `message` | `role`: `user`, `agent` or `thought`; `text`. Text and thought are separate, including when streamed by the same agent message. |
| `tool` | `tool_id`: opaque string. Optional `name` (programmatic), `title` (display), `kind`, `arguments` (JSON), `status` (`pending`, `in_progress`, `completed`, `failed`), `result` (JSON), `locations` (array of `{path,line?}`). A sparse agent update is merged by the daemon before `put`; clients need not implement patch rules. No result yet is not a failed tool. |
| `diff` | `path`, `before` (text, or `null` for no preimage), `after` (text), `written` (boolean), optional `tool_id`. `written:true` is an observed successful host write. An agent-reported diff alone is **not** proof of a disk write. Render by comparing the two strings; preserve line endings and empty files. |
| `permission` | `request_key`: numeric key for this live request; `tool_id` refers to its tool item (including arguments); `options`: ordered `{id,label,intent}` choices, with `allow_once`, `allow_always`, `reject_once` or `reject_always` intent. In 1.6, optional `outcome` is `{"type":"selected","option_id":"…"}` or `{"type":"cancelled"}`. Absent means no recorded answer; it does **not** make a stopped transcript actionable. |
| `plan` | `entries`: ordered `{text,priority,status}`; priority `low`, `medium`, `high`; status `pending`, `in_progress`, `completed`. A replacement can be empty. |

Item IDs are opaque, stable within the generation; array order is presentation order. Name, arguments, results and display strings are agent data, **not instructions to execute**. The daemon checkpoints the materialized items, not a recording of every chunk. Retaining a conversation costs memory and private disk space proportional to its content. Reconnect for the latest complete model; restarting restores it read-only and does not restore the process, live requests or classifications. See [checkpoint format](PERSISTENCE.md).

### Interactive conversation controls (1.6)

Use a fresh `subscribe_conversation` connection with `controls:true`. A 1.5 peer ignores the field and omits `controls`: render its transcript without interactive controls. Without the opt-in a 1.6 peer still sends only the 1.5 stream record types. With it, content and controls arrive in order on the same connection; discard both on reconnect. Mutations use separate one-shot connections. A successful mutation publishes its local result before `ok`; stream delivery to individual observers can lag.

* `controls.turn` is an object with `state`: `ready`, `running`, `cancelling`, `interrupted`, `awaiting_permission`, `switching_model` or `stopped`. Only `running` and `cancelling` include `turn_id`. A run waiting on permission still has an active turn, even though the global agent state is `waiting_for_input`. A harness can also ask **between** prompts: `awaiting_permission` then offers the decision, but no turn to interrupt. `ready` and `interrupted` accept the next prompt; `stopped` has no live agent. The global stream distinguishes ordinary completion, limits and errors.
* In 1.10, optional `controls.permission_keys` lists the currently answerable permission request keys. An empty array means none; absence means the peer predates this field. Settling revokes keys without sending a response (including `cancelled`) to the agent. The unanswered transcript item remains in place, with no recorded outcome.
* `prompt` publishes one user message before the host reads any agent reply. Consumers render that message rather than synthesizing a second, optimistic transcript row.
* Answer by `request_key` and **option ID**, never by label, intent, screen position or tool ID. A delivered answer replaces the same permission item with a `put`; retain the choice in history and stop offering buttons. Other outstanding requests remain unanswered. The agent owns the action and any remembered scope. ACP has no separate “session” intent: if a harness names a session-scoped choice, preserve its label and ID. Astynomux does not manufacture or cache grants.
* `cancel_turn` sends an ACP `session/cancel` notification and responds `cancelled` to outstanding permissions. `cancelling` means a stop was requested, not that it succeeded. The turn remains occupied until the original `session/prompt` reply; `stopReason: "cancelled"` yields `interrupted`. A racing normal completion is reported as such. The host does not kill or respawn the process, queue another prompt, or redirect terminal `input.key`.
* Optional `controls.model` contains `current` (the reported model ID) and ordered `choices` (`{id,name}`). Use the current choice's `name` for display when available. If there is no distinct alternative, show the current model without a picker; an absent model means **not reported**, not a guessed launch default. `set_model` sends only an offered ID and uses the harness's confirmed state, including later configuration changes. Changing models does not start a prompt.
* Live turn and request keys are opaque positive integers representable exactly by JSON clients using IEEE 754 doubles. Pin controls to the original session and pane; never reuse a key for another turn or on a fresh generation. Stale decisions, unoffered IDs, conflicting input and writes to a stopped pane fail. After an uncertain transport outcome consult the stream; don't replay an answer or duplicate a prompt.

Permission results follow the [ACP permission contract](https://agentclientprotocol.com/protocol/v1/tool-calls#requesting-permission); cancel follows the [prompt-turn contract](https://agentclientprotocol.com/protocol/v1/prompt-turn#cancellation). Models come from the harness's [session configuration](https://agentclientprotocol.com/protocol/v1/session-config-options), not its argv or a provider query. The host prefers a `model` select in `configOptions` and calls `session/set_config_option` with its actual config ID. It also accepts the older `models` advertisement and its `session/set_model` setter. If an advertised setter returns “method not found”, the current model remains visible and the alternatives disappear.

For example, given a pending permission with key `91` and an offered option ID `this-session`, this single control is sufficient. The second record is from the existing subscription, not from the control connection:

```jsonl
{"version":{"major":1,"minor":6},"type":"answer_permission","session":1,"pane":2,"request_key":91,"option_id":"this-session"}
{"version":{"major":1,"minor":6},"type":"conversation_update","session":1,"pane":2,"revision":8,"change":{"type":"put","item":{"type":"permission","id":4,"request_key":91,"tool_id":"check-1","options":[{"id":"this-session","label":"Allow for this session","intent":"allow_always"},{"id":"not-now","label":"Deny once","intent":"reject_once"}],"outcome":{"type":"selected","option_id":"this-session"}}}}
```

Example (separate control and subscription connections; ephemeral IDs shown):

```jsonl
{"version":{"major":1,"minor":5},"type":"create_acp","name":"inventory","cwd":"/work/inventory"}
{"version":{"major":1,"minor":5},"type":"subscribe_conversation","session":1,"pane":2}
{"version":{"major":1,"minor":5},"type":"conversation_snapshot","session":1,"pane":2,"revision":0,"items":[]}
{"version":{"major":1,"minor":5},"type":"prompt","session":1,"text":"Count the crates."}
{"version":{"major":1,"minor":5},"type":"conversation_update","session":1,"pane":2,"revision":1,"change":{"type":"put","item":{"type":"message","id":1,"role":"user","text":"Count the crates."}}}
```

**Agent boundary.** The daemon implements [ACP v1 over stdio](https://agentclientprotocol.com/protocol/v1/transports) as spoken by [omp](https://github.com/can1357/oh-my-pi/tree/v19.4.1/packages/coding-agent/src/modes/acp). It advertises [text file read/write](https://agentclientprotocol.com/protocol/v1/file-system), not terminal execution, external MCP servers or interactive authentication. An unsupported negotiated version fails creation. The agent's ACP session ID scopes its requests; files must be absolute paths inside the selected root. Reads support 1-based `line` and optional `limit` and retain original line endings. Both sides of a write must be UTF-8 text without NUL, at most 1 MiB per file. An absent file may be created in an existing directory. Writes through symlinks, to hard-linked files, to special files, or through dot-prefixed path components are refused. These checks govern **host-provided** methods. Spawning a local agent is not an OS sandbox; the executable still runs with the daemon user's rights and controls its own tools, model and network access. Astynomux itself adds no listener, provider connection or account.

The startup handshake has a 30-second deadline. ACP stdio records are limited to 16 MiB; the separate local control-request limit remains 1 MiB. The host supports text prompts and cancellation, text chunks, tool activity, diffs, checklist plans, permission decisions and reported model settings. It does not advertise rich plan operations, elicitation or terminal capabilities; non-text media are not rendered or fetched. Filesystem writes are not transactions against disk failures or concurrent external editors. The default omp `--offline` flag is not a network firewall.

## Retained UI tree stream (1.8)

Open `subscribe_tree` on any terminal pane, including an ordinary or stopped one. For row fallback, open `attach` on a **separate connection**. Its grammar, keyboard flags, history and revision numbers do not change. A client displays **one** source; it must not try to derive a tree from rows or render TSP escape sequences. An ACP pane rejects terminal and tree requests; use `subscribe_conversation` there.

1. Replace the current view with `tree_snapshot.tree`. `null` means show the terminal. The subscription cut registers the receiver and reads the current materialization under one lock. It works if no client was present for any earlier frame.
2. Apply each `tree_update` at the next `revision`. `{"type":"show","tree":…}` supplies a complete newly visible tree, including return from a covering page. `{"type":"patch","patch":…}` applies **only** to the visible tree with the matching ID. `{"type":"rows"}` drops the visible tree; continue watching for a later `show`.
3. A patch contains `id`, `upsert` (only changed/new nodes), `remove` (deleted handles), `focus` (new handle or `null`), `suspended` and `hints`. Apply the batch atomically, including reordered parent `children`; do not merge individual node properties. `reveal` and `scroll` hints concern this update's viewport, not retained content. A scene change may have no changed text. Neither hidden surfaces nor intermediate operations are a client replay log.
4. Keep the write half open. Close to unsubscribe. On a gap, mismatched tree, `error: event_lagged` (bounded queue of 256) or disconnect, subscribe afresh. On `ended` the pane was removed or its generation replaced. Primary exit alone returns to rows and leaves the final grid readable. `revision` is local to this pane generation and distinct from the terminal and conversation counters.

**Tree and nodes.** A tree has `id`, `mode` (`inline` or `screen`), optional/null `title`, `role`, `root`, nullable `focus`, `suspended` and `nodes`. Root and children are positive numeric handles. `nodes` and `patch.upsert` are JSON **objects keyed by decimal handle strings**; references and each node's `id` remain numbers. Scope handles to `(session,pane,tree.id)`: a new surface can reuse node numbers but cannot accept the old tree's gestures.

Each node has `id`, normalized `kind`, ordered `children` and sparse presentation fields. Use `region` (`main`, `dock`, `layer`), `purpose` (e.g. `composer`, `model_chip`, `working`), `text`, `spans[].text`, optional `label`, style/layout hints, editor cursor/selection state and focus. Styled spans and links are **inert**; do not execute them, interpret them as VT, or fetch a URL. A chip's displayed label may be in a text child. A `picker` has `items` (catalog keyed by opaque **string** choice ID), `order` (visible item IDs or group headers), `selected` (highlight), `current` (committed values), and optional `query`, actions, tabs, scope and other supplied presentation. Filtering `order` does not delete catalog items. Do not infer a model from argv or invent missing choices. The typed schema is [`astynomux_core::surface`](src/surface.rs), not pi-wire.

**Input.** Send **either** `input` for a physical key/text/paste, **or** `tree_input` for one addressed UI gesture. TSP v1 has no general key event: ordinary keys still go directly to the PTY even in tree mode. Do not send a gesture as well as a synthesized fallback key. The daemon resolves the current node/action atomically; it does not move the cursor, inject Enter, retry into the PTY as text, or edit a local copy of the tree to fake a result. Wait for the app's update. Reject stale/covered tree and node handles, disabled or unoffered actions, and stopped panes. After an ambiguous write failure, inspect the live snapshot rather than resending.

| `tree_input.input.type` | Additional fields |
|---|---|
| `click`, `focus`, `undo` | None. Click invokes the advertised node action, not a caller-supplied command. |
| `select`, `activate` | `item`: visible, enabled choice ID. Highlight and commit are distinct. For a list whose choices are child nodes, use the decimal string of the item child's handle. |
| `picker_action` | `action`: enabled advertised action ID (no `value`), or `scope`, `tab`, `level` with an enabled choice ID as `value`. |
| `edit` | `from`, `to`: half-open old selection; `text`: replacement; `cursor`: resulting caret; `len`: observed old text length. All positions/lengths are UTF-16 units. |
| `send` | `text`: editor content to submit; not implicit on `edit`. |

```jsonl
{"version":{"major":1,"minor":8},"type":"create","name":"native","command":["omp","--offline"],"tsp":true}
{"version":{"major":1,"minor":8},"type":"subscribe_tree","session":1,"pane":2}
{"version":{"major":1,"minor":8},"type":"tree_snapshot","session":1,"pane":2,"revision":0,"tree":null}
```

For a currently visible picker in tree `301`, node `17`, a control is `{"version":{"major":1,"minor":8},"type":"tree_input","session":1,"pane":2,"tree_id":301,"node":17,"input":{"type":"activate","item":"smoke/beta"}}`. Use the **actual** handles and catalog from your subscription.

**omp boundary.** The reference is [pi-wire v19.4.3](https://github.com/can1357/oh-my-pi/blob/v19.4.3/packages/wire/src/tsp.ts), pi-tui's [host](https://github.com/can1357/oh-my-pi/blob/v19.4.3/packages/tui/src/host.ts), [framer](https://github.com/can1357/oh-my-pi/blob/v19.4.3/packages/tui/src/native/apc.ts), [reconciler](https://github.com/can1357/oh-my-pi/blob/v19.4.3/packages/tui/src/native/reconcile.ts) and [input parser](https://github.com/can1357/oh-my-pi/blob/v19.4.3/packages/tui/src/driver/input/tsp.ts). Not a subprocess API or a second socket: omp writes `ESC _ tsp ; verb ; [c=id;] [m=1;] body ESC \` on **PTY output**. The host answers a v1 `q:hello` from `app:"omp"` before the following DA1 capability fence, receives `o`/`f`/`x` (open/patch/close), and returns `r`/`e` (hello, acknowledgements, input, resize) on **PTY input**. The alternate `OSC 877;tsp;… BEL|ST` envelope is accepted; replies on Windows use that ConPTY-oriented form. The daemon does not impersonate Tern, install hooks, use a debug port, grant file access, or negotiate blob/media, adoption or virtualized viewports.

**Bounds.** The host accepts up to eight surfaces per pane. Per document: 32,768 live nodes (including root), depth 64, 32,768 operations per frame, 4,096-byte node identifiers and 16 MiB of charged content. The stream decoder caps a physical packet and aggregate pending chunk payload at 32 MiB each. Reconciliation joins UTF-16 splice boundaries exactly, including JavaScript substrings that reuse half of a non-BMP character; public text and spans remain valid Unicode. Renderer-originated editor selections must land on scalar boundaries.

**Handback.** A hello/open alone isn't a tree. The first valid frame selects it; closing a screen reveals the retained surface underneath. Closing the last surface, suspension, malformed/lost surface, actual VT text painting over a tree, PTY EOF or primary exit can return to rows. A coherent later frame can restore the tree. Duplicate frame numbers are acknowledged without applying them twice; a gap or invalid batch invalidates the affected surface and asks omp to redescribe it. There is **no heartbeat**: an idle picker remains visible. A silent live producer that stops forever without a close, paint or exit is indistinguishable from that idle picker. When native output is selected omp need not paint an equivalent text screen; handback shows real terminal content, not a synthesized transcript. Trees are live-generation data, not checkpoint content.

**Reproduce:** `cargo test -p astynomux-core --lib tsp` (framing, reconciliation and routing), `cargo test -p astynomux-core --test tsp_host` (real Unix PTY and daemon socket). For the side-by-side offline macOS proof with the standalone omp 19.4.3: `cargo build -p astynomux-core --bin astynomux-core`, then `cargo run -p astynomux-core --example omp_tsp -- "$(command -v omp)"`. This compares two real, identically configured omp processes because omp chooses **one** backend at startup. It does not require a GUI, provider, credentials or a model download.

## Attach stream, detach and EOF

1. Send `attach`. On success the **first** reply is `frame`, not `ok`. Its `screen` is the complete live screen; its `history` is all currently retained primary scrollback, oldest first. Do not combine scrollback with screen coordinates or use a server-side scrolled viewport as the live screen.
2. Read zero or more subsequent `frame` replies in connection order. Each is a self-contained screen replacement with matching cursor, modes and a history splice relative **only to the previous frame on this stream**. Frames can coalesce intermediate PTY writes/revisions, including while a consumer is slow. This is a state subscription, not every byte, cell mutation, keystroke, or a wall-clock replay. Two viewers may sample different revisions; the same pane at the same stable state has the same grid and retained history. Clients must process history splices in order even if they skip painting an intermediate screen.
3. To detach cleanly, send `{"version":{"major":1,"minor":0},"type":"detach"}` on the **stream connection**; keep reading to `detached` and close. Frames already in flight may precede `detached`. Other requests on this stream are errors. The CLI's Ctrl-] is a local shortcut for this message, not PTY input.
4. Abrupt disconnect (including EOF, reset, or death of the last client) releases only its view. It does not kill, pause, signal or alter the pane. An attached client must leave its write half open: EOF from the client is a disconnect. The daemon continues to read its PTYs with no clients. Child exit alone leaves a readable final grid. Removal or successful respawn ends that terminal generation with `ended`. A daemon shutdown/fault may simply close the socket. Clients must reconnect, not assume their former child is still running.
5. Reconnect and send a **new `attach`** for a fresh complete snapshot, even after a protocol error or gap. Discard prior caches on the first frame; never splice across connections, panes or daemon lifetimes.

### Frame fields

| Field | Meaning |
|---|---|
| `session`, `pane` | Resolved IDs. |
| `revision` | Pane observation counter, not a global event ID. Gaps are normal. Do not use it as a history offset or assume all clients see every revision. |
| `cols`, `rows` | Live screen dimensions in character cells. |
| `cursor` | `[column,row]`, zero-based on the **live screen**. A wrap-pending cursor can be at the last column. |
| `cursor_visible` | Boolean: application requests a visible cursor. |
| `application_cursor` | Boolean: application's DEC application-cursor mode (DECCKM); affects encoding of cursor keys. |
| `bracketed_paste` | Boolean: application requests bracketed paste (DEC 2004). Raw clients may enable this mode locally to receive already-delimited paste bytes; `input.text` is still literal text. |
| `keyboard_flags` (1.4) | Current Kitty progressive keyboard enhancements, an unsigned byte; omitted means **0**, not “unchanged”. Independent of graphics opt-in. See below. |
| `placements` (1.4) | Complete ordered array of current image placements, including retained history. Omitted means `[]`. Only sent to a graphics attachment. |
| `images` (1.4) | Newly referenced immutable raster resources on **this attachment**, not an APC log. Omitted means `[]`. Apply with `placements` before publishing this revision. |
| `history_start` | Absolute ID of oldest retained row (or current end for empty history). Nondecreasing within this generation of the pane's terminal. Respawn starts a new generation and stream. |
| `history_from` | Absolute ID of first row included in this frame's `history`, possibly the end. |
| `history` | Array of physical Rows with consecutive IDs starting at `history_from`. Empty if no suffix is needed. History is primary-screen scrollback, including while the alternate screen is active; retention is bounded by configured physical rows (`scrollback_lines`; 0 disables retention). |
| `screen` | Exactly `rows` physical Rows, top to bottom. Always replace the whole screen, whether primary or alternate. Graphics/control records and raw child output are not events here. |

**History splice.** Let `end = history_from + len(history)`. The complete retained range after this frame is `[history_start, end)`. Keep cached rows in `[history_start, history_from)` only, then append `history`. When `history_from == history_start`, this is an entire replacement, including when both array and range are empty. Otherwise the kept interval must already be contiguous in your cache; if not, reattach rather than fabricate missing rows. Example: cached `[30,35)` and new frame `history_start:32, history_from:35, history:[A,B]` gives `[32,37)` (drop 30–31, keep 32–34, append A at 35 and B at 36). If the ring rolled past the viewer, history was cleared, or resize/reflow invalidated older physical-row identities, IDs do not overlap invalidated rows; discard stale IDs. An unchanged history can still have a new screen. IDs express retained row identity, not a count of all output ever produced.

### Pane images and keyboard flags (1.4)

`attach` with `graphics:true` opts into the additional transfer; an older daemon ignores the request field and returns a text-only grid. No extra message types, file descriptors, paths, URLs, or escape strings. A frame's grid, keyboard flags and placements are sampled under the same pane lock. Continue to process each received frame even if paint skips a revision. The CLI's ANSI display does not opt in.

**Resource:** `{"id":1,"width":1,"height":1,"rgba":"/wAA/w=="}` is an opaque red pixel. Standard padded base64 of straight-alpha sRGB RGBA8 in top-to-bottom row order; exactly `width × height × 4` decoded bytes, no header, palette, compression or stride padding. Each axis is 1–4094 pixels; at most 16 MiB per raster. The positive `u64` ID names immutable content within a pane generation. It is **not** the application's Kitty `i` or `p`; replacing an application's image allocates a new resource ID. Never key a cross-pane texture cache by this number alone.

**Placement:** `{"image":1,"col":4,"row":-1,"cols":2,"rows":1,"source":[0,0,1,1],"destination":[0,0,16,16],"z":0}`. The signed `i32` row is relative to the live screen's top in **this frame**, not the cursor or scrolled viewport. `-1` is the newest history row. A placement can straddle history and the live screen; the daemon crops portions outside the retained grid. `col` is a zero-based physical column. `cols` and `rows` are the positive occupied cell counts. Both rectangles are `[left,top,width,height]`; source is in raster pixels, destination is relative to the placement's cell origin. Each terminal cell has **8 × 16 virtual pixels** so geometry and cursor advance do not depend on which viewer was attached at transmission. Map the destination to the same actual cell bounds used to draw text, clip at the visible grid, and preserve the source crop. The daemon has already resolved natural size, aspect fit, and subcell offsets. `z` is signed; paint in array order (ascending `z`, then resource ID). Nonnegative layers cover text; negative layers go behind glyphs, and layers below −1073741824 also go behind explicit cell backgrounds.

**Cache rule:** first frame starts empty. For the current frame, union `images` with the preceding frame's resource map, resolve every placement, then keep **only** the referenced resources. Every newly referenced ID has exactly one payload, even if placed several times. If an ID goes away for one delivered frame, then returns, the daemon resends it. A reconnect, `ended`, clear, or pane change never entitles a reader to reuse an unreferenced image. Discard an invalid stream rather than painting a missing resource or substituting one from another pane. The two screen buffers each allow at most 4096 placements and 64 MiB of stored pixels; primary history can coexist with an alternate live screen. All resources are runtime terminal state, not checkpoint data.

Ordinary scrolling moves images with text. Erase-display (`CSI 2 J`) removes all placements on the active screen, including its history; erase-saved-lines (`CSI 3 J`) removes just the history portions. Neither operation requires a separate wire event. A named Kitty image can subsequently be placed again by its owning program.

**Keyboard:** bit values are those of the [Kitty specification](https://sw.kovidgoyal.net/kitty/keyboard-protocol/): 1 disambiguate; 2 report repeat/release; 4 report alternate keys; 8 report all keys as escapes; 16 include associated text. Unknown bits should be ignored. Mode is per pane and screen; program output pushes (`CSI > flags u`), pops (`CSI < n u`), sets/adds/removes (`CSI = flags ; mode u`) or queries it (`CSI ? u`). Replies go to the PTY, not to attach consumers. The GPUI client encodes **addressed** `input.bytes` against its current cut, never re-parses child output. Example: with flags 3, Ctrl+Shift+G release is `1b 5b 31 30 33 3b 36 3a 33 75` (`ESC[103;6:3u`). With no request the original plain text, logical keys, and raw control bytes are unchanged.

### A physical Row

Every row represents exactly `cols` cells, including blanks. `{}` denotes an all-default blank row. The following sparse fields are optional; omitted fields mean the stated defaults:

| Field | Contents |
|---|---|
| `chars` | String of **base Unicode scalar values**, one per physical column from 0. Default `""`; any omitted trailing columns have base U+0020. Index scalars, **not** bytes, UTF-16 units, grapheme clusters or display widths. A wide character's trailing spacer still occupies its own scalar slot (possibly implicit space). |
| `marks` | Default `[]`. Sorted entries `{ "col": u16, "text": string }`: append these zero-width scalars, in order, to the base at that column. Never position later columns by counting marks. |
| `styles` | Default `[]`. Sorted, nonoverlapping runs described below. Columns not covered by a run use default foreground/background, no underline color and zero flags. Runs can include trailing blank cells. |
| `wrapped` | Boolean, default `false`. The right margin soft-wraps into the next physical row; `false` is a hard boundary. This flag can cross the history/screen boundary. |
| `links` | Default `[]`. Sorted, nonoverlapping hyperlink spans `{ "start": u16, "end": u16, "id": string, "uri": string }`. IDs are opaque. URI and ID are **inert application data**: do not open, dereference, or replay them as terminal escapes. |

A style run is `{ "start": u16, "end": u16, "flags": u16, "fg": Paint, "bg": Paint, "underline": Paint }`. `start` (inclusive) and `end` (exclusive) are required physical columns; `0 <= start < end <= cols`. Same bounds for link spans; mark columns are less than `cols`. `flags` defaults to 0. `fg`, `bg` default to the corresponding terminal theme color; omitted/`null` `underline` means no explicit underline color. Each run is a complete style, not relative to its predecessor.

`flags` is a bitmask (decimal values): 1 inverse, 2 bold, 4 italic, 8 single underline, 32 wide glyph head, 64 trailing wide spacer (no additional glyph/advance after the head), 128 dim, 256 hidden, 512 strikethrough, 1024 leading wide spacer (blank margin cell when a wide glyph wrapped to the next line), 2048 double underline, 4096 undercurl, 8192 dotted underline, 16384 dashed underline. Bit 16 is reserved; soft wrap is carried in `wrapped`. Ignore unrecognized style bits. For human-readable text, skip both kinds of spacer, append each base scalar **and its marks**, and trim trailing U+0020. To paint a physical row, paint the leading margin spacer as one blank column and never double-advance at the trailing spacer.

A `Paint` has exactly one variant: `{"rgb":[red,green,blue]}` (each 0–255), `{"indexed":n}` (palette index 0–255), or `{"named":n}` (symbolic theme color). Named 0–7 are black, red, green, yellow, blue, magenta, cyan, white; 8–15 are their bright counterparts. Named 256 is default foreground, 257 background, 258 cursor, 259–266 dim black through dim white, 267 bright foreground, 268 dim foreground. Preserve the distinction between a named color and a palette index, even if local rendering resolves them to the same color.

Example row with a wide glyph, combining acute and a red foreground: `{"chars":"界 x","marks":[{"col":0,"text":"́"}],"styles":[{"start":0,"end":1,"flags":32,"fg":{"named":1}},{"start":1,"end":2,"flags":64,"fg":{"named":1}}]}`. Column 2 holds `x`, regardless of the byte length of `界` or the combining mark.

Treat all strings as data, not terminal programs. A TTY renderer should clear/position and generate its own SGR/cursor sequences, render control-containing cell text as safe printable replacements (retained HT as a cell space), and reset styles between rows. Rendering a row does not join its soft wraps or append a newline. Host fonts, theme colors and underline capabilities can differ; the wire representation is authoritative.
