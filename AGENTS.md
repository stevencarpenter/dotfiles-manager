# dotfiles-manager

`dfm` binds one macOS machine to one profile, resolves a shared core plus the modules that the profile selects, and publishes the result through approved, journaled changes. It is a Rust workspace. `dfm --help` lists the public commands. `README.md` describes the approval rules and the check stages. `DESIGN.md` is the design contract. Read both before you change a command or a manifest format.

## Commands

    just check-fixtures        # fixture shape and references, under 1 s
    just check-scripts         # ruff, shell syntax, shellcheck, the staged-gate test, about 5 s
    just check                 # scripts/check_all.sh: fixtures, scripts, rust-style, rust-tests (network install tests included)
    just check-commit          # what the commit hook runs: fixtures, scripts, rust-style
    just check-style           # cargo fmt --check and cargo clippy -D warnings, with and without test-isolation
    just check-tests           # cargo test of the workspace, then the network install tests
    just check-network         # the network install tests alone
    cargo test --locked -p dfm-cli --features test-isolation --test <target>   # one CLI test target

Install the hooks once per clone with `lefthook install`. The commit hook runs `fixtures`, `scripts`, and `rust-style` on the staged tree. The push hook runs `rust-tests` on each pushed tip. Both build into `target/gate`, so committing needs macOS and pushing needs native Apple Silicon macOS. Hosted CI runs the same script, and branch protection on `main` requires its `gate` job. Keep `scripts/check_all.sh` the one gate for the hooks, `just`, and CI.

The CLI test targets need the feature `dfm-cli/test-isolation`. A plain `cargo test` skips them, and the `gate` target then fails on purpose. The network install tests are `#[ignore]`d, need crates.io, and build the manager in release mode. Set `DFM_SKIP_NETWORK_TESTS=1` to skip them in `rust-tests`; `just check-network` ignores it. A cold build still fetches the locked crates.

Prerequisites: the workspace builds only on macOS (`platform_macos` has a `compile_error!` for other targets), and `crates/cli/tests/bootstrap.rs` copies the `aarch64-apple-darwin` toolchain, so `rust-tests` needs native Apple Silicon macOS. On another platform, run only `check-fixtures` and `check-scripts`. Those two need `uv`, and their first run downloads Python 3.14 and ruff 0.14.14. `check-scripts` fails without `shellcheck` unless `DFM_SKIP_SHELLCHECK=1` is set. The push hook (`rust-tests` with the network install tests) took 824 s on one run. A fresh worktree starts with an empty `target/`, so its first Rust build is a full build.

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
- Do not write to the live HOME without the owner's approval. This covers `apply`, `sync`, `secrets`, `packages`, `services`, `trial`, `adopt`, `purge`, `dfm self-update`, and `scripts/bootstrap.sh install` or `uninstall`, which switch or remove the active manager. For `dfm`, use the isolated HOME from `docs/authoring.md` (`--home` exists only in a `test-isolation` build). `--home` does not isolate providers: without `DFM_PROVIDER_PATH` set to a directory of look-alikes, `dfm` runs the real `brew`, `op`, and `launchctl`, and `launchctl` acts on the real user's launchd domain (`crates/cli/tests/services.rs` shows the pattern). For `bootstrap.sh`, set `DFM_BOOTSTRAP_TEST=1`, and set `HOME` and `DFM_TEST_HOME` to the same scratch directory. Without `DFM_TEST_HOME`, the script uses the real account home (`docs/bootstrap.md`).
- Do not push to `main`, publish, or deploy live configuration. Push only a feature branch for a PR.
- The examples are synthetic. Do not deploy them or put real names, accounts, or secrets in them.
- A change to the `channel` in `rust-toolchain.toml` needs a new `[manager] toolchain` and `toolchain_tree_sha256` in `dotfiles-manager.lock` in the same commit. `docs/bootstrap.md` gives the digest procedure. Then run `just check-shipped-toolchain`, which CI runs and `just check` does not. It needs Apple Silicon macOS and network access.
- Kaneo project DFM holds the backlog. A requirement is complete only when its acceptance checkbox in Kaneo is checked (`docs/checklist-state.md`). Task status, PR state, and `docs/roadmap.json` do not complete it.
- Commit messages use Conventional Commits, for example `fix(secrets): ...`. `main` accepts squash merges only.
