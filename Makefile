# Pangolin Makefile
# Local development + Docker build + Ansible deploy

CARGO := cargo
RUSTUP := rustup
TOOLCHAIN := 1.96

APP_NAME := pangolin

# ── .env auto-loading ────────────────────────────────────────────────────
# `.env` is git-ignored; `.env.example` is the tracked template.
# `.env` is **optional** — the targets that read it work without it:
# when the file is missing, `ENV_LOAD` is empty and the binary boots
# with its compiled-in defaults. Copy `.env` only when you actually
# want to override a value.
#
# `make start-ngx` does **not** read `.env`: the development gateway
# runs with the repository's own `ngx.yml` (ports 8000 / 8443, the dev
# log level). A `.env` written for a deployment carries the production
# values (`NGX_ADDR__HTTP=0.0.0.0:80`), and sourcing it made a
# non-root development run fail to bind a privileged port.
#
# Two layers of integration:
#
#   (a) `include $(ENV_FILE)` — make itself parses the file, so
#       `$(ngx_admin_password)` works in any recipe line below.
#       This is for *make-level* expansion only (currently unused
#       in recipes, but keeps `.env` discoverable from `make -p`).
#
#   (b) `ENV_LOAD` — when prepended to a recipe (`$(ENV_LOAD) ./bin/...`),
#       sources the env file in a subshell so every var reaches the
#       subprocess. Ansible picks them up automatically (host facts
#       from env), and the Rust binaries pick them up via their
#       existing `NGX_*` / `TUN_*` env-override layer (see the mapping
#       table in `.env.example`).
#
# At the *make* level an already-exported shell var wins over `.env`
# (make's `include` semantics: existing env-vars override vars set in
# the file) — `PLAY_TUN_CONFIG` relies on that, and the Makefile
# restores it by hand after the include. In a recipe that sources
# `.env`, the file's value is what the subprocess sees.
ENV_FILE := .env
ifeq ($(wildcard $(ENV_FILE)),)
# No local `.env` — recipes prepend an empty `$(ENV_LOAD)` and the
# binary uses its compiled-in defaults. No fallback to `.env.example`:
# that file is a template the operator is expected to inspect and
# curate, not a silent source of prod-bound defaults.
ENV_LOAD :=
ENV_FROM_EXAMPLE :=
else
# `$(CURDIR)/$(ENV_FILE)` (not bare `$(ENV_FILE)`) so POSIX `.` resolves
# it as a path instead of searching `$PATH` — otherwise
# `/bin/sh: .env: No such file or directory` even when the file is right
# there. `$(CURDIR)` (not `./`) so the source still works after a
# recipe's `cd ./deploy/playbooks` (or any other cwd change).
ENV_LOAD := set -a; . $(CURDIR)/$(ENV_FILE); set +a;
# `PLAY_TUN_CONFIG` follows the rule this file's header states for
# every var — an already-exported shell var wins over `.env`. GNU make
# resolves it the other way round (a makefile assignment beats the
# environment), so the environment's value is captured here, before the
# include below shadows it, and restored after it. Without the restore
# a `PLAY_TUN_CONFIG=skip make play-tun` would be silently ignored on
# a host whose `.env` mentions the var — and the deploy would
# overwrite the very config the operator wanted to keep.
PLAY_TUN_CONFIG_ORIGIN := $(origin PLAY_TUN_CONFIG)
PLAY_TUN_CONFIG_ENV := $(PLAY_TUN_CONFIG)
include $(ENV_FILE)
ifeq ($(PLAY_TUN_CONFIG_ORIGIN),environment)
PLAY_TUN_CONFIG := $(PLAY_TUN_CONFIG_ENV)
endif
export
# The two capture variables are bookkeeping, not settings: keep them
# out of the recipes' environment, which is what the playbooks
# bridge with `lookup('env', …)`.
unexport PLAY_TUN_CONFIG_ORIGIN PLAY_TUN_CONFIG_ENV
endif

# Soft notice when `.env` is missing. Non-fatal — `make start-ngx`
# continues with the binary's compiled-in defaults. Operators who
# want to override a value copy `.env.example` to `.env` and edit.
warn-env-fallback:
	@if [ ! -f $(ENV_FILE) ]; then \
		echo "  ℹ no .env found; using binary defaults (cp .env.example .env to override)" >&2; \
	fi

.PHONY: help setup build build-ngx build-tun build-dist build-debug build-css build-ui dev-ui download-ui-tools purge-ui-cache warn-env-fallback clean lint test test-js test-e2e fmt fmt-check clippy ci ci-full dist container-build init-data start-ngx start-tun stop-local-ngx install-ngx install-tun install-service stop stop-ngx stop-tun status-ngx status-tun env-show env-load play play-ngx play-tun play-ngx-qa cargo-mirror cargo-mirror-off bench

