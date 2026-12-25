# Development

This guide covers building, running, and testing Pangolin locally. See
[`AGENTS.md`](../AGENTS.md) for contribution requirements.

---

## The make targets

The repository's `Makefile` provides the common build, run, and test
commands. Run `make help` for the full list.

| Target | What it does |
| --- | --- |
| `make build` | Release build of `ngx` + `tun` into `./bin/`, in one cargo invocation |
| `make build-ngx` | Release build of the gateway only |
| `make build-tun` | Release build of the tunnel client only |
| `make build-css` | Minified `assets/app.css` (Tailwind CLI) |
| `make build-ui` | Unminified `assets/app.css` for development |
| `make dev-ui` | Build development CSS in watch mode |
| `make build-dist` | Docker build, exported to `build/output/` |
| `make container-build` | The two runtime images (`pangolin-ngx:local`, `pangolin-tun:local`), assembled from the release binaries |
| `make lint` | Run the CI checks: `fmt-check`, `clippy`, `test`, and `test-js` |
| `make test` | Unit tests (`cargo test --workspace --lib --bins`) |
| `make test-js` | The client-side tests for `assets/app.js` (node) |
| `make test-e2e` | Build the binaries and run the full end-to-end suite |
| `make bench` | Reproducible data-plane load-test baseline (needs `oha` or `wrk`; see [Load testing](#load-testing)) |
| `make cargo-mirror` | Install the crates.io mirror block into the host cargo config |
| `make cargo-mirror-off` | Remove the mirror block from the host Cargo configuration |
| `make start-ngx` / `make start-tun` | Build and run the binary in the foreground |
| `make install-ngx` / `make install-tun` | Install and (re)start the systemd unit (needs sudo) |
| `make purge-ui-cache` | Wipe the host cache of the tailwindcss / esbuild CLIs |

### The dependency chain

The admin UI assets are embedded into the binary by `rust-embed` at
**compile** time, so the CSS has to exist before cargo runs. That is
why the build targets chain through `build-css`:

```
build-css ──┬─> build-ngx ──┬─> start-ngx
            │               └─> install-ngx
            ├─> build
            └─> start-ngx
```

- `make build` depends on `build-css`, so the local binary embeds the
  same minified `assets/app.css` the Docker `builder` stage produces.
- `make start-ngx` depends on `build-css` **and** `build-ngx` — it also
  seeds the dev bot-log fixture and stops a previous foreground
  gateway before it execs the new one.
- `make install-ngx` reaches `build-ngx`, and therefore `build-css`.
- `make build-dist` does **not** depend on `build-css`: the Docker
  `builder` stage runs the same Tailwind command inside the image, so
  the host does not need the CLI to produce a Docker artefact. See
  `build/docker/dist.dockerfile`.

### The mtime of the stylesheet

`rust-embed` snapshots `assets/` at **compile** time, and cargo
tracks the embedded files through the admin crate's dep-info — by
mtime. So `build-css` restores the mtime of `assets/app.css` when
Tailwind produced byte-identical CSS.

Rewriting the file with unchanged content would mark the admin crate
dirty, and every `make start-ngx` would recompile `admin` and relink
`ngx` for nothing — minutes of CPU on a four-core host. The content
is never stale this way; only the timestamp would be.

A stylesheet that really changed is written as usual, with a new
mtime, and `build-ngx` touches `crates/admin/src/assets.rs` so that
cargo re-embeds it. The touch is still needed for the one case cargo
cannot see: an `app.css` that did not exist when the admin crate was
compiled last is not in its dep-info.

### The offline caveat

`build-css` depends on `download-ui-tools`, which fetches the
tailwindcss and esbuild CLIs into a host cache
(`~/.cache/pangolin-ui-tools/`, or `$PANGOLIN_UI_CACHE`). On a host
without network access that download fails, so **`sudo make
install-ngx` cannot complete there**. Build the binary on a networked
host and copy `bin/pangolin-ngx` over instead.

### The UI tool cache

`make download-ui-tools` puts the two CLIs into the tier-1 cache
(`$PANGOLIN_UI_CACHE`, `~/.cache/pangolin-ui-tools` by default) and
links them into `./bin/tailwindcss` and `./bin/esbuild`: one
canonical copy per host and version, one symlink per checkout.

It prefers a tool that is already installed (tier 1a): if a
`tailwindcss` or an `esbuild` is on the `PATH` — a global npm
install, or a copy the operator put in `/usr/local/bin` — the recipe
links that one and skips the download and the cache entirely. Zero
bandwidth, zero disk. To force a fresh download, run
`make purge-ui-cache` and then `make download-ui-tools` again.

The recipe is a single backslash-continued shell block, and **it must
not carry a `#` comment inside that block**. The continued lines reach
the shell as one command — GNU make 3.81 and 4.x hand it the very
same text — and where such a comment ends is up to the shell's
tokenizer: dash, bash and busybox ash end it at the comment's own
newline, while a shell that ends it at the end of the *joined*
command lets the `#` swallow the rest of the block. The download then
becomes a silent no-op — the recipe exits 0 and prints nothing, and
the build fails much later with `bin/tailwindcss: No such file or
directory`. A `#` line without a trailing `\` is no better: it splits
the block into separate shell invocations, and the shell variables the
block shares are lost.

So the comments live *before* the block, where they are make comments
and not part of any command.
`tests/src/download_ui_tools.rs` pins this for the whole Makefile:
the assertion fails on every make version when a `#` creeps back into
a continued block.

### The deploy targets

`make play`, `make play-ngx` and `make play-tun` run Ansible against
the inventory in `deploy/playbooks/hosts`. `make play` is `play-ngx`
plus `play-tun`; `make play-ngx-qa` is the single-host variant of
`play-ngx` (`--limit sh-ali`).

The tun role re-renders `/usr/local/pangolin/tun.yml` on every tun
host from the values in `.env` — one `server` / `token` / `name` for
all of them. An operator who keeps a per-host `tun.yml` on the box
needs a deploy that leaves that file alone:

| `PLAY_TUN_CONFIG` | Effect |
| --- | --- |
| unset / `deploy` | the default: the remote `tun.yml` is re-rendered from `.env` |
| `skip` | the remote `tun.yml` is left exactly as it is; only the binary and the unit are deployed |

Any other value aborts the deploy with `PLAY_TUN_CONFIG must be
'deploy' or 'skip' (got '<value>')` — a typo must not silently
re-upload the config the operator wanted to keep. As everywhere else
in `.env`, the value may be quoted (`"skip"`).

The switch is read by the Makefile, which hands Ansible the boolean
`tun_config_upload` (`-e tun_config_upload=true|false`). It can come
from the shell (`PLAY_TUN_CONFIG=skip make play-tun`) or from `.env`;
a shell variable wins over `.env`.

With `skip`, the role first checks that
`/usr/local/pangolin/tun.yml` exists on the host and fails the play
if it does not: the unit has no `EnvironmentFile`, so a missing file
would leave `pangolin-tun` crash-looping. Run the deploy once in the
default mode to create the file.

The ngx role has no such switch — `make play-ngx` always re-renders
`/usr/local/pangolin/ngx.yml`.

---

## The admin asset pipeline

All admin UI assets live in `assets/` at the repository root and are
snapshotted into the binary by `rust-embed`
(`crates/admin/src/assets.rs`, `#[folder = "../../assets/"]`).

| File | Tracked? | Role |
| --- | --- | --- |
| `assets/tailwindcss.css` | yes | Tailwind CLI input (has `@tailwind` directives) |
| `assets/app.js` | yes | Hand-written JS source, no imports |
| `assets/logo.png` | yes | The KynoCDN mark shown in the sidebar and on the login page |
| `assets/favicon.ico` | yes | The same mark, served at `/favicon.ico` and `/assets/favicon.ico` |
| `assets/app.css` | **no** | Tailwind CLI output. Generated by the Docker `builder` stage (`--minify`) and by `make build-css` on the host. |

- `make build-css` runs `bin/tailwindcss --minify` to produce the same
  `assets/app.css` that the Docker `builder` stage would produce — the
  same command, the same CLI version, the same output. The output is
  gitignored; it is regenerated every time the Makefile target runs —
  but see [the mtime of the stylesheet](#the-mtime-of-the-stylesheet)
  for what "regenerated" means for the build.
- `make build-ui` (and `make dev-ui`) is the **dev convenience**
  target: unminified Tailwind output so the local binary serves
  readable CSS for hand-tuning. It is **not** a substitute for
  `build-css` in `build-ngx` — `build-ngx` always runs the minified
  form.
- Without the `build-css` dependency the binary serves an empty
  stylesheet and the admin UI renders unstyled, even though the code
  compiled fine. That is the trap the chain exists to avoid.
- When adding a new hand-written JS source, prefer keeping it
  import-free so dev can serve the raw file directly. If imports become
  necessary, wire `esbuild` into `dev-ui` (watch mode) so dev keeps
  working without re-running a manual build step.
- The Docker `builder` stage additionally runs esbuild over
  `assets/app.js` in place, so the image ships a minified bundle while
  a local binary ships the tracked source. Both serve a single
  `assets/app.js` — there is no env switch and no separate `.min.js`.

---

## The global allocator

The gateway binary installs **mimalloc** as its global allocator
(`crates/ngx/src/main.rs`), not the system one: the gateway is a
multi-threaded process — the pingora runtime, the host runtime and the
services that run on it — and the system allocator gives every thread
an arena of its own: the arenas contend for their free lists, and each
of them keeps the blocks it has released resident, so the RSS of the
gateway grows with the number of threads instead of with the traffic.

mimalloc is the Rust binding to the vendored mimalloc C library, so it
is published on crates.io and compiles with `cc` — the macOS x64 cross
compile needs no autotools toolchain, which is why the gateway does
not use jemalloc (jemalloc is built with autotools, and its macOS x64
cross compile does not go through).

The dependency carries **no feature**. `secure` compiles the vendored
mimalloc with `MI_SECURE=4`, which protects the *allocator's own
metadata* — the guard pages around the page metadata and the encoded
free-list pointers — and costs about 10 % on every `free`; the
gateway's secrets (the dashboard token, the ACME account key, the TLS
private keys) are allocations that live for the whole life of the
process, so they are never freed and are not covered by it either.
`override` interposes `malloc` process-wide, which the binary's own
`#[global_allocator]` does not need. Turning `secure` on is a
one-line change, but it has to be measured on its own: its cost does
not show up in the diff.

---

## The crates.io mirror

`build/cargo-mirror.toml` is the **single canonical mirror block**.
Two consumers read it:

- the Docker image concatenates it with `build/docker/cargo-config.toml`
  into `/usr/local/cargo/config.toml` (`build/docker/dist.dockerfile`);
- `build/cargo-mirror.sh` injects the same file into the host's
  `${CARGO_HOME:-$HOME/.cargo}/config.toml` — `make cargo-mirror`
  installs the block, `make cargo-mirror-off` removes it.

One file, two consumers, so the host and the image resolve the same
crates from the same source. The two files are complementary, not
duplicates: `build/cargo-mirror.toml` holds the mirror, and
`build/docker/cargo-config.toml` holds the Docker-only settings (the
clang/mold linker and the network tuning).

**The mirror must be configured through cargo's `[source]` tables.**
`replace-with` under `[registries.crates-io]` is *ignored* by the
resolver — silently, with no warning — so every build resolves against
the real crates.io. That is exactly what happened here until issue
#126: the mirror had been configured in the `[registries]` form and was
therefore never in effect. The `[registries]` tables are for
*additional* registries (publish targets, tokens); source replacement
is `[source.crates-io] replace-with` plus `[source.<name>] registry`.

`build/cargo-mirror.toml` therefore contains **only** `[source.*]`
tables. That is what makes it safe to inject into a host config the
user also edits by hand: the block cannot collide with the host's own
`[net]` / `[url.*]` tables, and TOML forbids defining the same table
twice — a duplicate would make cargo fail to parse the whole file and
break every cargo command on the machine. For the same reason the
installer refuses to touch a host config that already defines a
`[source.*]` table it does not manage.

The managed block is delimited by `# >>> pangolin cargo mirror >>>`
and `# <<< pangolin cargo mirror <<<` marker lines and is **appended
at the end** of the host config. The end, not the beginning: TOML binds
a table-less key to the most recent table header, so a block in front
of the host's own tables would swallow the host's root-level keys
(`credential-provider` and friends) and silently drop them. Appending
keeps every host key where it was, and makes removing the block the
exact inverse — the host config comes back byte-for-byte, including
whether it ended with a newline. Installing twice leaves exactly one
block.

The installer refuses to touch a host config whose markers are
malformed (an end marker without a start marker, a start marker
without an end marker, or content after the block): a half-understood
block means the file's real content is unknown, and guessing it would
delete the user's cargo config.

Switching the default mirror is a one-line edit of `replace-with` in
`build/cargo-mirror.toml`; `rsproxy`, `sjtu`, `ustc` and `tuna` are
all defined there.

---

## The Docker build context is an allow-list, not a deny-list

`build/docker/dist.dockerfile` copies the *whole* repo into the
`builder` stage (`COPY . .`), so everything not filtered by
`.dockerignore` is uploaded on every build and baked into a layer.

**The rule: exclude only what is 100 % certain the build never reads,
and that either churns a lot or is per-machine state.** Source-level
files are never excluded — not even ones that look like junk. A
template askama embeds, a YAML `include_str!` reads, a SQL migration
`include_str!` embeds, a fixture a test `include_bytes!`s: if it goes
missing the build breaks, or worse, produces a subtly wrong binary. A
few KB of context is cheap insurance against a silent break.

The build needs exactly this much:

| Path | Needed by |
| --- | --- |
| `Cargo.toml`, `Cargo.lock` | cargo (every workspace member's manifest must parse, including `tests`) |
| `crates/` | the workspace crates; `crates/admin/templates/` is also Tailwind's content glob |
| `tests/` | workspace member `tests` |
| `assets/tailwindcss.css`, `assets/app.js` | `rust-embed` snapshot (`#[folder = "../../assets/"]`) |
| `tailwind.config.js` | Tailwind CLI — **without it the build still succeeds but the admin UI ships unstyled**, because Tailwind scans no content globs |
| `build/cargo-mirror.toml` | the shared crates.io mirror block — concatenated into `/usr/local/cargo/config.toml` and injected into the host cargo config by `build/cargo-mirror.sh` |
| `build/docker/cargo-config.toml` | Docker-only cargo settings (mold linker, network tuning) |

The `Makefile`, `ngx.yml`, `tun.yml` and `rustfmt.toml` ride along too,
although nothing in the image reads them — they are tiny, low-churn,
"normal code", and keeping them means the container's view of the repo
matches a developer's checkout. Everything *else* outside the table is
host-side tooling, runtime state, or a local secret — `.env` alone holds
`NGX_ADMIN__PASSWORD` and `TUN_TOKEN`. `.codegraph/` alone was ~15 MB
of sqlite, ~85 % of the context.

Two Docker-specific traps, both of which have bitten this repo:

- **`.dockerignore` is not gitignore.** A pattern without a slash matches
  the repo ROOT only, not every level. `*.md` does not exclude
  `tests/CHECKLIST.md`; `certs/` does not exclude
  `crates/admin/src/routes/certs/` (which is *source*, not a certificate
  dump). Use an explicit `**/` prefix when you mean every level.
- **A missing input can fail silently.** The tailwind case above
  compiles fine and produces a broken binary, so "the build passed" is
  not proof that the context was complete.

Hidden files are excluded as one class — `**/.*` — rather than a list of
names, so a dot-tool nobody has installed yet cannot slip through. If
the build ever *does* need a dotfile, re-include it explicitly rather
than weakening the rule.

When you change `.dockerignore`, verify it by hand with the same probe
the build uses — no tooling needed:

```bash
printf 'FROM scratch\nCOPY . /ctx\n' > /tmp/probe.dockerfile
docker build --no-cache -q -f /tmp/probe.dockerfile -t ctxprobe . >/dev/null
docker create --name ctxprobe-ctr ctxprobe true >/dev/null
docker export ctxprobe-ctr | tar -tf - | sed -n 's|^ctx/||p' | grep -v '/$' \
    | LC_ALL=C sort
```

That listing is exactly what Docker uploads. Check it against the
allow-list above: the top-level entries must match, every row of the
table must be present, and nothing hidden, generated, or secret may
appear. Then re-run `make build-dist` — the builder stage is the real
end-to-end check.

---

## The runtime images

Every release publishes two container images to GitHub Container
Registry: `ghcr.io/kynocdn/pangolin-ngx` (the gateway) and
`ghcr.io/kynocdn/pangolin-tun` (the tunnel client). Their definition
is `packaging/container/runtime.dockerfile`, and the release workflow
builds and pushes them.

```bash
docker pull ghcr.io/kynocdn/pangolin-ngx:v0.3.0
```

Two things are worth knowing before you touch either:

- **The image is assembled, not compiled.** The binary in the image
  is the release binary — the same bytes the GitHub Release assets
  carry. The pipeline in `build/docker/dist.dockerfile` compiles
  instead, but with rustc 1.98.1 (the release uses Rust 1.96, the
  version CI tests) and on a base image with a different glibc
  floor; a release that compiled here would publish "another
  binary", for another 26 minutes.
- **The build context is a staging directory, not the repository
  root.** `packaging/container/stage.sh` assembles the four files the
  image needs — the two binaries and the two **packaged**
  configuration templates — into `build/container/`, and that
  directory is the context. `.dockerignore` therefore does not apply
  to this build and does not have to change; the allow-list rule
  above governs the other pipeline, whose context *is* the repository
  root.

The configuration templates in the image are the **packaged** ones
(`packaging/config/*.yml`), not the development ones the release
archive carries: the packaged templates name the absolute paths and
the privileged ports the packaged service runs with.

### Building them locally

```bash
make container-build
```

The target assembles the staging context out of `build/output/` (the
binaries `make build-dist` exports) and builds `pangolin-ngx:local`
and `pangolin-tun:local`. Point it at another set of binaries to skip
the long Docker build:

```bash
make build && make container-build CONTAINER_BIN_DIR=./bin
```

The staging script is POSIX `sh`, like `install.sh` and the packaging
scripts, and `sh -n packaging/container/stage.sh` has to pass.

---

## The BuildKit cache mounts

Three cache locations carry the build's expensive state between runs:

| Cache location | Holds |
| --- | --- |
| `/usr/local/cargo/registry` | the downloaded crate sources and the registry index |
| `/pangolin/target` | the cargo target dir — the bulk of the compilation reuse |
| `/root/.cache/sccache` | the sccache compiler cache |

The Dockerfile mounts the cargo registry and its index **separately**
(`/usr/local/cargo/registry` and `/usr/local/cargo/registry/index`), so
it declares four `--mount=type=cache` targets for the three locations
above. `tests/src/cargo_mirror.rs` pins that list against the
Dockerfile.

They survive across `docker build` runs on the same machine, and they
are **cleared by `docker builder prune`** — which also empties the
builder's cargo cache mount, so the next build re-downloads and
recompiles everything. Editing either cargo config file
(`build/cargo-mirror.toml` or `build/docker/cargo-config.toml`)
invalidates the `COPY` layer that assembles
`/usr/local/cargo/config.toml`, so the two `cargo install` steps
(`cargo-chef`, `sccache`) re-run once.

---

## Host-side sccache (optional)

The Docker release build compiles inside the image with its own
sccache (see `build/docker/dist.dockerfile`). Host-side builds get no
compiler cache unless you set one up yourself:

```bash
cargo install sccache
# then, in ~/.cargo/config.toml (NOT in this repository):
#   [build]
#   rustc-wrapper = "sccache"
```

The wrapper is configured in the user's own `~/.cargo/config.toml`
because cargo fails the build when the wrapper binary is missing, which
would break every developer who has not installed sccache. The
repository also excludes `.cargo/` from the Docker build context
(`.dockerignore`), so a repository-level file would not reach the image
anyway.

Host and image caches never interoperate: sccache's cache key embeds
the compiler version, the host builds with rustc 1.96.0 and the image
with 1.98.1, so entries written by one side are never hits on the
other.

---

## The CI job graph

The pull-request workflow has one gate and three jobs that consume
what it produces: every test exactly once, and the expensive phases
behind the gate.

```
lint-build ─┬─ packaging    needs: [lint-build]
            ├─ smoke-cross  needs: [lint-build]
            └─ e2e          needs: [lint-build]
```

| Job | Check name | Runs | Test tier |
| --- | --- | --- | --- |
| `lint-build` | Lint + tests + build (gate + release compile) | `make lint`, then `cargo test -p pangolin-core --test allocations` and `cargo test -p ngx --test allocations --test cert_link`, then `make build` | unit tier, hermetic tier, client-side tier, integration-target tier |
| `packaging` | Packaging (apt + rpm) | the gate's artifact | — |
| `smoke-cross` | Compile smoke (`<slug>`) | `cargo build` on all four entries, `cargo test -p tun` on the `windows-amd64` one | the tun's unit tests on Windows |
| `e2e` | E2E tests (Pebble) | the gate's artifact, then `cargo test -p pangolin-integration-tests --features integration --lib` and `cargo test -p ngx --features integration --test acme` | e2e tier, hermetic tier, ACME tier |

The `lint-build` gate carries the three phases in the order the pull
request needs them: the lint phase (`make lint`), the integration-test
phase and the release compile (`make build`). A lint or an
integration-test failure stops the release compile, so a red pull
request never pays for it and never uploads an artifact. The three
phases share one checkout, one toolchain install and one cargo cache,
so the release compile starts from the tree the lint phase warmed
instead of a cold `target/`.

A pull request that fails the gate costs the gate and nothing else:
the other three jobs never start, so a red pull request spends no
runner-minutes on the macOS/Windows compile smoke, on the e2e suite or
on the Windows unit tests.

Every Linux job runs on `ubuntu-22.04`: the release compile records
the glibc floor of the image it ran on (2.35), and the packages
install that binary on `debian:12` (2.36) and `rockylinux:9` (2.34).
One image also means one cargo cache family — the keys name the image
literally, because `runner.runs-on` is not a property of the runner
context and evaluates to the empty string.

The gate names the integration-test targets under
`crates/<crate>/tests/` explicitly — every one of them except the
ACME tier, which needs the Pebble service and stays in the e2e job —
and `tests/src/ci_jobs.rs` pins that: a target no command names
would never run, and a target two commands name would run twice. The
hermetic tier runs twice — in the gate and in the e2e job — because it
shares a lib target with the e2e tier and cargo cannot select the
modules behind a feature.

---

## The four test tiers

Every nontrivial code change needs a regression test that fails before
the change and passes afterward. Choose the narrowest tier that covers
the behavior:

| Tier | Where it lives | What it needs | Where it runs in CI |
| --- | --- | --- | --- |
| Unit test | `#[cfg(test)] mod tests;` in the module under test, with the tests in a sibling `tests.rs` (see [Where a unit test lives](#where-a-unit-test-lives)) | nothing — pure-logic functions, parsers, helpers, the shared `pangolin_core::is_streaming_request`-style heuristics | the `lint-build` gate; the tun's unit tests also run in the `smoke-cross` matrix, on Windows |
| Integration test | `tests/src/<topic>.rs` | in-process only — the `harness.rs` helpers (`init_pangolin_db`, `seed_site`, …) without spawning the binary | the `lint-build` gate for the modules that need no feature, the `e2e` job for the ones behind `integration` |
| E2E test | `real_e2e_*` in `tests/src/` | the real `pangolin-ngx` / `pangolin-tun` binaries, real TCP, real ACME, real filesystem, real signal | the `e2e` job |
| Client-side test | `tests/js/*.test.js` | node — the admin UI has no browser automation, so the test drives `assets/app.js` itself in a `vm` context with a DOM stub | the `lint-build` gate |

- The e2e tier is gated behind `--features integration`, so
  day-to-day `cargo test --lib` skips it.
- The client-side tier runs under node's built-in test runner — no
  dependencies, no `package.json`. `make test-js` skips it when node is
  missing, so a machine without node can still run `make lint`; CI
  installs node, so the tests are enforced there.
- The integration-test targets under `crates/<crate>/tests/` are a
  fifth kind: they run in the `lint-build` gate, which names every
  one of them. See [The CI job graph](#the-ci-job-graph).

### Where a unit test lives

A unit test is **not** inline. The module under test declares

```rust
#[cfg(test)]
mod tests;
```

and the tests live in a `tests.rs` of their own:

| The module under test | Its test file |
| --- | --- |
| `crates/<crate>/src/foo.rs` | `crates/<crate>/src/foo/tests.rs` |
| `crates/<crate>/src/foo/mod.rs` | `crates/<crate>/src/foo/tests.rs` |
| `crates/<crate>/src/main.rs` | `crates/<crate>/src/tests.rs` |

The module path does not change: a test in `src/foo/tests.rs` is still
`foo::tests::<name>`, so the names `cargo test` reports are the same
whether the tests are inline or in their own file. A test-only module
that has to keep its own path declares it with `#[path]`, next to the
`#[cfg(test)]` that keeps it out of the production build:

```rust
#[cfg(test)]
#[path = "tests/quality.rs"]
mod quality;
```

The admin catalog has two such modules today — `i18n::quality` and
`i18n::gate`, both under `crates/admin/src/i18n/tests/`. The `#[cfg(test)]`
is not optional: without it the gates are compiled into the release build
*and* the file comes back into CodeQL's scanned set.

The reason for the split is the scanner: CodeQL excludes whole files,
not the `#[cfg(test)]` blocks inside them, so an inline test is scanned
as if it were production code. Keeping the tests in their own files
puts them behind the workflow's `paths-ignore` patterns (`**/tests.rs`,
`**/tests/**`) and leaves the alerts on the paths an operator runs.

A test-only helper — a method on a production type, or a function only
the tests call — belongs in the same `tests.rs`, as an `impl` block of
its own. It is then compiled only in the test build. An inherent `impl`
written in `foo::tests` is private to `foo::tests` and its descendants,
so another module's tests reach it only when the method is `pub(crate)`
(or `pub(super)`) — the same treatment the test-only helper *modules*
get, e.g. `pub(crate) mod tests;` in `crates/ngx/src/runtime.rs`.

Name tests for the behavior they protect, such as
`real_e2e_direct_sse_streams_through`. Include a bug fix and its regression
test in the same PR, and explain what failed and how the test detects it.

If you cannot test a fix—for example, because CI cannot reproduce a
kernel-specific condition—explain the limitation in the PR description.

---

## Running the narrowest test

`make test-e2e` builds release binaries and runs the **entire**
integration suite (~3-5 min cold, ~40s warm). Reserve it for:

- before opening a PR;
- after touching `proxy.rs`, `tunnel.rs`, `tls.rs`, or anything in
  `crates/admin` that touches routing/auth;
- when you've made multiple unrelated changes.

For day-to-day iteration on a single feature, run only the test(s) that
exercise it:

```bash
# Unit tests in the crate you changed — fastest feedback (<1s):
cargo test -p ngx --lib

# A single test file under crates/ngx/tests/:
cargo test --features integration -p ngx acme::tests::acme_issue_ecdsa_single_domain

# A single e2e test under tests/src/real_e2e.rs:
cargo test --features integration -p pangolin-integration-tests real_e2e_acme_http01

# Run by substring (matches the test fn name):
cargo test --features integration -p pangolin-integration-tests real_e2e_tunnel
```

`--features integration` is required for everything that talks to a
binary or to Pebble. Without it, those tests are filtered out
(quietly — no error).

When you change only one crate, scope clippy to that crate:

```bash
cargo clippy -p ngx --all-targets -- -D warnings
```

This is ~10× faster than `clippy --workspace --all-targets` and catches
the same issues for your code.

---

## Load testing

`make bench` runs a reproducible local load-test baseline for the data
plane: eight fixed scenarios against a temporary backend, gateway and
tun. The output is a copy-pasteable table for performance pull requests.

### Dependencies

`oha` (preferred) or `wrk` must be on `PATH`; the script uses `oha`
when both are installed and reports which one it used. The host also
needs `python3` (standard library only), `openssl`, `git`, `make` and
`ps`. A missing tool fails the run before any local process starts.
Install `oha` with `cargo install oha` (or your package manager, for
example `pacman -S oha` / `brew install oha`); the script uses
`--output-format json` when the installed version offers it and falls
back to the older `--json` flag otherwise. `wrk` is available from most
distribution repositories (`apt-get install wrk`).

### Running it

From the repository root:

```bash
make bench
```

`make bench` depends on `make build`. Running the script directly
(`sh scripts/bench.sh`) builds the release binaries with `make build`
when `bin/pangolin-ngx` or `bin/pangolin-tun` is missing, so a clean
clone works through either entry point.

The defaults are 50 concurrent connections and a 10-second duration per
scenario. Override them, and the tun transport (default `quic`), with
environment variables:

```bash
CONCURRENCY=100 DURATION=30s make bench
BENCH_TUN_TRANSPORT=tcp sh scripts/bench.sh
```

`CONCURRENCY` must be a positive integer; `DURATION` must be a positive
integer number of seconds with the `s` suffix (for example `10s`).
`BENCH_TUN_TRANSPORT` is `quic`, `tcp` or `auto`. Invalid values fail
before any process is started. The default `quic` avoids a silent
fallback to TCP when UDP is blocked, which would let the baseline drift.

The script prints `commit`, the benchmark tool, concurrency, duration,
tun transport, and one row per scenario:

| Column | Meaning |
| --- | --- |
| `Scenario` | `direct-http`, `tun-backend`, `cache-hit`, `cache-hit-big`, `cache-revalidate`, `tls-new-connection`, `rl-off` or `rl-on` |
| `RPS` | Completed requests per second |
| `p50(ms)` / `p99(ms)` | Median / 99th-percentile latency in milliseconds |
| `Gateway CPU (%)` | Cumulative CPU time of the gateway supervisor and its generation process during the scenario, divided by wall-clock duration, times 100 |

`100 %` means one logical core is fully busy; a multi-threaded gateway
can exceed `100 %`. Process logs and failure diagnostics go to stderr;
stdout carries only the summary. On a readiness timeout or a scenario
failure the script prints the tail of the relevant logs and exits
non-zero.

The eight scenarios are:

- `direct-http` — `http://127.0.0.1:<http_port>/plain` with `Host: direct.bench.test`;
- `tun-backend` — the same request with `Host: tun.bench.test`, routed through the tun to the backend;
- `cache-hit` — `/asset.css` with `Host: cache.bench.test`, warmed before timing;
- `cache-hit-big` — `/asset-big.css` with `Host: cache.bench.test`, a 1 MiB asset warmed before timing: the same hit on a body big enough for the copy of it to show;
- `cache-revalidate` — `/revalidate.css` with `Host: cache.bench.test`, an asset the origin answers with `Cache-Control: no-cache`: it is stored, but it is stale from the moment it lands, so every read of it revalidates the entry with a conditional request;
- `tls-new-connection` — `https://localhost:<https_port>/plain` with `Host: localhost`, opening a new TLS connection per request to measure the SNI callback path;
- `rl-off` — the same request as `direct-http` with `Host: rl-off.bench.test`, on a site **without** a rate-limit policy: the limiter's fast path, which takes no lock at all;
- `rl-on` — the same request with `Host: rl-on.bench.test`, on a site whose limits are **enabled**: the limiter's counting path. The request limit is set so high that the run cannot reach it — the scenario measures the counting path, never the rejection path.

### Isolation and cleanup

Every run creates a temporary directory with `mktemp -d`. The backend
configuration/port, gateway and tun configuration, SQLite database,
certificates, edge cache, state files and logs live there; the gateway
runs with that directory as its working directory, so the repository's
`ngx.yml` and `pangolin.db` are never touched. All listeners bind
`127.0.0.1` on dynamically allocated ports, and the TLS test uses a
self-signed certificate with `DNS:localhost` and the URL `https://localhost`
for the correct SNI — no root, `sudo` or `/etc/hosts` edit is needed.
Inherited `NGX_*` / `TUN_*` environment overrides (including values
`make bench` exports from `.env`) are cleared first, so the temporary
configurations stay authoritative. On normal exit, failure, Ctrl-C or
`SIGTERM`, a trap stops the backend, `pangolin-tun`, the gateway
supervisor and its generation child, then deletes the temporary
directory.

### Reading the numbers

These are local loopback measurements, not a replacement for a
production-like lab. Results move with CPU frequency scaling, noisy
neighbours, container CPU quotas, kernel version, and which core the
load generator and gateway land on. Compare numbers from the same
machine and the same configuration, and keep the load generator and
gateway on separate cores where possible — on Linux, pin them with
`taskset`, for example run the whole benchmark on a reserved set:

```bash
taskset -c 2-7 make bench
```

For a stricter split, pin a manually started gateway to one set and the
load generator to another (`taskset -c 0-3 ./bin/pangolin-ngx ...` and
`taskset -c 4-7 oha ...`). Run the baseline several times and compare
the median rather than a single noisy run.

---

## Pebble

Pebble is the local ACME test server.

### The always-valid mode

```bash
podman run --rm -d --name pebble \
  -p 14000:14000 -p 15000:15000 \
  -e PEBBLE_VA_NOSLEEP=1 -e PEBBLE_VA_ALWAYS_VALID=1 \
  -e PEBBLE_WFE_NONCEREJECT=0 \
  ghcr.io/letsencrypt/pebble:latest
```

`PEBBLE_VA_ALWAYS_VALID=1` makes Pebble accept every challenge without
actually performing the HTTP fetch. That mode is fine for *client-side*
ACME tests (cert issuance, blob write, account persistence). It is
**not** a regression check for the *server-side* handler — that's what
the `real_e2e_acme_http01_*` tests are for.

### The strict mode

Strict-mode Pebble (`PEBBLE_VA_ALWAYS_VALID=0`) hardcodes port 80 for
HTTP-01 and cannot run in CI. The corresponding e2e test is
`#[ignore]`'d; run it locally with:

```bash
sudo echo "127.0.0.1 localhost.test" >> /etc/hosts
podman run --rm -d --name pebble \
  -p 80:80 -p 14000:14000 -p 5001:5001 \
  -e PEBBLE_VA_NOSLEEP=1 \
  -e PEBBLE_VA_ALWAYS_VALID=0 \
  -e PEBBLE_WFE_OVERRIDE_DNS=127.0.0.1 \
  -e PEBBLE_WFE_NONCEREJECT=0 \
  ghcr.io/letsencrypt/pebble:latest
cargo test --features integration -p pangolin-integration-tests \
    real_e2e_acme_http01_full_pebble_flow -- --ignored --nocapture
```

### `PEBBLE_WFE_NONCEREJECT=0` is mandatory, not optional

**Pebble rejects 5 % of otherwise-valid anti-replay nonces by default**
(`defaultNonceReject = 5` in `wfe/wfe.go`). It is a deliberate fault
injector: it exists so ACME *clients* can be tested against a hostile
server. Every rejected request comes back as
`urn:ietf:params:acme:error:badNonce` — "JWS has an invalid anti-replay
nonce".

`instant-acme` retries a `badNonce` three times (each retry picks up
the fresh `Replay-Nonce` that Pebble attaches to the error response),
so the residual failure rate is `(5 %)³ ≈ 1 in 8000` **per ACME
request**. A CI run makes ~30 such requests, which is roughly a
**1-in-250 chance of a red build** — and it lands on a random one of
the ACME tests (`acme_issue_multi_san_blob_copy`,
`acme_issue_rsa_variant_filename`,
`acme_account_persistence_across_restart`, …).

Set `PEBBLE_WFE_NONCEREJECT=0` on the Pebble container — the CI
service does this in `.github/workflows/ci.yml`, and any local Pebble
you start for `crates/ngx/tests/acme.rs` must do the same. With the
injector off, the ACME tests are deterministic; with it on, expect a
handful of failures per hundred runs and do **not** chase them as
regressions in the ACME code.

To reproduce the flake deliberately:

```bash
# 30 % rejection → most runs fail with badNonce
docker run --rm -d --name pebble -p 14000:14000 -p 15000:15000 \
  -e PEBBLE_VA_NOSLEEP=1 -e PEBBLE_VA_ALWAYS_VALID=1 \
  -e PEBBLE_WFE_NONCEREJECT=30 \
  ghcr.io/letsencrypt/pebble:latest
```
