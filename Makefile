# Build helpers. `make musl` cross-builds a static aarch64 binary
# (needs rustup stable + aarch64-unknown-linux-musl target, cargo-zigbuild,
# and zig on PATH or in ~/.cargo/bin). `Dockerfile.prebuilt` packs it into
# a runtime-only image.

VERSION := $(shell grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
# Honor CARGO_TARGET_DIR: on hosts where the repo sits on a slow/foreign fs
# (e.g. an NTFS partition) cargo must write to a native-fs dir.
TARGET_DIR := $(or $(CARGO_TARGET_DIR),target)
MUSL_BIN := $(TARGET_DIR)/aarch64-unknown-linux-musl/release/mem0ri4n

LINUX_TARGETS := x86_64-unknown-linux-musl aarch64-unknown-linux-musl
MAC_TARGET := aarch64-apple-darwin
DIST_TARGETS ?= $(LINUX_TARGETS) $(if $(filter Darwin,$(shell uname -s)),$(MAC_TARGET))
DIST_DIR := builds/dist
BINS := mem0ri4n mem0ri4n-recall mem0ri4n-connect
# The default embedder kit; install.sh puts it under the data dir, with
# setup-local.sh next to it, and the disposable index client.
EMBEDDER_KIT := embedder/model.env embedder/fetch-model.sh embedder/run-embedder.sh \
	embedder/index-client.sh embedder/index-client.env.example
SHA256 := $(if $(filter Darwin,$(shell uname -s)),shasum -a 256,sha256sum)

# Lint tool versions. CI runs `make lint` too, so these pins are the single
# source of truth: a local "0 issues" means the same as a green CI run.
RUST_TOOLCHAIN ?= 1.96.1
RUFF_VERSION := 0.17.6
SHELLCHECK_PY_VERSION := 0.11.0.1
ACTIONLINT_PY_VERSION := 1.7.12.25
UVX ?= uvx

# Shell scripts: every *.sh plus extensionless files with a shell shebang.
HASH := \#
# Outside a git checkout (a source archive) every file under the tree counts.
SHELL_SCRIPTS = $(shell { git ls-files -z 2>/dev/null || find . \( -path ./.git -o -path ./target -o -path ./builds \) -prune -o -type f -print0; } | xargs -0 awk 'FNR == 1 { if (FILENAME ~ /\.sh$$/ || $$0 ~ /^$(HASH)!.*(\/|env )(ba|da)?sh( |$$)/) print FILENAME; nextfile }')

.PHONY: test lint version-sync print-rust-toolchain lint-rust lint-python lint-shell lint-workflows musl dist $(addprefix release-,$(LINUX_TARGETS) $(MAC_TARGET))

test:
	cargo test

# Strict: every linter must report zero findings. Lint levels live in
# Cargo.toml [lints], clippy.toml and ruff.toml.
lint: version-sync lint-rust lint-python lint-shell lint-workflows

print-rust-toolchain:
	@echo $(RUST_TOOLCHAIN)

lint-rust:
	cargo +$(RUST_TOOLCHAIN) fmt --all --check
	cargo +$(RUST_TOOLCHAIN) clippy --all-targets --all-features -- -D warnings

lint-python:
	$(UVX) ruff@$(RUFF_VERSION) check .

lint-shell:
	$(UVX) --from shellcheck-py==$(SHELLCHECK_PY_VERSION) shellcheck -x -P SCRIPTDIR $(SHELL_SCRIPTS)

# actionlint shells out to shellcheck for run: blocks; --with puts the pinned
# one on its PATH instead of whatever the runner ships.
lint-workflows:
	$(UVX) --with shellcheck-py==$(SHELLCHECK_PY_VERSION) --from actionlint-py==$(ACTIONLINT_PY_VERSION) actionlint -pyflakes= .github/workflows/*.yml

# Cargo.toml is the one version source: both plugin manifests and the
# OpenCode package must carry the same version.
VERSIONED := plugin/.claude-plugin/plugin.json plugin/.codex-plugin/plugin.json plugins/opencode/package.json
version-sync:
	@fail=0; for f in $(VERSIONED); do \
		v=$$(grep -m1 '"version"' "$$f" | cut -d'"' -f4); \
		if [ "$$v" != "$(VERSION)" ]; then echo "$$f: version '$$v', Cargo.toml has '$(VERSION)'" >&2; fail=1; fi; \
	done; exit $$fail

$(addprefix release-,$(LINUX_TARGETS)): release-%:
	PATH="$$HOME/.cargo/bin:$$PATH" cargo zigbuild --locked --release --bins --target $*

release-$(MAC_TARGET):
	@test "$$(uname -s)/$$(uname -m)" = Darwin/arm64 || { echo "Use an Apple Silicon macOS runner for $(MAC_TARGET)" >&2; exit 1; }
	cargo build --locked --release --bins --target $(MAC_TARGET)

musl: release-aarch64-unknown-linux-musl
	mkdir -p builds
	cp $(MUSL_BIN) builds/mem0ri4n-$(VERSION)-musl
	cp $(MUSL_BIN) builds/mem0ri4n-musl
	@ls -lh builds/mem0ri4n-$(VERSION)-musl

dist: $(addprefix release-,$(DIST_TARGETS))
	mkdir -p "$(DIST_DIR)"
	set -e; for target in $(DIST_TARGETS); do \
		tar -czf "$(DIST_DIR)/mem0ri4n-$$target.tar.gz" LICENSE.md README.md \
			-C "$(TARGET_DIR)/$$target/release" $(BINS) \
			-C "$(CURDIR)/deploy" $(EMBEDDER_KIT) setup-local.sh; \
	done
	cd "$(DIST_DIR)" && $(SHA256) $(foreach target,$(DIST_TARGETS),mem0ri4n-$(target).tar.gz) > SHA256SUMS
