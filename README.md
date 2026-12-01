# dotfiles-manager

`dfm` binds one macOS machine to one profile, resolves an authoritative shared core plus explicitly selected modules, and publishes the result through approved, journaled changes. Licensed under the [MIT License](LICENSE).

## Status

The Rust CLI builds, installs in isolation with `scripts/bootstrap.sh`, and runs as `dfm`. The project, the lock file `dotfiles-manager.lock` and the data, cache, config and state directories keep the name `dotfiles-manager`. First delivery targets two native Apple Silicon macOS machines: the personal M5 and the work M3.

| Command | Purpose | Notes |
| --- | --- | --- |
| `dfm bind`, `dfm binding` | Record (or show) the profile, the machine identity and the checkout root. Every command that reads sources uses that root when `--root` is not given. | [bootstrap](docs/bootstrap.md) |
| `dfm explain <resource-or-target>` | Read-only. Print ownership, permitted changes, provenance and native precedence for one resource or output path. | [resolver](docs/resolver.md) |
| `dfm plan` | Read-only. Validate claims, topology and ownership, and print the typed plan with its digest. The text lists the `planned`, `blocked` and `held` rows and each `current` removal, and counts the rest; `--all` lists every row, and `--json` holds all of them. `--against <saved plan>` exits 3 when any input changed. | [planner](docs/planner.md) |
| `dfm apply` | Publish file links and generated files (`git-config/v1`, `text-fragments/v1`, and the `claude-settings/v1`, `codex-hooks/v1` and `omlx-model-settings/v1` merges). Remove outputs the manager owned before. | [apply](docs/apply.md), [adapters](docs/adapters.md) |
| `dfm doctor`, `dfm status` | Read-only. Report evidence-backed health of the binding, the state store, active trials, the resolved profile, the plan, each owned output, and each package and service from the read-only provider probes, with the PATH and observation time in the header. `--json` prints one document. | [doctor](docs/doctor.md) |
| `dfm secrets` | Render `op-template/v1` files through the 1Password CLI. A session gate runs before any write. No secret value or unsalted hash is printed or stored. | [secrets](docs/secrets.md) |
| `dfm packages` | Install missing `homebrew/v1`, `mise/v1`, `uv-tool/v1`, `git-checkout/v1`, `duckdb-extension/v1` and `script/v1` packages. Switching an installed uv tool to a different source requires `--allow-adopt`. `apt/v1` is probe-only. | [packages](docs/packages.md) |
| `dfm packages --update` | Upgrade each installed declared mise or uv tool to the newest version its provider resolves. Installed versions stay. An exact pin, a local build or a uv tool with a pinned source is kept. | [toolchains](docs/toolchains.md) |
| `dfm services` | Start declared `launchd-agent/v1`, `brew-service/v1` and `omlx-app/v1` services that the launcher does not hold. Restart only on `--restart` with `--allow-disruptive`. An unconfirmed request is `pending` (exit 5). | [lifecycle](docs/lifecycle.md) |
| `dfm trial <package>` | Try a tool without a module. Ask `homebrew/v1` and `mise/v1` which one can install it, record a baseline in `state/trials/`, then install it when no provider has it. With `--script <url>`, run an install script in a sandbox and record what it changed below HOME. | [trial](docs/trial.md) |
| `dfm adopt <trial-id> --module <module>` | Promote a trial into a module: copy the files the trial created or changed into the module's `home/`, append `fs-link/v1` blocks and the provider’s package declaration to its manifest, and update an existing Brewfile for Homebrew, scan them with `gitleaks`, replace the live files with dfm links and end the trial. Nothing is committed. | [adopt](docs/adopt.md) |
| `dfm purge <trial-id>` | End a trial: uninstall the package and dependency versions confirmed by its trial receipt (or the one version a later update left), remove the configuration and data paths that were absent before the trial, and remove the trial record; for a script trial, remove what its completed observation window saw created below HOME and print the rest as retained. A missing window retains all files. Anything that existed before the trial is kept. | [purge](docs/purge.md) |
| `dfm sync` | The one daily command, and the only one that runs without a digest. Fetch the sources that `dotfiles-manager.lock` declares into staging and plan four scopes: configuration, packages, secrets and services. Print the plans, fast-forward the checkouts, then run the scopes in that order. One sync receipt records the source revisions, approved digest and operations across the four scopes. A failed scope stops the later ones. Without a 1Password session the secrets are skipped, a blocked packages, secrets or services plan does not run, and an adoption or takeover without `--allow-adopt` is withheld; each is warned at the end of the output. A restart runs only on `--restart`. A new origin needs `--trust-origin` before any fetch. Then the updaters the profile declares run (agents, brew, cargo, checkouts, claude, codex, go, lefthook, mise, npm, opencode, rustup, side-channels, skills, uv), unless `--no-upgrade` is given. | [sync](docs/sync.md), [upgrade](docs/upgrade.md) |
| `dfm state check`, `recover`, `resolve` | Check the state store and settle journal entries that ended unknown. | [state](docs/state.md) |
| `dfm self-update` | Rebuild and install the manager from the HEAD (or `--commit`) of a local checkout through that commit's `scripts/bootstrap.sh`. It never pulls. | [bootstrap](docs/bootstrap.md#self-update) |

