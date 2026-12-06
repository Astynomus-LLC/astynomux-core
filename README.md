# astynomux-core

`astynomux-core` is the headless Astynomux daemon. This Cargo package builds the `astynomux_core` Rust library and the `astynomux-core` executable (`astynomux-core.exe` on Windows). It runs without a display or an installed client.

## Ownership

- **Core owns sessions, pane layouts, PTYs and child processes.** It interprets terminal output, retains grids and scrollback, and reflows panes. It owns the versioned local socket protocol and is the only writer of the session checkpoint. Disconnecting a client does not terminate a session. Restarting the daemon restores saved grids and layouts, not live processes.
- **An opted-in terminal pane can also own a live UI tree.** Core negotiates TSP with omp on the existing PTY, retains and patches the tree with or without viewers, and exposes a [snapshot and update stream](PROTOCOL.md#retained-ui-tree-stream-18). Ordinary launches stay on terminal rows; a tree is not an ACP transcript or a checkpoint.
- **A conversation pane owns a stdio agent, not a terminal.** Core handles ACP initialization, prompts, permission decisions, cancellation, model changes, text file methods and normalization. Local clients act on an addressed pane and subscribe to its transcript and optional live controls; no ACP messages are forwarded to a renderer. The checkpoint restores the transcript without executing the agent or replaying a grant.
- **The `astynomux` shell owns the window and rendering.** Tabs, view focus, fonts, painting, and scroll position belong to the shell. The shell attaches to daemon grids and sends addressed input and layout requests through the socket; it does not open PTYs or write checkpoints. `astynomux-cli` is another client of the same protocol.

The library exposes the session and terminal types, the `surface` and `conversation` models, `protocol` codec, `transport`, and `server::run` for the binary. Clients may use core types; core has no dependency on the GUI, GPUI, the CLI, or the client library, including in its tests.

## Build and run

From this directory with stable Rust:

```sh
cargo build
cargo test
cargo run -- --config /absolute/path/to/config.toml
```

The config argument is optional. The default is `~/.config/astynomux/config.toml`; the default socket is `astynomux.sock` under `~/.local/share/astynomux`. For an isolated daemon, put these settings in a private directory and pass that config to both the daemon and its clients:

```toml
data_dir = "data"
socket_path = "ipc/s"
```

Paths here are relative to the TOML file. Access to the local socket grants control of that user's sessions; do not expose it as a shared service. Git is needed for repository-backed worktrees, not for a plain shell session.

This standalone checkout contains the daemon and its tests from `crates/core` in the [Astynomux workspace](https://github.com/Astynomus-LLC/astynomux). No sibling checkout is required. Use `cargo build --locked` and `cargo test --locked` to reproduce the dependency set. See the [wire protocol](PROTOCOL.md), [configuration](docs/configuration.md), and [persistence format](PERSISTENCE.md).
