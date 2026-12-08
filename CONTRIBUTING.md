# Contributing to mem0ri4n

For a bug, open an issue with the version, a minimal example, the expected
result and what happened. For a feature or a change to an MCP tool, the
storage format or a public endpoint, describe the use case and proposed
behavior in a feature request so maintainers can discuss compatibility
before you write the patch. Small fixes can go straight to a pull request.
Report security issues privately as described in [SECURITY.md](SECURITY.md).

## Build and test

From the repository root, use stable Rust with Cargo, a C compiler (SQLite
is bundled), Make, Git, Bash and Python 3. With rustup (any stable
toolchain builds; `make lint` below needs the pinned one):

```sh
rustup override set stable
rustup component add rustfmt clippy
cargo build --locked --release --bins
```

This builds three binaries: the server and CLI (`mem0ri4n`), the hook
client (`mem0ri4n-recall`) and the setup and team bridge tool
(`mem0ri4n-connect`). For a local server with an embedding provider, see
the [quick start](README.md#quick-start).

Run the same checks as CI:

```sh
make lint
cargo test
for test_file in hooks/claude-code/test_*.py hooks/git/test_*.py deploy/embedder/test_*.py; do
    python3 "$test_file" || exit 1
done
```

`make lint` runs every linter with zero findings allowed: rustfmt and Clippy
(lint levels in `Cargo.toml` and `clippy.toml`), ruff (`ruff.toml`),
shellcheck on all shell scripts and actionlint on the workflows. It needs
[uv](https://docs.astral.sh/uv/) on `PATH` and the Rust toolchain pinned in the
`Makefile` (`rustup toolchain install "$(make -s print-rust-toolchain)"
--component clippy --component rustfmt`); the Python and shell linters are fetched by `uvx` at the pinned
versions, so local results match CI. The Python scripts run directly without
pytest.

## Commits and pull requests

- Keep each commit focused on one change. Use an imperative subject and
  explain the reason in the body when the diff alone would leave it unclear.
- For a bug fix, reproduce the failure with a behavior test and verify it
  passes with the fix. Update documentation when a command, setting or tool
  changes. Leave version bumps to the release maintainer.
- In the PR, link any relevant issue, describe what changes for callers and
  list the checks you ran. Call out any migration or configuration changes.
- Use synthetic examples in issues, tests and logs. Remove credentials,
  private memory text, repository URLs and identifying paths before posting.
