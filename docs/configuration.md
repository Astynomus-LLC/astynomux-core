# Configuration

No config file is required. The daemon, desktop and CLI accept `--config PATH`; on the CLI put it before the command. The default is `~/.config/astynomux/config.toml`. Relative paths resolve from the TOML file’s directory. Desktop preferences are stored separately beside it, with `.desktop.json` appended.

| TOML key | Default | Purpose |
| --- | --- | --- |
| `data_dir` | `~/.local/share/astynomux` | Private checkpoints, writer lock and linked worktrees |
| `socket_path` | `astynomux.sock` inside `data_dir` | Local socket used by all clients |
| `daemon_binary` | Sibling `astynomux-core`, then `PATH` | Explicit daemon executable for desktop startup |
| `scrollback_lines` | `10000` | Retained primary-screen rows per pane; `0` disables history, maximum `100000` |
| `intercept_harnesses` | `["omp"]` | Bare commands eligible for native rendering when native UI is enabled. Supported: `omp`, `codex`, `claude`, `gemini`, `opencode`. `[]` disables interception. |
| `harnesses` | Built-in launch commands | Executable and argument prefix per harness for handoff, delegation and schedules |
| `schedules` | `[]` | Tasks the daemon launches on a UTC schedule |

Use private data and socket directories: anyone who can use the socket can control the sessions. Use a short socket path and do not use `/tmp` itself as a private directory. A missing TOML uses defaults; unreadable files, invalid values and unknown keys are errors. Restart the daemon to reload file edits; a restart stops running children.

```toml
data_dir = "data"
socket_path = "run/astynomux.sock"
scrollback_lines = 4096
```

## Settling

Use **Settings → Settling** to apply rules without restarting the daemon. Settling removes a session from Active without deleting its history. Pins, active work and pending requests block auto-settle.

```toml
[settling]
inactivity_days = 3      # 0 disables this rule
settle_closed_pr = true  # merged or closed
cleanup_merged_pr = true
# cleanup_after_days = 30
```

A confirmed PR can be linked manually with `astynomux-cli link-pr ID OWNER/REPO NUMBER`. Cleanup waits for the five-second Undo window and skips live, dirty, locked or switched worktrees. Stop unrelated processes using the checkout before enabling cleanup: the daemon cannot track them. Cleanup keeps the branch and session history; un-settling does not recreate a removed checkout.

## Scheduled tasks

```toml
[harnesses]
pi = ["omp", "-p", "--"]

[[schedules]]
version = 1
name = "ledger-check"
cron = "30 9 * * MON-FRI"
harness = "pi"
task = "Check that today's ledger balances. Report the totals."
repo = "../accounts"
```

Each occurrence gets a new session, worktree and branch. `astynomux-cli schedules` lists loaded declarations. Missed runs are logged, not replayed. The built-in launch prefixes are `claude -p --`, `codex exec --`, `omp -p --` (`pi`) and `opencode run --`; the daemon appends the task as one literal argument. Install and configure the harness separately. See the [schedule contract](../PROTOCOL.md#schedule-v1).