help:
	@echo "=== Config ==="
	@echo "  make env-show      # Print vars loaded from .env (or show .env.example template if .env missing)"
	@echo ""
	@echo "=== Build ==="
	@echo "  make build         # Local build ngx + tun (release; unstyled UI unless build-ui run)"
	@echo "  make build-ngx     # Local build ngx only"
	@echo "  make build-tun     # Local build tun only"
	@echo "  make build-css     # Minify assets/tailwindcss.css → assets/app.css"
	@echo "  make build-ui      # Opt-in: unminified admin CSS (dev watch input)"
	@echo "  make dev-ui        # Opt-in: watch templates + assets, rebuild UI on save"
	@echo "  make build-dist    # Docker build (UI minified in-container), export to build/output/"
	@echo "  make dist          # Same as build-dist"
	@echo "  make container-build # Runtime images (pangolin-ngx:local, pangolin-tun:local) from the release binaries"
	@echo "  make purge-ui-cache # Wipe the system UI-tools cache (re-download on next build-ui)"
	@echo ""
	@echo "=== Cargo ==="
	@echo "  make cargo-mirror      # Route crates.io through the shared mirror (host cargo config)"
	@echo "  make cargo-mirror-off  # Remove the mirror block from the host cargo config"
	@echo ""
	@echo "=== Local Run ==="
	@echo "  make init-data     # Write 7 days of bot JSONL under ./logs/bots (History / Stats)"
	@echo "  make bench         # Reproducible data-plane load-test baseline (needs oha or wrk)"
	@echo "  make start-ngx     # build-css, build ngx, fixture logs, stop previous, run"
	@echo "  make start-tun     # Build + run ./bin/pangolin-tun (foreground, no sudo)"
	@echo "  make install-ngx   # Install + start ngx as systemd service (sudo)"
	@echo "  make install-tun   # Install + start tun as systemd service (sudo)"
	@echo "  make stop          # Stop dev-mode processes holding pangolin ports (lsof, SIGTERM→SIGKILL)"
	@echo "  make stop-ngx      # Stop ngx systemd service"
	@echo "  make stop-tun      # Stop tun systemd service"
	@echo "  make status-ngx    # Check ngx systemd status"
	@echo "  make status-tun    # Check tun systemd status"
	@echo ""
	@echo "=== Deploy ==="
	@echo "  make play          # Deploy ngx + tun"
	@echo "  make play-ngx      # Deploy ngx to [ngx] hosts"
	@echo "  make play-ngx-qa   # Deploy ngx to the QA host only (sh-ali)"
	@echo "  make play-tun      # Deploy tun to [tun] hosts (PLAY_TUN_CONFIG=skip keeps the remote tun.yml)"
	@echo ""
	@echo "=== Development ==="
	@echo "  make setup         # Install Rust $(TOOLCHAIN)"
	@echo "  make fmt           # Format code"
	@echo "  make fmt-check     # Check formatting"
	@echo "  make clippy        # Lint"
	@echo "  make test          # Unit tests"
	@echo "  make test-js       # Client-side tests for assets/app.js (node)"
	@echo "  make test-e2e      # E2E tests (Pebble ACME)"
	@echo "  make lint          # fmt + clippy + test"
	@echo "  make ci            # full local CI"

# ── Build ──────────────────────────────────────────────────────────────────

setup:
	$(RUSTUP) toolchain install $(TOOLCHAIN) --profile minimal --component rustfmt --component clippy

OUT_DIR ?= ./bin
# Respect $CARGO_TARGET_DIR (cargo itself defaults to ./target when
# unset) so CI builds that relocate the target dir still produce
# binaries that the `mv` steps below can find.
CARGO_TARGET_DIR ?= ./target

# Admin UI asset pipeline — single source of truth at the repo root.
# Tracked inputs (`tailwindcss.css`, `app.js`) live in `$(ASSETS_DIR)`;
# generated `app.css` is gitignored. Only Tailwind runs on the host
# (dev, unminified); esbuild only runs inside the Docker `builder` stage
# where it overwrites `app.js` in-place with the minified bundle. The
# binary therefore always serves the single file `app.js` — no env
# switch, no separate `.min.js`.
ASSETS_DIR        := ./assets
TAILWIND_INPUT    := $(ASSETS_DIR)/tailwindcss.css
TAILWIND_OUTPUT   := $(ASSETS_DIR)/app.css

# Output binary basenames (built from cargo crates `ngx` and `tun`).
# Single source of truth so `clean` doesn't silently rot when a new
# binary is added — append to this list and the cargo `-p` flags below.
BINS := pangolin-ngx pangolin-tun

# Shared curl flags for the two UI tool downloads: fail on HTTP error
# (-f), follow redirects (-L, GitHub release URL → release-assets
# host), show a progress bar (--progress-bar), and resume from any
# existing partial file (-C -).
CURL_FLAGS := -fL --progress-bar -C -

# ── UI tool cache (3-tier pattern, mirrors xun-web) ──────────────────────────
#
# Tier 1 — system cache: one canonical copy per host per version, at
#          `$(PANGOLIN_UI_CACHE)` (default `~/.cache/pangolin-ui-tools/`,
#          override via env var). Downloaded once per (host × version),
#          shared across every pangolin checkout on the host (multiple
#          clones, worktrees, feature branches all reuse the same file).
# Tier 2 — project-local symlink: `./bin/tailwindcss` and `./bin/esbuild`
#          point at the tier-1 binary. Re-linked by `download-ui-tools`
#          if missing or pointing elsewhere; gitignored (the symlink is
#          per-checkout, the real file isn't).
# Tier 3 — consumed: `build-ui`, `dev-ui` invoke the tools via the
#          `./bin/` symlink (unchanged from before). `build-dist` does
#          NOT consume the host CLIs — UI minification happens inside
#          the Docker `builder` stage, see build/docker/dist.dockerfile.
#
# Versions are baked into the cache filename so multiple versions
# coexist. To roll forward, bump TAILWIND_VERSION / ESBUILD_VERSION;
# old versions stay in the cache and can be purged with
# `make purge-ui-cache`. To use a host-local cache, point
# `PANGOLIN_UI_CACHE` at any writable dir (CI jobs sometimes set
# `$HOME` to a fresh path per build, in which case set the env var
# explicitly to a stable location like `/opt/pangolin-ui-tools`).
PANGOLIN_UI_CACHE ?= $(HOME)/.cache/pangolin-ui-tools

