# treefx

Call-graph navigation over your repositories, built on **tfx**, a small memory-bounded indexer written in Rust (`idx/`).

- **Server + web UI** – browse files, select a line, press *Display graph*: callers on the left, what the line calls on the right. Click any node to expand callers/callees, or find usages and allocations.
- **TUI** – `treefx tui` for querying from the terminal.
- **CLI** – every query is a command; `--json` for scripts.
- **MCP server + skill** – `treefx mcp` lets an AI agent ask who calls a function, what uses a type, what implements an interface.
- **Neovim plugin** – symbol search, go-to-definition, callers/callees/usages/allocations as pickers or quickfix.

```
 nvim plugin ─┐                       ┌─ tfx serve (Rust) ── tree-sitter facts ─ SQLite (one file per repo)
 treefx CLI  ─┼─ treefx (Go) ─ HTTP ──┤                      ├─ background, resumable indexing
 treefx TUI  ─┤                       └─ /v1/*               ├─ inotify watcher -> re-index on save
 web UI ──────┘  (served by `treefx serve`)                  └─ the file you open is indexed first
```

treefx (Go) has no parser. `tfx` lists a repository's files (from git), parses them with tree-sitter, stores compact per-file facts (definitions, references, imports) and binds names to definitions when you ask. Nothing global is kept in memory, so memory use is set by `--workers` and `--budget-mb`, not by repository size: the Linux kernel (65k files, 4M symbols) indexes in about two minutes at ~220 MB peak and answers queries in milliseconds.

Languages: Odin, C#, Rust and C. Resolution is name- and structure-based (Odin packages are directories, C `static` functions stay in their file, `pkg.name` follows imports); ambiguous matches are marked.

## Build

```sh
make treefx     # -> bin/treefx   (pure Go, seconds)
make tfx        # -> bin/tfx      (Rust; needs cargo and a C compiler, about a minute)
```

`treefx` finds `tfx` via `--tfx`, `$TREEFX_TFX`, next to the `treefx` binary, `idx/target/release/`, or `$PATH`.

## Run

```sh
bin/treefx serve ~/code/app ~/code/lib    # starts tfx if needed, tracks both repos, serves the UI
# -> http://127.0.0.1:7480

# Serve over HTTPS on the LAN with a password (generates & caches a self-signed cert in ~/.cache/tfx/tls)
bin/treefx serve --addr 0.0.0.0:7480 --https --password 'secret'
# Or bring your own certificate / pass password via env:
TREEFX_PASSWORD='secret' bin/treefx serve --addr :7480 --tls-cert cert.pem --tls-key key.pem
```

When `--password` (or `$TREEFX_PASSWORD`) is set, the web UI and `/api/*` endpoints require HTTP Basic Auth (any username, with that password). Pass `--https` (or `--tls-cert` and `--tls-key`) so credentials and source code are encrypted on the wire.

`serve` listens at once. `tfx serve` is started detached (log: `~/.cache/tfx/server.log`) and shared with later `treefx` commands; indexing runs in the background, so a banner shows how many files are left and queries already work for what is indexed. Opening a file moves it, its directory and what it imports to the front of the queue. `GET /api/status` reports startup (`starting`, `tracking`, `ready`, `error`); `GET /api/repos` reports per-repository progress.

The file list comes from git (`git ls-files` plus untracked, non-ignored files), so build output, vendored clones and ignored trees are not indexed. Submodules are skipped unless chosen:

```sh
treefx track ~/code/app --submodule projects/lib --exclude 'third_party/**'
treefx track ~/code/app --all-submodules
```

Tracking is persistent (`~/.cache/tfx/repos.json`). `treefx untrack <path>` removes a repository and its index. Saved edits, new files and deletions are picked up by an inotify watcher (plus a rescan every two minutes) and the UI refreshes the open file and graph.

### Web UI