Approval rules of `apply`, `secrets`, `packages`, `services`, `trial`, `adopt` and `purge`:

- A run prints the plan and its digest. It changes nothing without `-y <digest>` (long form `--yes-plan`), and exits 3 (`E_APPROVAL_REQUIRED`).
- A plan that changes nothing needs no digest: `apply`, `secrets`, `packages` and `services` exit 0.
- A removal or a restart also needs `--allow-disruptive <operation-id>`. Adopting an existing file needs `--allow-adopt <operation-id>`.

Approval rules of `sync`, the daily command:

- A plain `dfm sync` needs no digest. It prints the plans and one sync digest for the sources and the four scope plans, then runs. Under the writer lock it plans again, and a plan that differs from the printed one refuses with `E_PLAN_STALE` before anything is published.
- `-y <sync digest>` is optional. It pins the run to the plan a `--preview` printed: a run whose plan has another digest refuses with `E_PLAN_STALE`.
- A removal of an output that the ledger proves the manager owns needs no flag.
- Three kinds of change never run on their own. A new origin needs `--trust-origin <origin>` before any fetch; that run grants it, prints the plan and stops (exit 3). An adoption or takeover of a file the manager does not own yet needs `--allow-adopt <operation-id>`: without it, that operation is withheld, the rest runs, and the warning at the end gives the flag. A restart of a running service needs `--restart <resource-id>`.

Rules for every command:

- `--preview` prints the plan and changes nothing.
- Exit codes: 0 ok, 1 failed, 2 usage, 3 blocked before mutation, 4 declined, 5 pending, 130 interrupted, 143 terminated. One exception: `dfm state recover` exits 3 while an entry stays open, after it journals the entries it settled ([state](docs/state.md)).

`dfm --help` prints the full command reference.

### Required workflows