TAILWIND_VERSION := 3.4.17
ESBUILD_VERSION  := 0.28.0

# Release builds embed admin assets via rust-embed; building UI assets
# first is required — without it the binary serves empty CSS/JS.
#
# Single cargo invocation for both binaries so the shared crates
# (pangolin-core, admin, pingora, …) are compiled and linked exactly
# once, not twice. Two separate `cargo build` calls re-link every
# shared crate.
#
# `install` instead of `mv` so the copy is a fresh inode even when
# `target/release/<bin>` and `bin/<bin>` are hardlinks of each other
# (e.g. after a previous run that did `cp` rather than `mv`). Plain
# `mv same-file` errors out and aborts the Make target.
#
# Depends on `build-css` so the local binary embeds the minified
# `assets/app.css`, matching what the Docker `builder` stage produces —
# without it the admin UI ships unstyled. See "The dependency chain" in
# docs/development.md.
build: build-css
	mkdir -p $(OUT_DIR)
	$(CARGO) build --release -p ngx -p tun
	install -m 0755 $(CARGO_TARGET_DIR)/release/ngx $(OUT_DIR)/pangolin-ngx
	install -m 0755 $(CARGO_TARGET_DIR)/release/tun $(OUT_DIR)/pangolin-tun

# Individual binary targets for callers that want only one.  These
# each run their own cargo invocation, so they re-link shared deps.
# `build-css` runs first: rust-embed snapshots `assets/` at compile
# time, so the CSS file has to exist before `cargo build`.
#
# A newly created `app.css` is not an input of the previous admin
# compile, so cargo will not rebuild it on its own. If the CSS is
# newer than the embed module, touch that module first.
#
# `build-css` restores the mtime of `assets/app.css` when the CSS is
# byte-identical to the previous build, so this test fires exactly
# when the CSS changed. The touch is still needed for the one case
# cargo cannot see: a `app.css` that did not exist when the admin
# crate was compiled last is not in its dep-info.
build-ngx: build-css
	mkdir -p $(OUT_DIR)
	@if [ $(TAILWIND_OUTPUT) -nt crates/admin/src/assets.rs ]; then \
		touch crates/admin/src/assets.rs; \
	fi
	$(CARGO) build --release -p ngx
	install -m 0755 $(CARGO_TARGET_DIR)/release/ngx $(OUT_DIR)/pangolin-ngx

build-tun:
	mkdir -p $(OUT_DIR)
	$(CARGO) build --release -p tun
	install -m 0755 $(CARGO_TARGET_DIR)/release/tun $(OUT_DIR)/pangolin-tun

# Reproducible data-plane load-test baseline (issue #324). The script
# allocates its own temporary directory and ports, cleans up on exit, and
# leaves the repository's ngx.yml / pangolin.db untouched. See
# docs/development.md#load-testing.
bench: build
	sh scripts/bench.sh

build-debug:
	$(CARGO) build -p ngx -p tun

