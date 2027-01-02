# cargo-faster

Check your code, run your tests or start your app a moment after you save.
`cargo faster` compiles only the functions, types and tests that you edited. To run
them, it patches them into the program that is already built. Your code and your
`Cargo.toml` stay as they are.

    cargo faster check           # like cargo check: does it compile?
    cargo faster test --lib      # first time: a full build
    cargo faster test --lib      # after an edit: only the edit
    cargo faster run             # the same for a program, such as a web server
    cargo faster watch run       # restarts it whenever you save

When an edit cannot be handled that way, there is a normal full check or build
instead, and the tool says why. Release builds are not involved: `cargo build --release` is
the same plain Rust as before.

**Status: new and experimental.** It relies on compiler internals. Use it while you
edit, and run `cargo faster confirm` (your own `cargo test`) before you merge.

## Install

Needs x86-64 Linux, [rustup](https://rustup.rs) and a C compiler (`cc`).

    git clone https://github.com/jondot/cargo-faster
    cd cargo-faster
    cargo install --path . --locked

This also fetches the one nightly compiler that the tool is made for
(`nightly-2026-12-29`), as named in `rust-toolchain.toml`. Keep that toolchain
installed: the tool uses it to build your project, whatever toolchain the project
names. Your own `cargo` commands go on using yours.

macOS, Windows and ARM are not supported.

## Use

| Command | What it does |
|---|---|
| `cargo faster check [cargo check options]` | says whether the code compiles, with the compiler's usual errors |
| `cargo faster test [cargo test options] [filter] [-- test options]` | builds or patches, then runs the tests |
| `cargo faster run [cargo run options] [-- arguments]` | the same for a program |
| `cargo faster watch [check\|test\|run] [same options]` | does it again on each save |
| `cargo faster confirm [cargo test options]` | plain `cargo test`: your toolchain, no patching |
| `cargo faster init [--remove]` | tells coding agents that work on the project about the tool |

A project often has several test programs: one for each library, and one for each
file in `tests/`. After an edit, those that failed last time or contain the edited
code run first. With `--affected` the others are skipped.

Options such as `-p`, `--lib`, `--test`, `--features` and `--no-fail-fast` work as in
cargo. Select as little as you need, for example `-p my_crate --lib`, and keep to it:
each new combination of options starts with a full build. The test filter may change
freely.

Options that need plain cargo, such as `--release` or `--doc`, are passed on to it.

When something goes wrong, the last line that starts with `faster:` says whose problem it
is: `the edited code does not compile` is yours, `faster: error` is a limit of this tool,
and `full build needed` is normal.

It builds in `target/faster`, apart from your normal builds, so the first run compiles
everything once more and needs the disk space for it. Above 15 GB, a full build removes
what was not used for the longest time. Delete `target/faster` whenever you like.

Each set of options (`-p`, `--features`, ..) has its own saved build. The first run with
new options is a full build; after that you can go back and forth between them.

* `FASTER_VERBOSE=1` shows timings and what was patched.
* `FASTER_NO_REBUILD=1` stops with exit code 98 where a full build would start.
* `FASTER_MAX_GB=30` sets another limit for `target/faster`, `0` none.
* `FASTER_NO_OPT=1` builds without the light optimization that is on by default.

## With Claude Code and other coding agents

Agents type `cargo check` out of habit. To tell them about this tool, run this once in
your project, and commit the result if your team uses the tool too:

    cargo faster init

It adds a short guide to `AGENTS.md` and `CLAUDE.md`, in a marked section, and leaves
the rest of these files alone. For Claude Code it also adds a reminder to
`.claude/settings.json`: the first plain `cargo check` or `cargo test` of a session is
stopped once and the better command is named. Plain cargo works after that, and the
guide asks for it as the final check. Where the tool is not installed, the reminder
does nothing. `cargo faster init --remove` takes all of it out again.

Expect the gain in single checks and test runs, more than in whole tasks: much of an
agent's time goes to the project's final checks, and those stay with plain cargo.

## Speed

Medians after changing one function, each time undone again (4 cores, December 2026).
In all of these, the verdict was the one that cargo gave.

| check after an edit | edits | `cargo check` | `cargo faster check` | full checks needed |
|---|---|---|---|---|
| ripgrep | 40 | 0.37 s | 0.05 s | 0 |
| Tokio | 13 | 1.3 s | 0.10 s | 2 |
| Loco | 12 | 2.8 s | 0.20 s | 2 |
| Ruff | 15 | 6.0 s | 0.20 s | 3 |

| test after an edit, including running the tests | edits | `cargo test` | `cargo faster test` |
|---|---|---|---|
| ripgrep, `--workspace --lib` | 20 | 1.3 s | 1.0 s |
| Tokio, `--lib` | 15 | 4.3 s | 1.3 s |
| Loco, `--lib` | 12 | 16.8 s | 9.6 s |

Medians hide the slow ones. When a full check is needed, it takes longer than
cargo's: up to 6 s for Tokio, 12 s for Loco and 9 s for Ruff. So does the very first
one, for example 86 s instead of 42 s for Loco. `cargo faster check` also covers your
tests, which plain `cargo check` leaves out. The gain shrinks as edits pile up without
a full check: after 40 in ripgrep, 0.22 s against cargo's 0.34 s.

It saves compiling and linking, not the time that your tests take to run. The
larger the crate and the more crates depend on it, the more you gain. In a small
project there may be little to gain.

## What is patched

* bodies of functions and methods, also async, generic, `const` and inlined ones
  (one exception below)
* new, removed and renamed functions, and changed signatures. The callers are
  compiled again too, also in other crates
* new types, traits, `impl` blocks and module files; changed constants and statics
* tests: new, changed, renamed, removed; `#[tokio::test]`, `#[rstest]`, `#[serial]`
* programs of the package that its tests start with `CARGO_BIN_EXE_..`

## What causes a full build

* a struct, enum, trait or macro that changed, or a method added to or removed from
  an existing trait `impl`
* the body of a trait method in an `impl` with type parameters, such as
  `impl<T> Stream for Wrapper<T>`
* code inside a macro call, such as Tokio's `cfg_rt! { .. }`
* `Cargo.toml`, `Cargo.lock`, build scripts and their inputs, embedded files
  (`include_str!`, templates), environment variables that the build reads
* a new file in `tests/`, `examples/`, `benches/` or `src/bin/`
* tests that start a program in a way that could lose the patch: without the
  environment, or from a copy
* a change that much other code depends on, or that could alter the meaning of code
  you did not touch

A full build here can take somewhat longer than your normal one.

## Not supported

Documentation tests, `--release`, `--target`, `--no-run` and `--message-format` go to
plain cargo. Test targets with their own runner (`harness = false`) do not work.

## Where a patched run can differ from a real build

* `test` and `run` do not report warnings, lints and privacy errors in edited code.
  `check` does, except for unused functions and imports, which only a full check
  finds. It does not repeat the warnings of code that you did not edit.
* Line numbers in panics are off in *unedited* functions below an edit.
* Patched functions have no name in backtraces, and `type_name` differs in them.
* An edit that makes a future lose `Sync` is not noticed. Losing `Send` is.
* A `static` inside of an edited function starts as a new copy.
* If a build script does not name its inputs, the tool assumes that the `.rs` files
  that are compiled, `*.md` files and pending snapshots are not among them.
* If the compiler crashes on a patch, there is a full build.

`cargo faster confirm` shows what the real build says.

## How it works

`faster-rustc` is the ordinary compiler, used as a library. In a full build it also saves
what later patches need, and keeps callers from relying on the inside of a function
that may change. For an edit it compiles the changed items as if they were still
inside of their crate, a small linker places them against the running program's
addresses, and the old functions jump to the new ones.

| File | Purpose |
|---|---|
| `src/bin/faster_rustc.rs` | the compiler driver |
| `src/session.rs` | full builds, and noticing when one is out of date |
| `src/diff.rs`, `src/plan.rs` | what changed, and what must be compiled for it |
| `src/space.rs` | keeps `target/faster` below its limit |
| `src/lints.rs` | warnings and lints in `check` |
| `src/patch.rs`, `src/link.rs` | compiles and links the patch |
| `src/init.rs` | the guide and the reminder for coding agents |
| `src/async_rt.rs`, `src/test_rt.rs` | support code that goes into patches |

`cargo test` runs the tool's own tests. They make the edits in `tests/edits.txt`,
`tests/traps.txt` and `tests/checks.txt` to sample projects, one at a time and piled up,
and compare each result with plain cargo.

To move to another nightly, change `rust-toolchain.toml` and `build.rs` and fix what the
compiler reports. `FASTER_ANY_NIGHTLY=1` skips the version check while you try.

The idea of stopping an edit at the function's signature comes from
[Blood](https://github.com/anomalyco/blood). No code was taken from it.

## License

MIT or Apache-2.0, at your option.
