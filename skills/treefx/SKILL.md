---
name: treefx
description: Look up code structure from a pre-built call-graph index instead of grepping: who calls a function, what it calls, where a type or constant is used or instantiated, what implements an interface, where a symbol is defined, what a file contains. Use for C#, C, Odin and Rust repositories tracked by treefx, especially large ones, and before changing or deleting a function whose callers you do not know.
---

# treefx: call-graph lookups

treefx keeps an index of definitions and references for the tracked repositories and answers structural questions in milliseconds. It is faster and less noisy than grep for "who calls this", because it knows which definition a call refers to when several functions share a name.

It is available as the MCP server `treefx` (tools below). If the tools are not present, the CLI does the same: `treefx callers <target>`, `treefx calls`, `treefx usages`, `treefx allocs`, `treefx impls`, `treefx search`, `treefx graph`.

## When to use it

| Question | Tool |
| --- | --- |
| Where is `X` defined? What is its signature? | `definition` (or `search` to find the exact name) |
| Who calls `X`? What breaks if I change it? | `callers` (use `depth: 2` or `3` for transitive callers) |
| What does `X` call? | `callees` |
| Where is type/constant/enum `T` used? | `usages` |
| Where is `T` created? | `allocations` |
| What implements interface/trait/base `I`? | `implementations` |
| How does `X` fit in? | `graph` (callers above, callees below) |
| What is in this file, before I open it? | `outline` |
| A result is marked `?`: what else could it be? | `line` on the call site: lists every candidate with its id |
| Make the `?` marks in a file go away | `enrich` on the file (needs the language server on; see below) |
| Is the index ready? Is this directory tracked? | `status`, then `track` if not |

Use grep or reading instead for: text in strings or comments, configuration, languages the index does not cover, and anything you need to see in context. Use treefx to find *which* files to read.

## Targets

`target` is any of:
- a name: `Handle`, `Server.Handle`, `TunnelLimits`
- a symbol id from an earlier result: `cosinium#1409`
- `FILE:LINE` or `FILE:LINE:COL`, absolute or relative to the workspace/working directory; the column picks the identifier on that line (`src/a.cs:60:30`)

If `treefx mcp` was started globally outside your repository, pass absolute paths (or `workspace: "/path/to/repo"`), and pass `path: "/path/to/repo"` to `status` and `track`.

A bare name may match several definitions. The answer uses the best match and lists the others with their ids. If that is not the one you meant, call again with the id.

## Reading the results

- Each line is `path:line: kind name`, relative to the working directory when inside it. Open the file at that line to confirm.
- `[calls]`, `[instantiates]`, `[references]`, `[passes]` (the function is handed on as a value: a callback, thread entry, event handler) say how the symbol is used at that site. Usages also print the source line.
- A trailing `?` means the call matched several definitions and could not be narrowed. Treat it as a candidate and check the code.
- `(test)` marks test code. Tests are hidden unless you pass `tests: true`. Pass it when you are changing a function and need to know which tests exercise it.
- Generic OS or architecture code is read as this machine. Pass `os: "windows"` (or `arm64`, `linux/arm64`, ...) to see another platform's variant.
- A `NOTE: indexing is still running` line means results cover only part of the repository. A missing caller may just not be indexed yet: ask again later before concluding there are none.
- `(limit N reached)` means more exist: raise `limit`, or narrow with a more specific target, `kind`, or `repo`.

## Language server

`symbol --jump FILE:LINE:COL` also resolves library names into the language's SDK sources when the person has run `treefx sdk` (Odin `core:`/`base:`/`vendor:`, Rust std); the result's repo is `sdk-odin` / `sdk-rust`. `docs FILE:LINE:COL` prints the language server's documentation of the name (needs `lsp on`).

If a person has run `treefx lsp on <language>`, `enrich <file>` asks the language server about the file's `?` calls and about calls the index could not bind, and remembers the answers. It is exact where it answers, but slow the first time (it loads the project), so use it on the file you are about to change or rely on, then ask `callers`/`usages` again. It says what it settled; `line` then marks those references "(decided by the language server)". If it reports that no server is enabled, do not retry: fall back to `line` and reading the code.

## What it cannot see

The index works from names and structure, not a type checker.
- Calls through function pointers, delegates, interfaces, reflection, and dependency injection are missed or ambiguous.
- Macros and code generation are not expanded.
- Dynamic dispatch means `callers` of an interface method may not list the implementations' callers. Combine it with `implementations`.

So "no callers" is a strong hint, not a proof. Before deleting something, also grep for its name.

## Working pattern

1. `search` for the name if you are not sure of it, or `outline` the file you are in.
2. `definition` to confirm you have the right symbol and get its id.
3. `callers` / `usages` for impact, `callees` / `graph` for understanding.
4. Read the few files these point to, rather than many files found by grep.

If the working directory is not tracked, `status` (pass `path` if the MCP server runs globally) says so; `track` starts indexing it (queries work on what is indexed so far, and the file you ask about is indexed first).