# Download tailwindcss + esbuild CLIs to the system cache, then
# symlink them into ./bin/. Mirrors the 3-tier pattern from
# yaitoo/xun-web: one canonical copy per host per version,
# project-local symlinks per checkout, Makefile consumes via the
# symlinks. `make build-ui` on a fresh clone is one download
# total, not one per clone.
#
# `download-ui-tools` is split from `build-ui` so Docker can
# cache this layer independently. Both targets depend on it.
download-ui-tools:
	@# Defensive: a previous failed run may have left a `.tmp`
	@# behind. Clear it so the next run starts clean (and so a
	@# `git status` of `./bin/` doesn't show surprise half-files).
	@rm -f bin/tailwindcss.tmp bin/esbuild.tmp
	@# (All comments live BEFORE the multi-line shell block — a `#`
	@# inside it is not portable, and the shell decides where it
	@# ends. Platform detection / cache / symlink share one shell,
	@# so the variables set here are visible below — see
	@# docs/development.md#the-ui-tool-cache.)
	@# Tier 1a — the `command -v` probes below: PATH first, so a
	@# tool that is already installed is used as it is. See
	@# docs/development.md#the-ui-tool-cache.
	@OS=$$(uname -s | tr '[:upper:]' '[:lower:]'); \
	ARCH=$$(uname -m); \
	if [ "$$OS" = "darwin" ]; then \
		if [ "$$ARCH" = "arm64" ]; then \
			TAILWIND_PLATFORM="macos-arm64"; \
			ESBUILD_PACKAGE="@esbuild/darwin-arm64"; \
		else \
			TAILWIND_PLATFORM="macos-x64"; \
			ESBUILD_PACKAGE="@esbuild/darwin-x64"; \
		fi; \
	elif [ "$$OS" = "linux" ]; then \
		if [ "$$ARCH" = "aarch64" ] || [ "$$ARCH" = "arm64" ]; then \
			TAILWIND_PLATFORM="linux-arm64"; \
			ESBUILD_PACKAGE="@esbuild/linux-arm64"; \
		else \
			TAILWIND_PLATFORM="linux-x64"; \
			ESBUILD_PACKAGE="@esbuild/linux-x64"; \
		fi; \
	else \
		echo "  ERROR: Unsupported OS: $$OS" >&2; \
		exit 1; \
	fi; \
	TAILWIND_CACHE="$(PANGOLIN_UI_CACHE)/tailwindcss-v$(TAILWIND_VERSION)-$$TAILWIND_PLATFORM"; \
	ESBUILD_CACHE="$(PANGOLIN_UI_CACHE)/esbuild-v$(ESBUILD_VERSION)-$${ESBUILD_PACKAGE#@esbuild/}"; \
	mkdir -p "$(PANGOLIN_UI_CACHE)"; \
	TAILWIND_PATH=$$(command -v tailwindcss 2>/dev/null || true); \
	if [ -x "$$TAILWIND_PATH" ]; then \
		TAILWIND_BIN="$$TAILWIND_PATH"; \
		echo "  tailwindcss on PATH at $$TAILWIND_PATH — skipping cache/download"; \
	else \
		if [ ! -x "$$TAILWIND_CACHE" ]; then \
			echo "Downloading tailwindcss v$(TAILWIND_VERSION) for $$TAILWIND_PLATFORM → $$TAILWIND_CACHE"; \
			if ! curl $(CURL_FLAGS) -o "$$TAILWIND_CACHE.tmp" \
				"https://github.com/tailwindlabs/tailwindcss/releases/download/v$(TAILWIND_VERSION)/tailwindcss-$$TAILWIND_PLATFORM"; then \
				echo "  ERROR: failed to download tailwindcss" >&2; \
				rm -f "$$TAILWIND_CACHE.tmp"; \
				exit 1; \
			fi; \
			mv "$$TAILWIND_CACHE.tmp" "$$TAILWIND_CACHE"; \
			chmod +x "$$TAILWIND_CACHE"; \
		else \
			echo "  tailwindcss cached at $$TAILWIND_CACHE"; \
		fi; \
		TAILWIND_BIN="$$TAILWIND_CACHE"; \
	fi; \
	ESBUILD_PATH=$$(command -v esbuild 2>/dev/null || true); \
	if [ -x "$$ESBUILD_PATH" ]; then \
		ESBUILD_BIN="$$ESBUILD_PATH"; \
		echo "  esbuild on PATH at $$ESBUILD_PATH — skipping cache/download"; \
	else \
		if [ ! -x "$$ESBUILD_CACHE" ]; then \
			echo "Downloading esbuild v$(ESBUILD_VERSION) for $$ESBUILD_PACKAGE → $$ESBUILD_CACHE"; \
			if ! curl $(CURL_FLAGS) -o "$$ESBUILD_CACHE.tmp" \
				"https://cdn.jsdelivr.net/npm/$$ESBUILD_PACKAGE@$(ESBUILD_VERSION)/bin/esbuild"; then \
				echo "  ERROR: failed to download esbuild" >&2; \
				rm -f "$$ESBUILD_CACHE.tmp"; \
				exit 1; \
			fi; \
			mv "$$ESBUILD_CACHE.tmp" "$$ESBUILD_CACHE"; \
			chmod +x "$$ESBUILD_CACHE"; \
		else \
			echo "  esbuild cached at $$ESBUILD_CACHE"; \
		fi; \
		ESBUILD_BIN="$$ESBUILD_CACHE"; \
	fi; \
	mkdir -p bin; \
	for pair in "bin/tailwindcss $$TAILWIND_BIN" "bin/esbuild $$ESBUILD_BIN"; do \
		set -- $$pair; \
		LINK=$$1; \
		TARGET=$$2; \
		CURRENT=$$(readlink "$$LINK" 2>/dev/null || true); \
		if [ ! -L "$$LINK" ] || [ "$$CURRENT" != "$$TARGET" ]; then \
			ln -sf "$$TARGET" "$$LINK"; \
		fi; \
	done; \
	echo "  bin/tailwindcss → $$(readlink bin/tailwindcss)"; \
	echo "  bin/esbuild    → $$(readlink bin/esbuild)"

# Minified `assets/app.css`, same Tailwind command as the Docker
# builder stage. Does not touch `assets/app.js`.
#
# The output keeps its old mtime when Tailwind produced byte-identical
# CSS.  Cargo tracks `assets/app.css` through the admin crate's
# dep-info and compares mtimes, so rewriting the file with unchanged
# content marks the admin crate dirty: every `make start-ngx` would
# recompile `admin` and relink `ngx` for nothing.  The CSS is embedded
# at compile time, so a stale file here is a stale UI — the content
# itself is never stale, only its timestamp is.
build-css: download-ui-tools
	@echo "Building admin UI CSS..."
	@prev=$$(mktemp); \
	trap 'rm -f "$$prev"' EXIT; \
	had_prev=0; \
	if [ -f $(TAILWIND_OUTPUT) ]; then cp -p $(TAILWIND_OUTPUT) $$prev && had_prev=1; fi; \
	bin/tailwindcss -i $(TAILWIND_INPUT) -o $(TAILWIND_OUTPUT) --minify || exit 1; \
	if [ $$had_prev = 1 ] && cmp -s $$prev $(TAILWIND_OUTPUT); then \
		cp -p $$prev $(TAILWIND_OUTPUT); \
		echo "  app.css unchanged — mtime kept, no rebuild"; \
	fi
	@echo "  build-css done → $(TAILWIND_OUTPUT)"

