# Hilo

**An agent-first virtual filesystem.** Give your AI coding agent a
pre-built map of every codebase it touches — dependencies, entrypoints,
test coverage, blast radius — without burning context window on file reads.

[![License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-2021%2B-orange.svg)](https://rust-lang.org)

## Install

> **No prebuilt binaries are published yet.** As of v0.3.0 the
> [Releases](https://github.com/gethilo/hilo/releases) page carries artefacts
> for no platform, so every install path below builds from source — and
> **every path starts with `cargo`**. On a machine with no Rust toolchain,
> bootstrap it first (this needs no root):
>
> ```bash
> curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- --profile minimal
> source "$HOME/.cargo/env"
> ```

Which path applies to your host?

| Host | Path |
|------|------|
| you have `sudo` (or a full system toolchain) | [Standard source build](#standard-source-build) — one `apt install` |
| no `sudo`, but `pkg-config` and the FUSE 3 **dev** files are already installed | Standard source build — skip the `apt install` line |
| no `sudo` and no `pkg-config` (bare container images, agent sandboxes) | [No-sudo install](#no-sudo-install-bare-images-no-pkg-config) — pure-Rust FUSE, **no `pkg-config` needed** |
| no `sudo`, no `pkg-config`, but `apt` + network are available and you want the `libfuse3`-linked build | [Source build without sudo](#source-build-without-sudo) — unpacks the FUSE `.deb`s into `$HOME` |

### Standard source build

> **Build prerequisite:** a C/C++ linker (`cc`/`g++` + `ld`) is required.
> rustup's `--profile minimal` installs no linker, so the first build fails
> with a linker error until you install one (`build-essential` on
> Debian/Ubuntu).

```bash
git clone https://github.com/gethilo/hilo.git
cd hilo && make release                    # cargo build --release + strip
cp target/release/hilo ~/.cargo/bin/hilo   # put hilo on PATH
hilo --help
```

> **Binary size:** the release profile keeps debug line tables and symbols on
> purpose — `perf` and flamegraph need them to resolve frames (PERF-006) — so a
> plain `cargo build --release` leaves a ~1.4 GB artefact on disk. `make
> release` runs that same build and then `strip`s the binary to a shippable
> **~118 MB**.

Requirements:

- **Rust 2021 edition** (recent stable recommended) — to build from source.
- **`libfuse3` runtime library** (Ubuntu/Debian package `libfuse3-4`) — the
  standard `hilo` binary links it (`libfuse3.so.4`), so it must be present to
  run that binary at all, including commands that never mount. It is part of
  the standard Debian/Ubuntu base install (verified present-by-default on a
  fresh Debian 13 box — no action needed there); only minimal images
  (containers, stripped-down VMs) need `apt install libfuse3-4` explicitly.
  A [no-sudo install](#no-sudo-install-bare-images-no-pkg-config) links **no**
  `libfuse3` at all, so it needs neither this library nor the dev files.
- **`attr`** — *optional.* It provides the `getfattr`/`setfattr` commands used
  by the inspection examples below; Hilo itself reads and writes `user.vfs.*`
  xattrs through the kernel (the Rust `xattr` crate), so neither the CLI nor
  the daemon shells out to those binaries.
- **`libfuse3-dev`** and **`pkg-config`** — headers and the `fuse3.pc` file,
  needed only to *compile* the FUSE mount support in a source build. They are
  not runtime requirements, and they are not needed at all to run a prebuilt
  binary. A [no-sudo install](#no-sudo-install-bare-images-no-pkg-config) does
  not need them either: it selects `fuser`'s pure-Rust mount implementation.

```bash
# Ubuntu/Debian — installing libfuse3-dev pulls in libfuse3-4
sudo apt install build-essential pkg-config libssl-dev libfuse3-dev attr
```

> `libssl-dev` is **no longer required to build**: since QA-WARPFS-23 the
> workspace builds with vendored OpenSSL by default (compiled from source —
> needs only `perl` and a C compiler, so `cargo build --workspace` works on a
> clean machine with no OpenSSL dev package). The line above keeps it for the
> system-OpenSSL build variant (`cargo build --workspace
> --no-default-features`) and for anyone who wants the build to link the
> distro's libssl.

### Low-memory builders (≤4GB RAM)

**Minimum build memory: 8GB RAM recommended; 4GB agents may fail during
libduckdb-sys compilation.** Building `hilo_graph` (which depends on
`libduckdb-sys`) on agents with ≤4GB RAM fails with:

```
libduckdb-sys C++ SIGABRT (cc-rs, core dumped)
```

The DuckDB C++ compiler tries to allocate more memory than available during
compilation of large translation units, triggering OOM-kill → SIGABRT. This is
a known issue with cc-rs on low-memory systems and affects all agents on the
bunker fleet (≤4GB) and any CI runner with limited RAM. The failure is
**non-deterministic**: on identical 4GB hosts one fresh build passed in
~60 minutes while a sibling aborted mid-compile, because the abort depends on
what else the host is doing at that moment (sibling builds pushed the failing
host to loadavg 64 with 3.8/4.0 GB memory in use). `CARGO_BUILD_JOBS=1` lowers
the pressure sharply but cannot make a 4GB host safe under external
contention — if the abort persists even with `CARGO_BUILD_JOBS=1`, build on a
machine with more RAM.

**Opt in on a ≤4GB host.** Cargo parallelizes across all available cores by
default, which is what you want on the 8–16 core machines where most builds
run, so the cap is **not** committed in `.cargo/config.toml`. Set it yourself
for the one build that needs it:

```bash
# Default: one compile job per core (fastest on 8GB+ machines)
cargo build --release

# ≤4GB host: clamp to a single compile job, ~4GB-safe
CARGO_BUILD_JOBS=1 cargo build --release

# Between the two: cap at N compile jobs
CARGO_BUILD_JOBS=2 cargo build --release
```

cc-rs reports the abort as a bare `SIGABRT` with no cause. When the build dies
through `make release`, the wrapper names it instead:

```
Build failed: likely out-of-memory (OOM). Try reducing parallelism with CARGO_BUILD_JOBS=1 or use a machine with more RAM.
```

`make release` runs `scripts/build-hilo.sh`, which classifies SIGABRT/SIGKILL
exit codes and cc-rs `signal:` messages and prints that hint, while leaving
cargo's exit codes unchanged for normal compile errors.

First builds are slow (~15–30 min for OpenSSL + DuckDB from source);
incremental builds after that are fast. Leave the target/ cache in place.

### No-sudo install (bare images, no pkg-config)

On a bare image — a container, an agent sandbox, a stripped-down VM — where you
have **no `sudo`, no `pkg-config` and no FUSE development files**, this is the
path that works. It needs only `cargo`, a C/C++ compiler and `perl`, all of
which a userspace toolchain bootstrap can supply.

A source build hits one remaining wall on such an image — FUSE. OpenSSL was
the other one, and since QA-WARPFS-23 it is **vendored by default** (compiled
from source during the build), so `cargo build --workspace` works on a clean
machine with no `libssl-dev` and no `pkg-config` OpenSSL probe at all:

| Wall | How it fails | What removes it |
|------|--------------|-----------------|
| OpenSSL (`openssl-sys`, pulled in by `git2`) | *"Could not find directory of OpenSSL installation"* / *"pkg-config could not be found"* | **nothing needed since QA-WARPFS-23 — OpenSSL is vendored by default** (compiles from source; needs only `perl` and a C compiler). The old `--features vendored-openssl` flag still works and is now redundant |
| FUSE (`fuser`, pulled in by `hilo-fuse`) | `fuser`'s build script probes `pkg-config` for `fuse3.pc` and **panics** (`build.rs:47`, *"called `Result::unwrap()` on an `Err` value"*) when it cannot find it | `--no-default-features` — selects `fuser`'s **pure-Rust** mount implementation: no `pkg-config`, no `libfuse3-dev`, no `libfuse3.so` |

```bash
# 1. Rust, no root (skip if `cargo` is already on PATH)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- --profile minimal
source "$HOME/.cargo/env"

# 2. Point CC/CXX at the userspace C/C++ compiler when the image has no
#    gcc/g++ — agent images commonly bootstrap `zig cc` wrappers instead
export CC="zig cc" CXX="zig c++"

# 3. Build with the pure-Rust FUSE path (OpenSSL is vendored by default):
#    no pkg-config, no libfuse3-dev, no sudo, no libssl-dev
git clone https://github.com/gethilo/hilo.git && cd hilo
cargo build --release -p hilo-cli --no-default-features --features vendored-openssl
cp target/release/hilo ~/.cargo/bin/hilo
hilo --version
```

Notes:

- `--no-default-features` turns OFF the `libfuse` feature declared in
  `hilo-cli/Cargo.toml` / `hilo-fuse/Cargo.toml`. `libfuse` is **on by
  default**, so a plain `cargo build --release` is unchanged and still links
  the C `libfuse3`. Both mount paths drive the same `fuser` API with the same
  mount options and the same `/dev/fuse` protocol; the pure-Rust one issues
  the mount itself and falls back to the `fusermount3` helper when it is not
  privileged, exactly like the C library does.
- The binary built this way has **no `libfuse3` link at all**: `ldd
  target/release/hilo` lists no `libfuse3`, so the runtime `libfuse3-4`
  package is not needed either (the standard build does need it). Only
  `hilo mount` additionally needs the `fusermount3` helper (package `fuse3`);
  `init`, `graph`, `classify` and `serve --mcp` do not.
- `perl` must be present for the vendored OpenSSL build, and a C/C++ compiler
  for the bundled DuckDB build — whatever your privileges are. `zig cc` /
  `zig c++` satisfy both.
- The first build is slow — OpenSSL **and** DuckDB are compiled from source
  (expect 15–30 min); subsequent builds are incremental. The result is the
  same `hilo` CLI; it is not a reduced feature set.
- There is no prebuilt tarball to fall back on: as of v0.3.0 the
  [Releases](https://github.com/gethilo/hilo/releases) page publishes **no
  assets**, so every install path is a source build.
- On a ≤4GB host this build can abort mid-compile with `libduckdb-sys C++
  SIGABRT (cc-rs, core dumped)` — see [Low-memory
  builders](#low-memory-builders-4gb-ram) for the memory requirement and the
  `CARGO_BUILD_JOBS=1` recipe. It is an explicit opt-in: cargo otherwise
  builds with every core you have.
- If you *do* have `apt`/`apt-get` plus network access and specifically want
  the `libfuse3`-linked binary without root, [Source build without
  sudo](#source-build-without-sudo) below unpacks the FUSE `.deb`s into
  `$HOME` instead.

### Source build without sudo

This path also needs no root, but it still compiles against the C `libfuse3`
and therefore still needs a working `pkg-config` (it unpacks one into `$HOME`).
If you have no `pkg-config` at all, use the [no-sudo
install](#no-sudo-install-bare-images-no-pkg-config) above instead.

On a host where you cannot `sudo` — bare container images, agent sandboxes,
locked-down VMs — the build hits two walls, and only one of them is OpenSSL:

1. **OpenSSL** (`openssl-sys`, pulled in by `git2`). With no development
   headers the build dies with *"Could not find directory of OpenSSL
   installation"*. **Since QA-WARPFS-23 this wall is gone by default**: the
   workspace **vendors OpenSSL by default** (compiled from source — needs only
   `perl` and a C compiler — no sudo, no `libssl-dev`, no `pkg-config` for
   OpenSSL). The old opt-in `--features vendored-openssl` spelling still works
   and is now redundant. To use **system** OpenSSL instead, build with
   `--no-default-features` — that requires `libssl-dev` and `pkg-config`.
2. **FUSE** (`fuser`, pulled in by `hilo-fuse`). The feature does **not** cover
   this one: `fuser` 0.15 probes `pkg-config` for `fuse3.pc` while building and
   panics (`build.rs:47`) when it cannot find it. Supply the FUSE dev files
   from userspace instead — fetch the `.deb`s and unpack them under `$HOME`
   (`apt-get download` only fetches; it needs no privileges):

```bash
# 1. Rust, no root
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- --profile minimal
source "$HOME/.cargo/env"

# 2. FUSE 3 dev files under $HOME, no root
mkdir -p "$HOME/.local/hilo-deps" && cd "$HOME/.local/hilo-deps"
apt-get download libfuse3-dev libfuse3-4 pkgconf pkgconf-bin
for d in *.deb; do dpkg-deb -x "$d" root/; done

# 3. Retarget the unpacked fuse3.pc (its default prefix is /usr)
sed -i "s|^prefix=/usr|prefix=$PWD/root/usr|" root/usr/lib/x86_64-linux-gnu/pkgconfig/fuse3.pc

# 4. Build against the unpacked files: vendored OpenSSL + userspace FUSE dev
cd "$HOME"
git clone https://github.com/gethilo/hilo.git && cd hilo
env PKG_CONFIG="$HOME/.local/hilo-deps/root/usr/bin/pkg-config" \
    PKG_CONFIG_PATH="$HOME/.local/hilo-deps/root/usr/lib/x86_64-linux-gnu/pkgconfig" \
    cargo build --release -p hilo-cli --features vendored-openssl
cp target/release/hilo ~/.cargo/bin/hilo
```

Notes on step 2–4:

- `pkgconf-bin` is the package that ships the `pkg-config` binary on Debian 13
  and Ubuntu 24.04 and newer. If that download line fails on an older release,
  drop `pkgconf-bin` and download `pkgconf` — or `pkg-config` — on its own.
  `apt-get download` resolves every name in one call, so a wrong name downloads
  nothing at all; the step needs `apt` and network access.
- Everything else in the toolchain (`cc`/`g++`, `make`, `perl`) must already be
  in the image — a C/C++ compiler is required for the bundled DuckDB build
  whatever your privileges are. On images that bootstrap a userspace compiler
  (e.g. `zig cc` wrappers), point `CC`/`CXX` at it.
- The unpacked `.deb`s also carry `libfuse3.so.4`, so if `hilo` then refuses to
  start with *"libfuse3.so.4: cannot open shared object file"*, add
  `LD_LIBRARY_PATH="$HOME/.local/hilo-deps/root/usr/lib/x86_64-linux-gnu"`.
- `hilo mount` additionally needs the `fusermount3` helper (package `fuse3`) and
  kernel FUSE support **at run time**; `init`, `graph`, `classify` and
  `serve --mcp` do not.
- There is no "CLI only" build today — `hilo-fuse` is a hard dependency of
  `hilo-cli`, so *this* path (which links the C `libfuse3`) needs the FUSE dev
  files. The [no-sudo install](#no-sudo-install-bare-images-no-pkg-config)
  above drops that requirement instead of satisfying it.
- **Docker alternative:** where rootless Docker is available (it needs no sudo),
  build inside an image that already has the dev packages and copy
  `target/release/hilo` out of the container instead of unpacking `.deb`s.
- The first build takes longer — OpenSSL *and* DuckDB are compiled from source;
  later builds are cached.

> **Build time:** the first `cargo build --release` also compiles DuckDB
> (`duckdb-sys`)/Arrow from source — expect 15-20 min. A full source build
> needs a C/C++ toolchain (`g++`, e.g. from `build-essential`) and `pkg-config`;
> the FUSE 3 development package (`libfuse3-dev`) is needed for the C libfuse3
> mount path (`hilo-fuse`). `clang` and `CMake` are **not** required for the
> standard build.
> **OpenSSL needs no system package**: since QA-WARPFS-23 the workspace
> **builds with vendored OpenSSL by default** (compiled from source alongside
> the build — needs only `perl` and a C compiler), so a clean machine with no
> `libssl-dev` can `cargo build --workspace` out of the box. To link **system**
> OpenSSL instead (e.g. for a smaller build or a distro-audited libssl), use
> `cargo build --workspace --no-default-features` — that requires
> `libssl-dev`/`openssl-devel` and `pkg-config`.
> On hosts without sudo, see **[No-sudo install (bare images, no
> pkg-config)](#no-sudo-install-bare-images-no-pkg-config)** above — it removes
> the remaining walls with no root at all: the `--no-default-features`
> `fuser`/`pkg-config` one (OpenSSL is already vendored by default). The
> [Source build without sudo](#source-build-without-sudo) variant covers the
> same wall by unpacking the FUSE `.deb`s into `$HOME` (it still needs a
> `pkg-config` binary, which it unpacks too).
> Subsequent builds are incremental and fast (~seconds).
>
> **Verified fresh-install (2026-09-20 dogfood run):** public clone at
> a8a401d on a bare Debian 13 box (nothing preinstalled) — rustup minimal →
> `cargo build --release` RC=0 in 1146s (19m06s) → `--version`, `init`,
> `warm`, `stats` all pass. Warming hilo's own repo: 6.2s cold, 0.13s
> incremental (102/103 parse-cache hits), 968 edges across 97 files. Full
> evidence: `docs/dogfood/2026-09-20-integration.md`.

## Testing

```bash
# Unit tests across all workspace crates (same as: cargo test --workspace)
make test

# S3 backend tests against a live MinIO — needs Docker; the stack is torn down automatically
make test-integration
```

CI runs `cargo fmt --check`, the build, `cargo clippy --workspace -- -D warnings` and
`cargo test --workspace` on every push (see `.github/workflows/ci.yml`).

```bash
# Fast compile-only gate (same as: cargo check --workspace)
make check

# Apply rustfmt (same as: cargo fmt --all)
make fmt

# Lint gate — zero warnings allowed (same as: cargo clippy --workspace -- -D warnings)
make clippy
```

## Known gaps

- **Plugin hooks are not enforced** — `hilo plugin load` validates and
  registers a WASM plugin, but no declared hook ever fires (execution is
  not implemented; see [docs/hilo-plugins.md](docs/hilo-plugins.md))
- **Manifest permission rules are not enforced** — the manifest
  `permissions.rules` engine is parsed but NOT consumed: FUSE enforcement
  uses hardcoded default protections only
  (see [docs/hilo-permissions.md](docs/hilo-permissions.md))

## The Problem

Your AI agent reads files to answer questions about code. "What depends on
this header?" → read 50 files. "Is this function tested?" → grep for
`_test` patterns. "What would break if I change this?" → read the whole
damn repo.

Every file read burns tokens. Context windows fill up. The agent forgets
what it was doing halfway through. And the next time it asks the same
question, it reads the same files again.

## What Hilo Does

Hilo pre-computes a dependency graph and enriches every file with
metadata — **before** the agent asks. The agent queries the graph through
standard tools (`getfattr`, `ls`, `cat`) or an MCP server. Zero file reads
for structural questions.

```
$ hilo init              # Create .vfs/ + install git hooks (see below)
$ hilo graph warm        # Parse AST, build graph (26 languages)
  parsing 100/817 files...
  parsing 817/817 files...
  Discovered 2315 edges across 716 files (26 languages)
  Coverage: 817 files = 716 contribute edges + 42 package facades (__init__.py) + 59 no imports + 0 parse-miss + 0 unreadable + 0 unsupported extension

$ hilo graph impact 'sys:gtest/gtest.h' --max-depth 5
  349 files impacted — 347 C++, 2 headers

$ hilo graph impact 'pkg:github.com/containerd/containerd/v2/core/mount' --max-depth 1
  126 files impacted — 126 Go files (grep-verified against the import set)

$ hilo classify          # Auto-tag every file with role + stability
  1064 files: 423 library, 405 test, 39 entrypoint
```

Symbol queries take two forms. The short `sys:` header form above works
for C/C++ headers, but Go, Java, and TypeScript repositories query the
**full package import path** with the `pkg:` prefix — e.g.
`pkg:github.com/containerd/containerd/v2/core/mount` on containerd.
`sys:gtest/gtest.h` is one example, not the only form; per-language
resolution rules are in [docs/dogfood/diagnostics.md](docs/dogfood/diagnostics.md).

## Performance

Graph queries are near-instant regardless of repo size — `graph stats`,
`related`, `search`, and `untested` answer in **~0.02 s** on a 793-file
corpus (up to 880× faster than the 0.2.x era, which paid a 12–15 s
cache-revalidation tax on every command). `graph impact` runs in ~0.5 s,
`understand` in ~1.5 s. Output is byte-deterministic across runs.

At containerd scale — 1367 project files after the `vendor/` policy
exclusion — the one-time `graph warm` cost **~80 s**, while `stats` and a
one-hop `impact` answered in **~0.03 s–0.1 s** afterwards. Those are two
different phases (graph construction vs query latency), not competing
numbers; the [containerd-scale table](docs/performance.md#real-world-scale-containerd-2026-09-11)
records both, and the [run-3 dogfood report](docs/dogfood/2026-09-11-integration.md)
holds the raw measurements.

Full numbers, methodology, and the cache-coherence design (JSONL truth +
stamped query cache): [docs/performance.md](docs/performance.md).

## Architecture

```
┌──────────────────────────────────────────┐
│  Agent (Claude / Hermes / Codex)         │
│    │  MCP tools  │  getfattr  │  cat     │
├────┼─────────────┼────────────┼──────────┤
│  Hilo                                    │
│  ┌──────────┐  ┌──────────┐  ┌────────┐  │
│  │  FUSE    │  │   MCP    │  │  CLI   │  │
│  │  mount   │  │  server  │  │  shim  │  │
│  └────┬─────┘  └────┬─────┘  └───┬────┘  │
│       │             │            │       │
│  ┌────┴─────────────┴────────────┴─────┐ │
│  │          Metadata Engine            │ │
│  │  xattrs │ JSONL edges │ DuckDB      │ │
│  └────────────────┬────────────────────┘ │
│                   │                      │
│  ┌────────────────┴────────────────────┐ │
│  │      Backend Storage                │ │
│  │  Git repos │ S3 │ local disk        │ │
│  └─────────────────────────────────────┘ │
└──────────────────────────────────────────┘
```

## Features

- **26-language AST parsing** — Go, Python, TypeScript, Rust, JavaScript,
  Java, C, C++, Ruby, C#, Kotlin, PHP, Swift, Elixir, Haskell, Erlang,
  Scala, Zig, Lua, Dart, Clojure, OCaml, R, Julia, Elm, Nim
- **Auto-classification** — detects entrypoints, test files, libraries
  without manual tagging
- **Cross-language impact** — "what C headers does the Python loader
  depend on?" answered in <1s
- **Metadata-first** — xattrs + JSONL inventory. File content is
  never modified
- **Parallel parsing** — rayon-powered, 800+ files in seconds
- **MCP server** — 18 tools (`vfs_graph_impact`, `vfs_graph_related`,
  `vfs_graph_understand`, `vfs_graph_search`, `vfs_graph_audit`, `vfs_resolve_path`, etc.) for direct agent integration
- **FUSE mount** — standard `ls`, `cat`, `getfattr` through kernel
  filesystem
- **Permissions (status caveat)** — the manifest `permissions.rules`
  engine is parsed but NOT consumed: FUSE enforcement uses hardcoded
  default protections only
  ([details](docs/hilo-permissions.md))

## Quickstart

```bash
# Initialize Hilo in any repo.
# This also installs git hooks: `hilo init` appends a marked `### HILO` block
# to .git/hooks/post-commit and .git/hooks/post-merge so metadata follows
# commits and pulls. Existing hook content is preserved — Hilo only appends
# its own delimited block (re-running init rewrites that block in place).
hilo init

# Opt out of hook installation (another tool owns .git/hooks/):
hilo init --no-hooks

# Build the dependency graph
hilo graph warm

# Classify every file
hilo classify

# Query through CLI
hilo graph stats
hilo graph surfaces # Hilo's OWN contract surfaces (self-scope only — refuses on a foreign repo)
hilo graph wiring   # wiring report: per-module surfaces + deltas (GAP-113) + silent-fallback findings (GAP-112)
hilo graph audit    # symbol-level connection + test audit (COV-5) (feat(graph): COV-5 symbol-level connection + test audit)
hilo graph impact <file> --max-depth 3
hilo graph related <file> --relation imports

# Or mount as a filesystem
mkdir /mnt/vfs
# NOTE: hilo mount runs in the FOREGROUND and blocks this terminal until
# unmounted (Ctrl-C to stop). Run it in a separate terminal, with `&`, or
# use `hilo mount /mnt/vfs --daemon` to detach it into a background process.
hilo mount /mnt/vfs
ls /mnt/vfs/
getfattr -n user.vfs.role /mnt/vfs/src/main.rs

# Or serve MCP for agents (requires `hilo init` to have been run in the project first)
hilo serve --mcp
```

The FUSE mount reads `user.vfs.*` attributes from the backing files, so
attributes set before mounting (for example with `hilo meta`) are visible
through `getfattr` on the mounted path. The default mount is read-only:
metadata writes through the mount are refused; set metadata on the backing
path with `hilo meta`; reads through the mount observe the backing file.

For the init-and-graph flow above, commit these source-of-truth paths:

- `.vfs/manifest.yaml`
- `.vfs/graph/edges.jsonl`

Do not commit `.vfs/graph/graph.db` or its sidecars. `hilo init` appends managed
`.gitignore` sections to `<root>/.gitignore` that exclude the full derived-cache
set: a DuckDB wildcard section (`.vfs/graph/graph.db*`) plus the managed entries
(`.vfs/graph/graph.db`, `.vfs/graph/graph.db.wal`, `.vfs/graph/graph.duckdb`,
`.vfs/graph/graph.duckdb.wal`, `.vfs/graph/.last_warm`,
`.vfs/graph/.parse_cache.json`, `.vfs/graph/.symbols_cache.json`,
`.vfs/graph/.last_reconcile`); the
DuckDB cache is derived from the committed inventory and is rebuildable. Other workflows may add source-of-truth files
such as `.vfs/backends/mounts.yaml`; see
[docs/inventory-policy.md](docs/inventory-policy.md) for the full contract.

Cloning a repo that is already Hilo-initialized? The manifest and edge
inventory arrive via git, while the excluded DuckDB cache does not — see
[Fresh clone & rebuild](docs/getting-started.md#clone--rebuild-fresh-clone-of-an-already-initialized-project)
in the getting-started guide for what to run first and what to expect.

### Git hooks installed by `hilo init`

`hilo init` installs two hooks by appending a `### HILO` … `### /HILO` block to
the project's hook files:

| Hook | What the Hilo block does |
|------|--------------------------|
| `.git/hooks/post-commit` | runs `hilo graph warm --changed` so the graph tracks the commit. If the warm discovers new edges, it **appends** them to the tracked `.vfs/graph/edges.jsonl` — that diff is intentional inventory refresh, commit it with your change (see the [inventory policy](docs/inventory-policy.md)) |
| `.git/hooks/post-merge` | after a pull: if the pull changed graph-relevant files (any supported source language, or the tracked `.vfs/manifest.yaml` / `.vfs/graph/edges.jsonl`), runs a full `hilo graph warm` so the graph matches the pulled tree. Docs-only pulls skip the warm. |

Every completed `hilo graph warm` also stamps `.vfs/graph/state.json` with the
git HEAD it saw. `graph warm` compares that record against the current HEAD and
warns (`graph is out of date — ...`) when the graph was built from older source
— the usual cause being a pull, whose file mtimes an incremental `--changed`
warm cannot see through. Full details:
[Staleness detection](#staleness-detection).

Both blocks exit `0` when the `hilo` executable is not on `PATH` — they never
fail a commit, and neither writes anything into `.vfs/` merely because Hilo is
missing. Content outside the markers is never touched. Re-running `hilo init`
retries hook installation (so a previously failed install is recoverable) and
rewrites only the marked block; `hilo init --no-hooks` creates and modifies
nothing in the hooks directory at all.

Before Hilo rewrites an existing hook file it copies the pre-image next to it as
`<hook>.bak-<unix-timestamp>`, so hand-written logic stays recoverable.

`core.hooksPath` is honoured **only when it resolves inside the repository**
(a linked worktree's shared `.git/hooks`, or an in-repo directory such as
`.githooks/`). When it points outside — a host-wide hook directory that every
repository on the machine runs — `hilo init` refuses: it prints a warning naming
the skipped path and writes nothing, because initialising one checkout must
never change hook behaviour for unrelated repositories. Point
`core.hooksPath` inside the repo, unset it, or add the `### HILO` block by hand.

To remove them:

1. Delete the `### HILO` … `### /HILO` block from `.git/hooks/post-commit` and
   `.git/hooks/post-merge`.
2. If a file then contains nothing but a shebang, delete the file.
3. Leave every other line alone — `.git/hooks/` may hold hooks from other
   tools, and Hilo never writes outside its own markers.

Removing the hooks does not remove `.vfs/`: the manifest and graph keep working
through the CLI and the MCP server (you just lose automatic refreshes on commit
and pull).

### Staleness detection

Every completed `hilo graph warm` records the git HEAD it observed in
`.vfs/graph/state.json` (rebuildable runtime state; a missing or corrupt file
heals on the next warm). On every non-`--changed` warm, Hilo compares that
record against the current HEAD:

- **Same HEAD** — the graph is fresh, and warm is **incremental**: ONE `git
  status --porcelain` call classifies every change (added / modified /
  deleted, `untracked-files=all`) and warm re-parses only the dirty set.
  Tracked modifications re-parse outright; adds/untracked and every
  (mtime, size) stat miss are confirmed with a blake3 content hash first,
  so a touch-only change never re-parses. Outside a git repository the
  same hash-confirm fallback runs on its own.
- **HEAD moved** — the graph was built from older source, and warm prints
  `warning: git HEAD moved since the last warm (… -> …)`, then reconciles
  the committed diff (`git diff --name-status` between the built-at sha
  and HEAD) instead of trusting the parse cache — this is the pull case,
  where git status comes back clean while the content moved under the
  graph, and the same file set a full rebuild would enumerate. A full
  warm rebuild happens only when the built-at sha is unreadable.
- **No git repository / git unavailable / no recorded HEAD yet** — freshness
  is undecidable; warm uses the (mtime, size) + blake3 content-confirm
  fallback and never blocks.

See [docs/incremental-warm.md](docs/incremental-warm.md) for the full
incremental contract (re-resolution on file-list changes, prune on
delete, and the delta symbol-index refresh).

This closes the two-machine gap: machine A commits and pushes, machine B pulls
(git preserves file mtimes, so a mtime-based `--changed` warm would skip every
pulled file), and B's next full warm both detects and repairs the drift — with
or without the hooks installed. The post-merge hook uses the same machinery:
it runs a full warm whenever a pull touched graph-relevant files, and the
warm's own staleness pass does the rebuild.


## More commands

Backends and sync: `hilo backend mount|list|sync|setup` is the canonical,
§9-registered surface — `mount` registers the backend in
`.vfs/backends/mounts.yaml`, `list` reads that same file, and `sync` runs
against every registered mount. `hilo workspace mount` mounts the sources
declared in the manifest — the project manifest `hilo init` writes (repos mount
at their `at` path) or a workspace manifest with explicit
`repos`/`backends`/`mounts` — and `hilo workspace sync` syncs one
explicit bucket/prefix directory without requiring a registered mount (both
directions are supported with the same `--push`/`--pull`/`--both` flags as
`hilo backend sync`). Every sync run prints the resolved endpoint and
bucket in its plan header; prefer an explicit `--endpoint` on a mount (or a
sync run) over the `AWS_ENDPOINT_URL` environment variable, which is only
disclosed, never silently consumed. Both accepted manifest schemas — and the
key-by-key mapping between them — are documented in
[docs/workspace.md](docs/workspace.md).

`hilo workspace mount` is a plain union of backing files. It passes through the
backing files' `user.vfs.*` extended attributes, but the default workspace mount
is read-only, so metadata writes through the mount are refused. Set metadata on
the backing repository path with `hilo meta` and read it through the mount after
the change; the workspace mount does not expose a separate workspace-level
`.vfs/` graph.

`hilo workspace mount` does not need `user_allow_other` in `/etc/fuse.conf`:
a single-user mount never asks for `allow_other`, so it works on a stock
Debian/Ubuntu box with no root edit (DF-WARPFS-52, same rule as `hilo mount`
after DF-WARPFS-6). Add `--allow-other` only for a multi-user setup — that
requires `user_allow_other` in `/etc/fuse.conf` (root), and the mount refuses
with the exact line to add if it is missing.

- `hilo backend mount --type <TYPE> --at <AT>` — mount a virtual backend
  (types: `s3`, `gdrive`, `onedrive`, `dropbox`, `external`; the
  `git`/`local` types are not supported and fail with
  `unknown backend type`)

  For self-hosted S3-compatible stores (MinIO, the project's own
  `docker-compose.yml` ships one, or any non-AWS endpoint) pass
  `--endpoint` explicitly and supply credentials through the standard
  AWS environment variables — omitting `--endpoint` on a self-hosted
  store resolves to the DF-WARPFS-65 empty-credential signing path,
  and `hilo backend mount` does not accept `--access-key`/`--secret-key`
  flags:

  ```bash
  AWS_ACCESS_KEY_ID=minioadmin AWS_SECRET_ACCESS_KEY=minioadmin \
    hilo backend mount --type s3 \
      --at /mnt/vfs \
      --endpoint http://127.0.0.1:9000 \
      --bucket my-bucket
  ```

  Prefer `--endpoint` over the `AWS_ENDPOINT_URL` environment variable
  (see §9 and the note at line 589); the env var is only consulted when
  the flag is absent.
- `hilo backend list` — list registered backends (from
  `.vfs/backends/mounts.yaml`)
- `hilo workspace mount [MOUNT_POINT] [--manifest <PATH>] [--allow-other]
  [--daemon]` — mount every repo declared in the manifest (project schema:
  `repos[].at`; workspace schema: `repos[].at` or `mounts:`); a manifest that
  declares nothing to mount exits 0 with an explanation (see
  `docs/workspace.md`). `--allow-other` is opt-in for multi-user access; a
  default mount needs no `user_allow_other` in `/etc/fuse.conf`
- `hilo workspace unmount` — unmount a workspace
- `hilo workspace ephemeral [PATH...]` — list ephemeral (rebuildable /
  redownloadable) files as TSV: `path`, size, and the reason each was
  classified ephemeral (built-in catalog plus the workspace
  `.hiloephemeral` file)
- `hilo workspace wipe --ephemeral [--apply]` — plan a wipe of ephemeral
  files (dry-run by default; `--apply` deletes them and reports freed
  bytes); `--ephemeral` is required — it is the only wipe mode; a file is
  protected only by `user.vfs.ephemeral = false`
- `hilo ignore check <PATH>` — report whether a path is ignored by the
  workspace ignore stack (built-in defaults plus `.hiloignore`) and which
  rule line decided it
- `hilo plugin load` — validate a WASM plugin's header/metadata and persist
  it in `.vfs/plugins/` (execution is NOT IMPLEMENTED — DF-WARPFS-59: no
  declared hook ever fires; see `docs/hilo-plugins.md`)
- `hilo plugin list` — list plugins discovered in `.vfs/plugins/`
- `hilo value report [--window 7d]` — answer "is hilo providing value, or
  chasing damage?" from the project's telemetry ledger
  (`.vfs/graph/telemetry.jsonl`): per-verb weekly rows plus one window
  verdict (`value-positive` / `neutral` / `damage-suspect` / `no-data`)
  with its thresholds in the footer. Pure reader — appends nothing
- `hilo parity record --expected <N> --actual <M> [--verifier grep]
  [--subject src/main.rs] [--json]` — record one external verifier's
  parity check (e.g. a worker's grep-verification of an impact answer) in
  the same ledger; `match` is derived from expected vs actual. Records
  with a >= 80% parity-verified rate push the window verdict to
  value-positive; `--json` echoes the appended record as one JSON line
  (DF-WARPFS-185)

## License

MIT — see [LICENSE](LICENSE).
