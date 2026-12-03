# dotfiles-manager

`dfm` binds one macOS machine to one profile, resolves a shared core plus the modules that the profile selects, and publishes the result through approved, journaled changes. It is a Rust workspace. `dfm --help` lists every command. `README.md` describes the approval rules and the check stages. `DESIGN.md` is the design contract. Read both before you change a command or a manifest format.

## Commands

    just check                 # scripts/check_all.sh: fixtures, scripts, rust-style, rust-tests (network install tests included)
    just check-commit          # what the commit hook runs: fixtures, scripts, rust-style
    just check-style           # cargo fmt --check and cargo clippy -D warnings, with and without test-isolation
    just check-tests           # cargo test of the workspace, then the network install tests
    cargo test --locked -p dfm-cli --features test-isolation --test <target>   # one CLI test target
    uv run scripts/check_examples.py                                         # the fixture checker alone

Install the hooks once per clone with `lefthook install`. The commit hook runs `fixtures`, `scripts`, and `rust-style` on the staged tree. The push hook runs `rust-tests` on each pushed tip. Both build into `target/gate`. Hosted CI runs the same script, and branch protection on `main` requires its `gate` job. Keep `scripts/check_all.sh` the one gate for the hooks, `just`, and CI.

The CLI test targets need the feature `dfm-cli/test-isolation`. A plain `cargo test` skips them, and the `gate` target then fails on purpose. The network install tests are `#[ignore]`d, need crates.io, and build the manager in release mode. Set `DFM_SKIP_NETWORK_TESTS=1` to skip them.

## Layout

- `crates/model/`: pure data and logic (resolve, plan, merge, digests). No filesystem, process, or network access.
- `crates/engine/`: the state store, writer lock, journal, ledger, receipts, and apply. `src/signal.rs` is the only module that can use `unsafe`.
- `crates/platform_macos/`: macOS paths and tools. A gate test keeps them out of `model` and `engine`.
- `crates/cli/`: the `dfm` binary, the adapters, and every command. `tests/gate.rs` holds the repository rules that tests enforce (exact dependency pins, the unsafe lint, CI shard coverage).
- `scripts/bootstrap.sh`: the POSIX sh installer that `dfm self-update` also runs. `docs/bootstrap.md` describes it.
- `examples/`: synthetic bundles, modules, profiles, and the resolver cases in `examples/cases.toml`. The `files/AGENTS.md` files there are module data, not agent instructions.
- `tests/fixtures/build-controls/`: shared cases for the shell and Rust build controls. At test time, `crates/cli/tests/build_controls.rs` strips each `.in` suffix and turns each `*.symlink` file into a symlink.
- `docs/`: reference pages for the commands, adapters, and state. `docs/superpowers/` holds dated plans and specs.

## Rules

- Do not commit a symlink, including a `CLAUDE.md` link to this file. `bootstrap.sh install` archives the whole commit and refuses any symlink in it with `E_SOURCE_UNTRUSTED`, so `install` and `dfm self-update` fail for that commit.
- `dfm self-update` builds `HEAD` of a local checkout, or the commit that `--commit` names. The checkout is the `--source` path, or else the path recorded in `~/.local/share/dotfiles-manager/source`.
- Do not run `apply`, `sync`, `secrets`, `packages`, `services`, `trial`, `adopt`, or `purge` against the live HOME without the owner's approval. Use the isolated HOME from `docs/authoring.md` (`--home` exists only in a `test-isolation` build).
- Do not push, publish, or deploy live configuration without separate authorization.
- The examples are synthetic. Do not deploy them or put real names, accounts, or secrets in them.
- A change to the `channel` in `rust-toolchain.toml` needs a new `[manager] toolchain` and `toolchain_tree_sha256` in `dotfiles-manager.lock` in the same commit. `docs/bootstrap.md` gives the digest procedure.
- Kaneo project DFM holds the backlog. A requirement is complete only when its acceptance checkbox in Kaneo is checked (`docs/checklist-state.md`). Task status, PR state, and `docs/roadmap.json` do not complete it.
- Commit messages use Conventional Commits, for example `fix(secrets): ...`.