# Dev UI build — unminified Tailwind output. `assets/app.js` is the
# tracked source; esbuild only runs inside the Docker `builder` stage
# (overwriting `app.js` in-place with the minified bundle). Fast
# (~50ms tailwind run), no esbuild CLI needed on the host.
#
# Same mtime rule as `build-css`: the unminified output differs from
# the minified one, so switching between the two rebuilds the binary —
# and switching back does too.
build-ui: download-ui-tools
	@echo "Building admin UI CSS (unminified, dev)..."
	@prev=$$(mktemp); \
	trap 'rm -f "$$prev"' EXIT; \
	had_prev=0; \
	if [ -f $(TAILWIND_OUTPUT) ]; then cp -p $(TAILWIND_OUTPUT) $$prev && had_prev=1; fi; \
	bin/tailwindcss -i $(TAILWIND_INPUT) -o $(TAILWIND_OUTPUT) || exit 1; \
	if [ $$had_prev = 1 ] && cmp -s $$prev $(TAILWIND_OUTPUT); then \
		cp -p $$prev $(TAILWIND_OUTPUT); \
		echo "  app.css unchanged — mtime kept, no rebuild"; \
	fi
	@echo "  build-ui done → $(TAILWIND_OUTPUT)"

# Dev watch — rebuild CSS on save, then hand off to the runner. Foreground;
# Ctrl-C to stop. Designed to be combined with `cargo run` in another
# terminal (debug-embed re-reads `assets/` on every request).
dev-ui: download-ui-tools
	bin/tailwindcss -i $(TAILWIND_INPUT) -o $(TAILWIND_OUTPUT) --watch

# Wipe the system UI-tools cache (`$(PANGOLIN_UI_CACHE)`). Use
# after a version bump or when an old binary is suspected
# corrupted. Re-running `download-ui-tools` after this
# re-downloads both CLIs from upstream — subsequent runs use
# the freshly-fetched copies. Does NOT touch `./bin/` symlinks
# (they're re-linked on the next `download-ui-tools` run if
# their cache target disappears).
purge-ui-cache:
	@echo "Removing UI tools cache at $(PANGOLIN_UI_CACHE)..."
	@rm -rf $(PANGOLIN_UI_CACHE)
	@echo "  done. Next `make build-ui` will re-download."

# Base image (`docker.io/imlangzi/yaitoo:rust-npm`) is a pre-built shared
# dependency — Debian 12 + Rust toolchain + Node + pnpm + standalone
# tailwindcss/esbuild CLIs.  It lives on docker.io, not in this repo.
# `dist` just layers cargo-chef + cargo-config + project crates on top
# (see build/docker/dist.dockerfile for the full pipeline).
#
# The Docker `builder` stage runs the UI build with `--minify` (esbuild
# overwrites `assets/app.js` in-place). `make build-dist` deliberately
# does NOT depend on `build-ui` either — there's no need to download the
# tailwindcss CLI onto the host just to build a self-contained image.
# The host-side UI build is only needed when producing a local binary
# (see `build`, `build-ngx`).
build-dist: dist

dist:
	./build/dist.sh

# ── Runtime container images ────────────────────────────────────────────────
#
# The two images the release publishes to GHCR — `pangolin-ngx` and
# `pangolin-tun` — built locally out of the release binaries.  The
# binary is *assembled* into the image and never compiled inside it:
# the image has to carry the same bytes as the GitHub Release assets,
# and the image in `build/docker/dist.dockerfile` is compiled with a
# different toolchain (rustc 1.98.1) on a different glibc floor.
#
# The build context is a staging directory of four files (the two
# binaries and the two packaged configuration templates), assembled by
# `packaging/container/stage.sh`.  The repository root is not the
# context, so `.dockerignore` does not apply to this build and does
# not have to change.
#
# CONTAINER_BIN_DIR points the assembly at another set of binaries
# (`./bin` after a local `make build`).  With the default the long
# Docker build runs first, so the target works from a fresh checkout;
# with another directory it is skipped — the binaries are already
# there.
CONTAINER_BIN_DIR ?= build/output
CONTAINER_STAGE_DIR ?= build/container
CONTAINER_TAG ?= local

ifeq ($(CONTAINER_BIN_DIR),build/output)
container-build: dist
else
container-build:
endif

container-build:
	sh packaging/container/stage.sh --bin-dir $(CONTAINER_BIN_DIR) --out-dir $(CONTAINER_STAGE_DIR)
	docker build --file packaging/container/runtime.dockerfile --target ngx \
		--tag pangolin-ngx:$(CONTAINER_TAG) $(CONTAINER_STAGE_DIR)
	docker build --file packaging/container/runtime.dockerfile --target tun \
		--tag pangolin-tun:$(CONTAINER_TAG) $(CONTAINER_STAGE_DIR)