| Action | How |
| --- | --- |
| Open a file | click it in the tree, or search symbols (`/`) |
| Select a line | click it (`j`/`k` move the selection) |
| Display graph | **Display graph** button, `g`, or double-click the line |
| Choose what to graph | chips above the code: `in X` is the enclosing function/type, `-> Y` are the symbols referenced on the line. Clicking an identifier picks it. |
| More from a node | click it: callers, callees, usages, allocations (instantiations), re-center, open source |
| Include tests | **tests** checkbox in the header (test files and test functions are skipped by default; remembered in the browser) |
| Read generic code as another platform | **platform** selector in the header (`windows`, `arm64`, ...; Odin and C variants; default: this machine) |
| Resize panes | drag the borders between the file tree, source and graph; double-click a border to reset |
| Pan / zoom | drag / wheel; **Fit** resets |
| Deep link | `http://127.0.0.1:7480/#repo/path/file.go:42!g` |

The orange edge is the call made on the line you selected. Dashed grey edges are non-call relations (e.g. `instantiates`, or `passes`: the function is handed on as a value, like `thread.create(worker)`). A rose dotted edge with a **?** is an ambiguous call: the name matched several definitions and the index could not tell which. Click the **?** to see every candidate (click one to open it, shift-click to center the graph on it). Chips and usage lists mark ambiguous matches with a **?** too.

### CLI

A `<target>` is a symbol ID (`repo#1234`), `FILE:LINE[:COL]` (the column picks an identifier on that line), or a name. A `FILE:LINE` target in a file that is not indexed yet is indexed first (the command waits a few seconds for it).

```sh
treefx search handle --kind method
treefx callers internal/app/run.go:57:12 --depth 2
treefx calls   Server.Handle
treefx usages  Config
treefx allocs  Config                # where a type is instantiated
treefx impls   Handler
treefx graph   main.go:12 --format dot | dot -Tsvg > g.svg    # also: text, json, mermaid
treefx repos | treefx files <repo> | treefx locate /abs/file.go
```

Test code is left out of every result unless you pass `--tests` (test files such as `*_test.odin`, `tests/` directories, `@(test)`, `#[test]`, `[Fact]`, kernel selftests; see [idx/DESIGN.md](idx/DESIGN.md)). Odin code with per-OS variants (`event_linux.odin`, `event_windows.odin`, `#+build`, `when ODIN_OS`) is read as your own platform; `--os windows` reads it as another.

Output is `path:line: kind name`, so it works with `grep`-style tooling and quickfix lists.

### TUI

`treefx tui [query | FILE:LINE | symbol-id]`

`/` search · `j`/`k` move · `enter` drill into a symbol · `tab`/`1`–`5` callers, calls, usages, allocs, impls · `backspace` back · `o` open in `$EDITOR` · `q` quit. Greys like the web UI; a rose `?` in front of a result means the call may point to another definition.

### Neovim (0.10+)

```lua
-- lazy.nvim
{ dir = "~/devel/treefx/nvim", config = function()
    require("treefx").setup({ keymaps = true })   -- \s \d \f \k \c \o \u \a \i \g
end }
```

Without a plugin manager: run `make install-nvim` (it links `nvim/` into `~/.local/share/nvim/site/pack/treefx/start/`, which Neovim loads by itself), then put `require("treefx").setup({ keymaps = true })` in your `init.lua` (`keymaps = "<leader>t"` or any other string sets another prefix). Optional: telescope.nvim gives a live symbol picker; otherwise `vim.ui.select` is used (so fzf-lua / snacks pickers work too). `:checkhealth treefx` verifies the setup, `:help treefx` lists the commands. Results show the same `?` for ambiguous calls (highlight group `TreefxAmbiguous`; kind and path columns link to `Comment`), and `:TreefxEnrich` asks the language server about the current file.

`:TreefxSearch`, `:TreefxDefinition`, `:TreefxCallers[!]`, `:TreefxCalls[!]`, `:TreefxUsages[!]`, `:TreefxAllocs[!]`, `:TreefxImpls[!]` (`!` -> quickfix), `:TreefxGraph` (opens the browser at the cursor line), `:TreefxTui`, `:TreefxTrack`.

Results come from the saved file on disk: save before querying (the plugin warns when the buffer is modified).

## Agents (MCP and skill)