The owner requires four workflows for first delivery on both machines, plus full replacement of the current dotfiles setup. [Workflow acceptance requirements](DESIGN.md#first-implementation-workflow-acceptance) define the end-to-end behavior. Read-only resolution and the 16 resolver cases do not satisfy them.

| Workflow | Requirement | State at HEAD |
| --- | --- | --- |
| Update | One preview and one approval update every eligible managed version: external module repositories, package and input pins, runtimes, plugins and extensions, skills and native applications. Holds, failures and pending native updates are accounted for. | `dfm sync`: after its four scopes it runs the updaters the profile declares, from a fixed set that covers the native tools, Homebrew, mise, rustup, uv tools, global npm packages, skills and the agent registry (owner decision 2026-11-05: one command, no `dfm update`). Preview shows Homebrew and mise candidates when their read-only queries succeed. Automation can use `--strict-upgrade` to detect incomplete updates. `dfm packages --update` rolls declared mise and uv tools. `dfm self-update` rebuilds the manager. |
| Sync | Pull the declared GitHub configuration and module revisions, validate them and apply them in one invocation. Local work is kept. Then the updaters the profile declares upgrade the tools (`--no-upgrade` skips them). | `dfm sync` |
| Try, adopt, purge | Test a tool without a module, keep a recoverable baseline, then promote its declarations or clean up only what the trial added. | `dfm trial`, `dfm adopt` (DFM-33) and `dfm purge` (DFM-34) are built. |
| Doctor | A read-only table of tool and resource health: wanted, installed and selected versions, executable and config paths, ownership, drift and findings, with per-tool detail and `--json`. See the [doctor contract](DESIGN.md#doctor-read-only-machine-diagnostics). | `dfm doctor` reports the binding, state, active trials, plan and owned outputs, and each package (provider, installed version, the executable PATH selects and its links) and service (launcher state) from the read-only probes. It runs no executable found on PATH, resolves no shim's version, compares no wanted version and selects no single component. |

`crates/cli/tests/workflows.rs` runs the four workflows end to end through the built `dfm` binary in one isolated HOME. It uses a public and a private `file://` remote and provider look-alikes, so it needs no network, real provider or vault. One test runs the sequence sync, update, trial, adopt, purge and doctor, and checks that the private bytes and the rendered secret never reach command output, the state directory or the public remote. The other tests show that `plan`, `explain`, `doctor` and `status` start no network program and change nothing. They also show that an unknown required observation and a module path outside the bundle block the plan, and that a public profile resolves without the private source. Without an approval, no command waits for input or changes the machine. A missing vault session or provider is reported and nothing is forged. `crates/cli/tests/services.rs` shows that a pending service start stays pending in doctor and in the next plan.

The merge adapters are `claude-settings/v1`, `codex-hooks/v1` and `omlx-model-settings/v1` ([adapters](docs/adapters.md)).

Native evidence on the personal M5 (receipts in `~/.local/state/dotfiles-manager/state/receipts/`):

- `apply` ended `ok` on 2026-10-16, 10-17, 10-18, 10-22 (three runs) and 10-23. The runs published `fs-link/v1` and `text-fragments/v1` outputs and ran the `claude-settings/v1` merge of `~/.claude/settings.json`. The ledger holds the co-owned record of that file.
- `secrets` ended `ok` on 2026-10-18 and rendered one `op-template/v1` output.
- No receipt on the M5 exists for `packages`, `services` or `trial`, and no receipt contains a `git-config/v1` operation. A run that changes nothing writes no receipt, so this does not prove that those commands never ran.

### Scope limits

The Intel i9 stays with the homelab repository and GNU Stow. The Linux, homelab and server examples are illustrative schema fixtures, not supported targets or migration promises. Future Linux and desktop Mac (Mac Studio, Mac Mini) use only constrains the design: no OS-bound core semantics, no mandatory GUI, and no hard-coded model or prefix paths. It adds no platform implementation, portability framework or delivery gate.

## Install and bind

The [first-run runbook](docs/first-run.md) is the shortest safe path to a first live `apply`. It starts with placing the pinned toolchain, which `install` requires. [Bootstrap and binding](docs/bootstrap.md) documents every check, upgrade, rollback and removal.

To write a reusable module and select it in profiles, follow the [authoring walkthrough](docs/authoring.md). It runs against the synthetic fixtures in `examples/` and an isolated HOME.

```sh
/bin/sh scripts/bootstrap.sh install --source "$PWD"   # builds the checkout's HEAD; --commit <sha> picks another
dfm bind --profile <profile.toml> --machine-id <id>     # root: the nearest directory above the profile that holds .git
dfm plan
dfm apply                                               # prints the plan and its digest
dfm apply -y <digest>
dfm self-update --source "$PWD"                         # later reinstalls; after the first run, plain dfm self-update
```

Shell completions: add `source <(dfm completions zsh)` to `~/.zshrc` after `compinit`. Sourcing at shell start keeps the completions in step with the installed binary after each `self-update`, with no file to refresh. `dfm completions` also prints `bash`, `fish`, `elvish` and `powershell` scripts.

## Check the repository

Install the Git hooks once per clone with `lefthook install`. The checks need Git, Bash, Lefthook, uv, `shellcheck` and the Rust toolchain pinned in `rust-toolchain.toml`. `just` is optional.

```sh
just check            # the full gate (just check-all is the same)
just check-fixtures   # documentation fixtures only
just check-scripts    # Ruff, shell syntax, shellcheck, staged-gate regression test
just check-style      # cargo fmt --check, cargo clippy -D warnings
just check-tests      # cargo test, network install tests included
just check-network    # the network install tests alone
just check-shipped-toolchain  # verify the committed lock with a clean Apple Silicon Rust install
just check-commit     # what the commit hook runs, on the working tree
uv run scripts/check_examples.py   # the fixture checker without just
```

`scripts/check_all.sh` is the single gate for the hooks, `just` and CI. Its steps are `fixtures`, `scripts`, `rust-style`, `rust-tests` and `network-tests`; `rust-tests` runs `network-tests` itself.

- **Commit hook:** runs `fixtures`, `scripts` and `rust-style` on a temporary copy of the staged files. It does not run `cargo test` and does not modify or restage files.
- **Push hook:** runs `rust-tests` on each pushed tip that the remote does not have, in its own tree written with `git checkout-index`. Commits below a tip are not tested, because the tip supersedes them. A push of tips the remote already has, or a branch deletion, tests nothing.
- Both hooks build into `target/gate`, so a hook never waits for a build in `target`.

Environment variables of the gate:

- The gate runs `cargo test --locked --features dfm-cli/test-isolation`. The CLI and differential test targets need that feature; a plain `cargo test` skips them.
- The install tests need crates.io, so they are `#[ignore]`d and `network-tests` runs them with `-- --ignored`. `DFM_SKIP_NETWORK_TESTS=1` skips it and prints `SKIPPED: network install test`. `DFM_NETWORK_THREADS` sets how many run at once (default 4).
- `DFM_TEST_ARCHIVE` and `DFM_TEST_PARTITION` are for hosted CI. The `rust-archive` step builds the test set once into a [cargo-nextest](https://nexte.st) archive and runs the doc tests. With `DFM_TEST_ARCHIVE` set, `rust-tests` and `network-tests` run the part `DFM_TEST_PARTITION` of that archive instead of `cargo test`: `solo` runs only the release-graph gate test, and a nextest partition such as `hash:2/9` (the test jobs) or `count:2/5` (the install-test jobs) runs its share of every other test. Each test then runs in its own process. Local runs do not need nextest.
- The `scripts` step fails when `shellcheck` is missing. `DFM_SKIP_SHELLCHECK=1` skips it and prints `SKIPPED: shellcheck`.

### Fixture checker

`scripts/check_examples.py` uses Python 3.14 and the standard library. It checks TOML syntax, document shapes, local references, source containment, resource IDs, policy pointers and acceptance-fixture structure. It reports 20 manifests, 10 modules and 16 acceptance-case definitions, rejects nine malformed variants and accepts one profile without overrides. It does not run composition, evaluate the case expectations, contact package managers or vaults, or touch a live HOME. `cargo test -p dfm-cli --test resolver` executes the 16 cases against in-memory copies.

### Hosted CI

[Contract CI](.github/workflows/contract-check.yml) runs `scripts/check_all.sh` in stages and gates merge: branch protection on `main` requires its `gate` job. A pull request runs fixtures and scripts on Linux, and Rust style and the Rust tests on macOS. When a bootstrap input changes, the build job also installs the official default-profile Apple Silicon toolchain in a temporary rustup home and verifies the committed `dotfiles-manager.lock` with the bootstrap controls. A change to that lock selects the build and install jobs. The Rust tests compile once: one job builds every test binary into a cargo-nextest archive (pinned version, checked against a recorded SHA-256), and five test jobs and five install-test jobs each run parts of it without compiling. One test job runs the gate test that builds the workspace in release mode, because that build uses the whole runner, and then one ninth of the other tests; the other four test jobs run two ninths each. The install tests still build the manager from source through `bootstrap.sh`, because that build is what they test. The Rust jobs run only when a Rust input changed, and the install tests only when a bootstrap input changed. A new push to a pull request cancels its older run. A push to `main` (a squash merge) runs the same changed-path selection as a pull request; a push of several commits, the daily scheduled run and a manual run run every step. The `gate` job passes when every job passed or was skipped. No check runs a manager workflow against a live HOME or proves behavior on a native device.

## Documentation

- [Design contract](DESIGN.md): requirements, manifest semantics, lifecycle and migration boundaries.
- [Repo map](docs/repo-map-v7.html): a generated HTML page of the crates, the command flows and the recovery flows. It is a snapshot from 2026-10-25 that predates the sync upgrades, adopt and purge, so it shows them as not built. Open the file in a browser.
- [Delivery roadmap](docs/roadmap.json) and [review record](docs/roadmap-review.md): M5 and M3 task contracts and evidence gates. Kaneo DFM is the authoritative backlog.
- [Checklist completion contract](docs/checklist-state.md): live Kaneo acceptance checkboxes are the sole completion state.
- [Inventory classification](INVENTORY.md) and [generated-dotfiles audit](docs/generated-dotfiles-audit.md): the existing dotfiles sorted into invariants, defaults, modules and unmanaged state.
- [Example profiles](examples/profiles/), the [public example bundle](examples/base/bundle.toml) (mandatory core and reusable modules), the [synthetic external bundle](examples/external/bundle.toml) (a module the public bundle does not reference) and the [resolver acceptance cases](examples/cases.toml).

All names, account references and external configuration in the examples are synthetic. The examples show the format. They are not a migration of the existing dotfiles and must not be deployed.