# ── Host-side crates.io mirror ─────────────────────────────────────────────
#
# `build/cargo-mirror.toml` is the single canonical mirror block: the
# Docker image concatenates it with `build/docker/cargo-config.toml`,
# and `build/cargo-mirror.sh` injects the same file into the host's
# ${CARGO_HOME:-$HOME/.cargo}/config.toml.  Host and image therefore
# resolve the same crates from the same source.
#
# The managed block is delimited by marker lines and contains only
# `[source.*]` tables, so it cannot collide with the host's own
# `[net]` / `[url.*]` tables — a duplicate table would make cargo fail
# to parse the whole file and break every cargo command on the machine.
cargo-mirror:
	@./build/cargo-mirror.sh install

cargo-mirror-off:
	@./build/cargo-mirror.sh off

# Keep downloaded CLIs (./bin/tailwindcss, ./bin/esbuild); restored by
# download-ui-tools. Only strip locally-built outputs (cargo + generated
# UI bundles + docker export dir).
clean:
	rm -rf ./build/output
	rm -rf ./build/container
	rm -f $(TAILWIND_OUTPUT)
	$(CARGO) clean

# ── Lint / Test ──────────────────────────────────────────────────────────────

fmt:
	$(CARGO) fmt --all

fmt-check:
	$(CARGO) fmt --all -- --check

clippy:
	$(CARGO) clippy --workspace --all-targets -- -D warnings

test:
	$(CARGO) test --workspace --lib --bins