`treefx mcp` is a [Model Context Protocol](https://modelcontextprotocol.io) server on stdin/stdout. It uses the same `tfx` index as everything else (started on first use), so an agent, the web UI and your editor share one index and one memory budget.

```sh
# Claude Code
claude mcp add treefx -- /path/to/bin/treefx mcp            # tracks nothing by itself
claude mcp add treefx -- /path/to/bin/treefx mcp ~/code/app  # also tracks this repository

# Antigravity (agy): bundled plugin (MCP server + skill, expects `treefx` on $PATH)
make install-agy                  # links agy/ into ~/.gemini/config/plugins/treefx
# or register the MCP server manually:
agy mcp add treefx -- /path/to/bin/treefx mcp
```

or in `.mcp.json` / `.agents/mcp_config.json` / any MCP client:

```json
{ "mcpServers": { "treefx": { "command": "/path/to/bin/treefx", "args": ["mcp", "/path/to/repo"] } } }
```

When started from a project directory, `FILE:LINE` targets and printed paths are relative to that directory. When started globally (for example via the `agy` plugin), it follows MCP `roots` if the client provides them, and tools also accept absolute paths or `workspace` / `path` arguments. Flags are the common ones (`--tests` to include test code by default, `--os`, `--url`, `--tfx`).

| Tool | Answers |
| --- | --- |
| `search` | definitions matching a name |
| `definition` | where a symbol is defined, its signature, other definitions of the same name |
| `callers` / `callees` | who calls it / what it calls (`depth` for transitive) |
| `usages` | every use, with the source line (calls, instantiations, type references) |
| `allocations` | where a type is instantiated |
| `implementations` | what implements an interface, trait or base class |
| `graph` | callers and callees as an indented tree |
| `outline` | the symbols in a file, with line ranges |
| `line` | what each reference on a line resolves to, with every candidate for an ambiguous one |
| `enrich` | settle a file's unsettled references with the language server (when enabled, see above) |
| `status` / `track` | what is indexed and pending; start indexing a repository |

A target is a name, a symbol id from an earlier result, or `FILE:LINE[:COL]`. Results marked `?` matched several definitions; every answer says when the index is still being built. `tests` and `os` can be given per call.

`skills/treefx/SKILL.md` teaches an agent when to use these tools and how to read the results (ambiguity marks, partial indexes, what the index cannot see). `make install-skill` links it into `~/.claude/skills`; `make install-agy` installs the bundled Antigravity plugin (MCP config + skill) into `~/.gemini/config/plugins/treefx`, or `make install-agy-skill` links just the skill into `~/.gemini/config/skills` (or copy into `.claude/skills/` or `.agents/skills/` per project).

## Language servers (optional)

The index works from names and structure, so some calls stay ambiguous (`?`) or are missed. A language server knows the real types. When enabled for a language, treefx asks it about the references of a file **you open** that the heuristics could not settle, and remembers the answers in the index:

```sh
treefx lsp on csharp          # this repository: csharp (also: rust, c, odin)
treefx lsp                    # what is enabled, and the running server's memory
treefx enrich src/Foo.cs      # ask now, for one file
treefx lsp off                # back to heuristics only
```

Without a command, opening a file in the web UI or asking an agent for it is enough: the answers arrive a few seconds later (the UI shows a note and redraws the graph). In the ambiguity popover there is also an **Ask the language server** button. A server-wide default is `tfx serve --lsp csharp,rust` or `TFX_LSP=csharp`.

What it changes: a call the language server places in the repository binds to exactly that definition; one it places in a library (`Queue.Peek`) binds to nothing; calls the heuristics dropped because they could not type the receiver (`Pick(new Item()).Go()`) come back. Answers belong to the file's content and are dropped when it changes.

It is heavy by nature, so it is bounded:

* it is **off** until you turn it on, per repository and language;
* one server runs at a time, stopped after 2 minutes idle;
* a server whose memory (with its child processes) passes `--lsp-mem-mb` (default 3072) is killed, also while it is still loading a solution;
* if `tfx` itself is killed, a watchdog kills the server too;
* at most 300 references are asked per file and run.

Servers: `csharp-ls`, `rust-analyzer`, `clangd`, `ols` must be on `PATH`. To use another command or flags (for example `csharp-ls --solution src/App.sln` in a monorepo), set it in `repos.json` under the repository: `"lsp": {"csharp": ["csharp-ls", "--solution", "src/App.sln"]}`. The server is started in the repository root; if the root has no `Cargo.toml` (Rust) or solution/project file (C#), in the nearest folder above the file that has one. A server that is still loading its project is waited for (up to 2 minutes) before it is asked. `rust-analyzer` takes about 1.4 GB on a small crate (it loads the standard library). `clangd` needs a `compile_commands.json` to be useful. `csharp-ls` and `rust-analyzer` have been tried against real code.

## Jumping into the SDK

Go to definition can also land in the language's own library, for names the project does not define (`thread.create`, `strings.clone`, `HashMap::new`, `fs::read_to_string`). Point treefx at the sources once:

```sh
treefx sdk odin ~/devel/github/odin/Odin   # your Odin checkout: core:, base: and vendor:
treefx sdk rust                            # rust-src of rustup ($RUSTUP_HOME or ~/.rustup)
treefx sdk                                 # what is set; treefx sdk off odin removes one
```

Rust needs the `rust-src` component (`rustup component add rust-src`). The sources are indexed like a repository (a minute or so; Odin 2,800 files, Rust 2,300), but they take part **only** in go to definition: not in search, callers, usages or graphs, and not in the repository list of the web UI (until a jump lands there). Where it works:

* web UI: Ctrl/Cmd+click on a word, or select it and press `F12`; `i` shows documentation (below);
* nvim: `\d` and `\f`; CLI: `treefx symbol --jump FILE:LINE:COL`.

The package or module comes from the import: Odin `import "core:thread"` then `thread.create`; Rust `use std::thread;` then `thread::spawn`, `use std::collections::HashMap;` then `HashMap::new`, or `use std::fs::read_to_string;` then `read_to_string`. A fully written `std::thread::spawn(...)` with no `use` is not followed yet.

**C#** has no sources to point at. With the language server on (`treefx lsp on csharp`), a Ctrl+click on a library call that has no definition, or `i` in the web UI, opens a popup with the server's documentation (signature and doc comment). In nvim `\k` (`:TreefxDocs`) shows the same in a floating window, and `treefx docs FILE:LINE:COL` prints it. This works for any language that has a server enabled.

## Notes and limits

- **Accuracy is heuristic.** There is no type checker. Calls through function pointers, interfaces or dynamic dispatch are missed, C# follows namespaces, `using`s, receiver types, argument counts, member chains (`a.B.C()`), generic and element types, `var` types inferred from expressions, `out var`, tuples and nested types, `switch` expressions, patterns (`is { P: var x }`) and nested tuples. Per-OS/architecture variants are narrowed for Odin and C (`arch/<name>/` directories, `#ifdef` on platform macros, `--os`) but not by other build options such as Kconfig features. `impls` works for Rust (`impl Trait for Type`) and C# (base lists) only.
- **Partial results while indexing.** Callers and callees only see indexed files; the UI banner and `treefx repos` show what is left, and graphs carry a caveat until it reaches zero.
- **`tfx serve` has no authentication.** It binds to loopback and refuses requests carrying an `Origin` header (browsers), but it serves repository source: do not expose it on a network interface. `treefx serve` is the browser-facing server and applies the same cross-origin guard.
- **One index server per user.** Repositories are tracked in `~/.cache/tfx`; `treefx` CLI, TUI, nvim and the web UI all use the same `tfx` process (`--url` / `$TREEFX_URL` to point elsewhere, default `http://127.0.0.1:7421`).

## Layout

```
cmd/treefx/          CLI entry point
internal/tfx/        tfx HTTP client
internal/core/       queries: graph, usages, allocations, line -> symbol, targets
internal/server/     JSON API, SSE relay, embedded web UI (web/)
internal/tui/        bubbletea TUI
internal/mcp/        MCP server (stdio)
skills/treefx/       agent skill for the lookups
agy/                 Antigravity (agy) plugin (MCP config + skill)
internal/daemon/     find/start the tfx binary
nvim/                Neovim plugin (lua/, plugin/, doc/)
idx/                 tfx: the Rust indexer and server (see idx/DESIGN.md)
gortex/              the previous indexer (Apache-2.0); no longer used by treefx
```
