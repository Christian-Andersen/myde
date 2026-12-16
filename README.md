# myde

A terminal-first, single-process editor for one user. Vim-faithful modal
editing, LSP, a terminal workspace, project search, git, tasks, and a DAP
debugger — all in one process, with zero config files.

myde is deliberately opinionated: it is built like a personal tmux + vim +
quickfix replacement. Everything is a buffer (source files, terminal output,
search results, diagnostics), every action is a command (keybindings, `:`,
and `M-x` all bottom out in the same registry), and session state never
touches disk — no keymaps, no themes, no project files. Conventions are
compiled in.

## Features

- **Faithful vim editing** — modal editing as the spine: motions return
  ranges, operators consume them; counts, registers, `.` repeat, macros,
  marks, `f/t/F/T` with `;`/`,` repeats, operator-pending and visual modes,
  block-based undo.
- **Ex commands** — `:w :q :q! :wq :x :e :sp :vsp :N :set :s :g :d :y`,
  plus `:grep`, `:git`, `:task`, `:debug`, `:symbols`, `:cont/:over/:in/:out`,
  `:vars`, `:cq`, `:help`.
- **Full `$EDITOR` citizen** — `myde file` blocks, saves, quits, and returns
  an exit code (`:cq` = 1). Saves are atomic, preserve file mode, and follow
  symlinks; a non-empty buffer always ends with a newline on save.
- **Terminal workspace** — launching `myde` with no arguments opens a shell
  workspace already in Terminal mode (tmux-style). Terminal output is a
  buffer: scrollback, OSC 52/7/133, yankable text.
- **LSP** — rust-analyzer, `ty`, and `ruff` out of the box: diagnostics as
  virtual text with `]d`/`[d` navigation, completion popup, `gd`/`gr`
  jumps, `:symbols` picker, inlay hints.
- **Project search & git** — `:grep <pattern>` (gitignore-honouring,
  quickfix-style results buffer, Enter jumps), `:git` porcelain status,
  `:git diff [path]`, `:git blame <path>`.
- **Tasks** — `:task cargo|ruff|ty` runs check tools as children and lists
  their JSON diagnostics quickfix-style with Enter jumps.
- **Debugging** — `:debug [file]` launches a Python debuggee through DAP
  (debugpy), streams program output into a `[debug]` buffer, F9 breakpoints,
  `:cont/:over/:in/:out` stepping, `:vars` for the top frame.

## Build

```sh
cargo build --release
# or install into your cargo bin
cargo install --path .
```

Requires a stable Rust toolchain (edition 2024). No runtime configuration:
keymaps, themes, and language defaults are compiled in; `:set` mutates
session state only and nothing is ever written.

## Use

```sh
myde                # shell workspace (terminal-first launch)
myde file.rs        # edit a file
myde +42 file.rs    # open at line 42 (+ alone: last line)
EDITOR=myde script.sh   # works as $EDITOR
```

Inside the editor:

| Key | Action |
| --- | --- |
| `M-x` | command palette |
| `:` | ex command line |
| `C-s` | save |
| `C-w` | window commands (`s`plit, `v`split, `c`lose, `w`/arrows focus) |
| `]d` / `[d` | next / previous diagnostic |
| `F9` | toggle breakpoint (Normal mode) |
| `i` | insert (or re-enter a terminal pane) |
| `C-\` | leave Terminal mode for Normal mode |

Run `myde --help` for the full invocation summary.

## Repository layout

```
src/app.rs       editor state + command execution (+ ex parser)
src/buffer.rs    rope buffer, cursor, undo blocks, atomic save
src/vim.rs       modal state machine
src/render.rs    editor -> screen (panes, status lines, popups)
src/screen.rs    cell grid + diff renderer
src/backend.rs   crossterm TUI (input thread)
src/lsp.rs       JSON-RPC LSP client
src/dap.rs       DAP client (debug adapter over stdio)
src/term.rs      vte-driven terminal model with scrollback
src/git.rs       gix: porcelain status, unified diff, blame
```

The full design document lives in `AGENTS.md` (kept out of the repository
by global git excludes).

## Development

```sh
just check    # fmt + clippy + tests (via prek)
just test     # cargo test
just build    # release build
```

The codebase holds a hard line on quality: `unsafe` is denied, clippy runs
with pedantic/nursery/restriction lints as warnings denied in CI, there are
no `unwrap`/`expect`/panic paths reachable from user input, and every error
that reaches a user becomes a minibuffer message.

## License

Private project — not published.