# The client-side tests for `assets/app.js` (issue #134). They use
# node's built-in test runner — no dependencies, no package.json.
#
# Skipped when node is missing, so a machine without node can still
# run `make lint`; CI installs node, so the tests are enforced there.
test-js:
	@if ! command -v node >/dev/null 2>&1; then \
		echo "node not found — skipping the JS tests"; \
		exit 0; \
	fi; \
	node --test tests/js/*.test.js

# Real-binary e2e tests require the ngx + tun binaries at
# target/release/{ngx,tun}, so depend on `build` to ensure they exist.
# The 65 lib-level tests under tests/src/* still run (and dominate the
# test count); the new real-binary tests live in tests/src/real_e2e.rs
# and only run when both binaries are present.
#
# This target keeps the local behaviour of running the whole workspace
# with the `integration` feature.  CI does not: the e2e job downloads
# the binaries the build job compiled and runs the two cargo commands
# of the e2e tier and the ACME tier — see .github/workflows/ci.yml and
# docs/development.md.
test-e2e: build
	$(CARGO) test --workspace --features integration

test-admin-e2e: build
	$(CARGO) test -p pangolin-integration-tests --features integration admin_ui_e2e

lint: fmt-check clippy test test-js
	@echo "✓ all checks passed"

ci: fmt-check clippy test build
	@echo "✓ full local CI passed"

ci-full: fmt-check clippy test test-e2e build build-dist
	@echo "✓ full CI (with e2e) passed"

# ── Deploy ───────────────────────────────────────────────────────────────────

play: play-ngx play-tun

# The `vars:` block of each playbook bridges `.env` into the
# lowercase `ngx_*` / `tun_*` names the templates expect, with
# `lookup('env', …)` — Ansible does not put the controller's
# environment into the template namespace on its own (see the
# `vars:` comment in `deploy/playbooks/ngx.yml`). The bridge is the
# only place that knows about the casing mismatch, so
# `deploy/playbooks/hosts` stays as it is.
#
# Each recipe sources `.env` from the project root (`$(CURDIR)`) and
# only then `cd`s into `deploy/playbooks` — a bare `cd … && . ./.env`
# would fail because `./.env` is relative to the new cwd, not the
# project root.
#
# Subshell `( … )` keeps `set -a` / `set +a` scoped to the env-load
# step — important because `set -a` would otherwise mark every
# subsequently-defined variable in the ansible-playbook process as
# auto-exported too. The final `&&` chain runs ansible-playbook
# *after* the subshell exits and we've `cd`'d into the playbooks dir.
play-ngx: warn-env-fallback
	( $(ENV_LOAD) ) && cd ./deploy/playbooks && ansible-playbook ./ngx.yml -i hosts

# Single-host variant of `play-ngx` for the QA / staging slot.
# Same playbook, just limited to one host via ansible's
# `--limit` — reuses the role's templates and task graph so the
# single-host path can't drift from the all-hosts path.
#
# The limit string is the inventory hostname (the leftmost
# token on the `[ngx]` line), not `ansible_host` — `--limit`
# matches inventory names, not connection targets. The Makefile
# target name is the *role* ("qa") while the limit is the
# underlying *host* ("sh-ali") — the two are intentionally
# decoupled so swapping the host behind the qa role (e.g.
# standing up a fresh ECS for QA) is a one-line Makefile edit
# with no inventory churn.
play-ngx-qa: warn-env-fallback
	( $(ENV_LOAD) ) && cd ./deploy/playbooks && ansible-playbook ./ngx.yml -i hosts --limit sh-ali

# `PLAY_TUN_CONFIG` decides what `make play-tun` does with the remote
# `/usr/local/pangolin/tun.yml`:
#
#   deploy  re-render it from the `.env` bridge (the default)
#   skip    leave the file on the host exactly as it is
#
# The Makefile is the only place that knows the switch exists; it
# hands Ansible a boolean (`tun_config_upload`). An unknown value
# aborts the deploy instead of falling back to `deploy`: a typo must
# not silently overwrite the config an operator wanted to keep.
#
# The check is an exact, single-word match — `deploy`, `skip` or unset
# (which means `deploy`). Everything else is an error.
play_tun_config_value = $(strip $(PLAY_TUN_CONFIG))
# `.env` may quote a value (its rules say the quotes are stripped).
# Make's `include` keeps the quotes, and so does the environment —
# so every spelling of a value is accepted here.
play_tun_config_deploy = deploy 'deploy' "deploy"
play_tun_config_skip = skip 'skip' "skip"
play_tun_config_ok = $(if $(strip $(1)),$(if $(filter 1,$(words $(1))),$(if $(filter $(play_tun_config_deploy) $(play_tun_config_skip),$(word 1,$(1))),yes,),),yes)
play_tun_upload_config = $(if $(call play_tun_config_ok,$(play_tun_config_value)),$(if $(filter $(play_tun_config_skip),$(word 1,$(play_tun_config_value))),false,true),$(error PLAY_TUN_CONFIG must be 'deploy' or 'skip' (got '$(play_tun_config_value)')))
# Bookkeeping, not settings: the bare `export` above would put them
# into the recipes' environment, which is what the playbooks bridge
# with `lookup('env', …)`.
unexport play_tun_config_value play_tun_config_deploy play_tun_config_skip play_tun_config_ok play_tun_upload_config

# The switch is read through the lazy variable above, so the recipe
# expands it before the shell runs: an invalid value fails the deploy
# before `ansible-playbook` is reached, and never reaches a shell.
play-tun: warn-env-fallback
	@if [ "$(play_tun_upload_config)" = false ]; then \
		echo "  ⚠ PLAY_TUN_CONFIG=skip — keeping the remote /usr/local/pangolin/tun.yml" >&2; \
	fi
	( $(ENV_LOAD) ) && cd ./deploy/playbooks && ansible-playbook ./tun.yml -i hosts -e tun_config_upload=$(play_tun_upload_config)

# ── Local Run (no sudo) ───────────────────────────────────────────────────────
# Run the locally-built binary directly. Foreground — Ctrl-C to stop.
# No sudo, no systemd. For a daemon-mode install see install-* below.

# `ENV_LOAD` sources .env so every `ngx_*` / `tun_*` value reaches the
# binary as a `NGX_*` / `TUN_*` env var (binary reads via figment —
# see ngx.yml / tun.yml header comments for the env-var schema).
#
# `stop-local-ngx` runs in the recipe, after `build-ngx`. The previous
# process keeps the ports through the compile, then we signal it and
# exec. Stopping first would leave the ports empty for the whole build,
# and a leftover `pangolin-ngx` makes the new process exit on
# EADDRINUSE.
#
# `init-data` runs after the build and before the old process is
# stopped. It rewrites the last 7 UTC bot JSONL files so History and
# Stats have pages, hosts, and a trend on a fresh start. A cargo
# invocation here would race `build-ngx` if it were a prerequisite.
# The development gateway runs with the repository's own `ngx.yml`, so
# `warn-env-fallback` is not a prerequisite here: this target does not
# read `.env` at all. A `.env` written for a deployment carries the
# production ports, and sourcing it made a non-root development run
# fail to bind a privileged port.
start-ngx: build-css build-ngx
	@$(MAKE) --no-print-directory init-data
	@$(MAKE) --no-print-directory stop-local-ngx
	./bin/pangolin-ngx

# Dev bot logs for History and Stats. Overwrites
# `./logs/bots/bot-<today>.jsonl` and the six UTC days before it.
# Older files in that directory are left alone. The rows are produced
# by `BotLogEntry`'s own serializer so the fixture cannot drift from
# the reader.
#
# `BOT_LOG_DIR` defaults to `./logs/bots` — the same path the
# binary defaults to (`log.bot.dir`). Operators who point the
# binary at a non-default path via `NGX_LOG__BOT__DIR` should set
# `BOT_LOG_DIR` to the same value (the Makefile does not auto-read
# it because the binary is launched as a subshell and the var is
# not always exported).
#
# `--force` lets `init-data` replace existing fixture files
# (the dev convenience). Without it, `write_dev_fixture` refuses
# to overwrite any file whose first JSONL line is not on a
# dev-fixture host, so a real bot-log capture on this host is
# not silently wiped. See `bot_log::write_dev_fixture` for the
# full heuristic.
BOT_LOG_DIR ?= ./logs/bots
init-data:
	$(CARGO) run --release -p pangolin-core --example init_bot_logs -- --dir $(BOT_LOG_DIR) --force

# Stop a foreground `pangolin-ngx` left by a previous `make start-ngx`.
# Matches the executable name only, so a different program listening on
# 8000 or 9081 is left alone. No matching process is success.
# SIGTERM, then SIGKILL after $(STOP_TIMEOUT)s.
stop-local-ngx:
	@PIDS=$$(pgrep -x pangolin-ngx || true); \
	if [ -z "$$PIDS" ]; then \
		exit 0; \
	fi; \
	echo "Stopping previous pangolin-ngx ($$PIDS)"; \
	echo "$$PIDS" | xargs -r kill 2>/dev/null || true; \
	i=0; \
	alive="$$PIDS"; \
	while [ $$i -lt $(STOP_TIMEOUT) ]; do \
		alive=""; \
		for pid in $$PIDS; do \
			if kill -0 $$pid 2>/dev/null; then alive="$$alive $$pid"; fi; \
		done; \
		if [ -z "$$alive" ]; then \
			echo "  ✓ previous pangolin-ngx stopped"; \
			exit 0; \
		fi; \
		i=$$((i + 1)); \
		sleep 1; \
	done; \
	echo "  → SIGKILL (still alive):$$alive"; \
	echo "$$alive" | xargs -r kill -9 2>/dev/null || true; \
	sleep 1; \
	still=""; \
	for pid in $$alive; do \
		if kill -0 $$pid 2>/dev/null; then still="$$still $$pid"; fi; \
	done; \
	if [ -n "$$still" ]; then \
		echo "pangolin-ngx still running:$$still" >&2; \
		exit 1; \
	fi; \
	echo "  ✓ previous pangolin-ngx killed"

start-tun: build-tun warn-env-fallback
	$(ENV_LOAD) ./bin/pangolin-tun

# Debug helper: show which env vars are being injected. Useful for
# "why isn't my .env value reaching the binary?" questions. With no
# `.env`, prints the template's contents as a starting point.
env-show: warn-env-fallback
	@if [ -f $(ENV_FILE) ]; then \
		echo "Loaded from $(ENV_FILE):"; \
		grep -vE '^[[:space:]]*(#|$$)' $(ENV_FILE) | sed 's/^/  /'; \
	else \
		echo "No $(ENV_FILE) — binary uses compiled-in defaults. Template ($(CURDIR)/.env.example):"; \
		grep -vE '^[[:space:]]*(#|$$)' $(CURDIR)/.env.example | sed 's/^/  /'; \
	fi

# ── Install as systemd service (needs sudo) ──────────────────────────────────

install-ngx: build-ngx
	$(MAKE) install-service SVC=ngx

install-tun: build-tun
	$(MAKE) install-service SVC=tun

# Parameterized installer: `make install-service SVC=ngx` copies the
# service file and restarts the matching systemd unit. Keeps
# install-ngx / install-tun as one-liners and centralizes the steps
# that always run together (daemon-reload, enable, restart).
install-service:
	@if [ -z "$(SVC)" ]; then echo "usage: make install-service SVC=ngx|tun" >&2; exit 2; fi
	sudo cp ./deploy/playbooks/roles/$(SVC)/files/$(SVC).service /etc/systemd/system/pangolin-$(SVC).service
	sudo systemctl daemon-reload
	sudo systemctl enable pangolin-$(SVC)
	sudo systemctl restart pangolin-$(SVC)
	@echo "$(SVC) installed and started"

# ── Stop / status (operates on the systemd service installed by install-*) ───

stop-ngx:
	sudo systemctl stop pangolin-ngx || true
	@echo "ngx stopped"

stop-tun:
	sudo systemctl stop pangolin-tun || true
	@echo "tun stopped"

# Stop any pangolin processes holding the standard listener ports
# (8080 / 8443 for ngx HTTP+HTTPS, 9001 for the tunnel WS endpoint,
# 9081 for the admin UI). Detection is port-based — `lsof -ti
# tcp:PORT -sTCP:LISTEN` — so:
#   - We never accidentally kill a systemd-managed `pangolin-tun`
#     or `pangolin-ngx` instance, which is what `stop-ngx` /
#     `stop-tun` are for (those use `sudo systemctl stop ...`).
#   - We catch anything holding the ports, even if the binary was
#     renamed or moved.
# SIGTERM first; SIGKILL after $(STOP_TIMEOUT)s for anyone still
# alive (e.g. a service that ignores SIGTERM).
STOP_PORTS := 8000 8443 9001 9081
STOP_TIMEOUT := 3

stop:
	@echo "Stopping processes holding pangolin ports ($(STOP_PORTS))..."
	@PIDS=""; \
	for port in $(STOP_PORTS); do \
		holders=$$(lsof -ti tcp:$$port -sTCP:LISTEN 2>/dev/null || true); \
		if [ -n "$$holders" ]; then \
			echo "  port $$port held by PID(s): $$holders"; \
			PIDS="$$PIDS $$holders"; \
		fi; \
	done; \
	PIDS=$$(echo $$PIDS | tr ' ' '\n' | sort -u | grep -v '^$$' || true); \
	if [ -z "$$PIDS" ]; then \
		echo "  ✓ nothing to stop"; \
		exit 0; \
	fi; \
	echo "  → SIGTERM: $$PIDS"; \
	echo "$$PIDS" | xargs -r kill 2>/dev/null || true; \
	sleep $(STOP_TIMEOUT); \
	leftover=""; \
	for pid in $$PIDS; do \
		if kill -0 $$pid 2>/dev/null; then leftover="$$leftover $$pid"; fi; \
	done; \
	if [ -n "$$leftover" ]; then \
		echo "  → SIGKILL (still alive):$$leftover"; \
		echo "$$leftover" | xargs -r kill -9 2>/dev/null || true; \
	fi; \
	echo "  ✓ stopped"

status-ngx:
	@systemctl is-active pangolin-ngx || true

status-tun:
	@systemctl is-active pangolin-tun || true
