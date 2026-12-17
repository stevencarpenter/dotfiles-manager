# Packages

The `homebrew/v1`, `mise/v1`, `uv-tool/v1`, `apt/v1`, `git-checkout/v1`, `duckdb-extension/v1` and `script/v1` package adapters and the `packages` command. The rolling update (`packages --update`) is in [docs/toolchains.md](toolchains.md). This document describes the behavior at HEAD.

| Part | Location |
| --- | --- |
| `Scope::Packages`, `PackageState`, `Action::Install` and the package decision (`Planner::package`) | `crates/model/src/plan/` |
| Probes, the other-owner check and installs | `crates/cli/src/adapters/package.rs` |
| The `script/v1` declaration, probe and install | `crates/cli/src/adapters/script.rs`, with the download, environment, sandbox profile and confined run of `crates/cli/src/sandbox.rs` |
| `Generator::installs`, `Generator::probe`, `Generator::install` | `crates/engine/src/generate.rs` |
| Execution (`try_install`: re-probe, intent, install, re-probe, outcome) | `crates/engine/src/apply.rs` |
| `packages` command (`apply` over the packages scope) | `crates/cli/src/apply_cmd.rs`, `crates/cli/src/lib.rs` |
| Tests with `brew`, `mise` and `dpkg-query` look-alikes | `crates/cli/tests/packages.rs` |
| `script/v1` tests with the `curl` look-alike and the real `sandbox-exec` | `crates/cli/tests/trial_script.rs` |

Providers run through the bounded runner (docs/secrets.md, "How `op` is run").

The resolver rejects two declarations for the same provider package. It compares normalized uv names, effective mise selectors, and the possible official formula and cask for a bare Homebrew name. Distinct explicit mise selectors and distinct qualified Homebrew formula and cask names remain available.

## The command

```
dfm packages [--root <dir>] [--preview] [--all] [-y|--yes-plan <digest>] [--update] [--allow-adopt <operation-id>]
```

`packages` is `apply` over the packages scope. Every `package` resource is planned. Every other resource is `not_in_scope` ("link is configuration, outside a packages plan"). `--root` defaults to the root the binding records.

Planning needs each provider's installed-state listing, so `packages` probes the providers read-only before it plans. The plan builder gets the answers. Nothing in `plan_cmd.rs` starts a process, and a gate test keeps it so. `plan` and `apply` list packages as `not_in_scope`. `doctor` uses the same package probes to report the installed state.

Order of one run:

1. The signal handlers go in.
2. Resolve, probe, plan and print.
3. The gates that need no write.
4. Without `--yes-plan`: exit 3 (`E_APPROVAL_REQUIRED`). A plan where every package is `current` and the journal has no open entry needs no digest: it prints `nothing to change: no approval needed` and exits 0 (docs/apply.md, step 4).
5. The writer lock and the second plan. The probes run again.
6. One operation per package, then the receipt (`command = packages`) and the report.

## The adapters

A package value has these fields:

- `name`: the package as the provider names it. Letters, digits, `.`, `_`, `-`, `+`, `@`, `/`, `:`, not starting with `-`, at most 128 characters. A bad name is `E_MANIFEST_INVALID`.
- `update_policy`: optional, and only `rolling`. A package has no hold: dfm rolls every package manager (owner decision of 2026-11-30). `rolling` is accepted because manifests for earlier builds, which require the field, carry it. For the same reason `dfm adopt` still writes it (docs/adopt.md). Any other value, `hold` and `native-request` included, is `E_MANIFEST_INVALID` with the fix `delete the update_policy line`, in plain `packages` and under `--update`.
- `downgrade`: optional, kept as data.

Names:

- A tap-qualified Homebrew name (`homebrew/core/atuin`) is probed by its short name, the rack Homebrew keeps it under. Its tap is checked in the install receipt. Only an official package is installed (see "Homebrew dependencies and trust").
- A mise `tool@version` is listed by its tool name. It counts as installed when an installed version is the declared one or extends it by whole components: `node@20` matches `20.20.2` and not `2.1.0`.
- A backend-qualified mise name (`<backend>:<tool>`) fetches from its backend. When the bound checkout declares it, nothing changes. When a nested source of the lock declares it or changes its `name`, a missing or rolling tool needs a grant: `github:o/r` and `ubi:o/r` need one for `https://github.com/o/r`, and `npm:<name>` needs one for `npm:<name>` (the `@<version>` after the tool is not part of the identity). That version must be `latest` or a plain version (`[0-9A-Za-z][0-9A-Za-z.+-]*`); an npm alias (`npm:x@npm:y`), a git or URL spec, or any other text would fetch another source than the grant names, and is `E_SOURCE_UNTRUSTED`. An `npm:` tool from a nested source installs with `npm_config_registry` and each `npm_config_@<scope>:registry` set to `https://registry.npmjs.org/`, as the `npm` updater does. Without it the row is `blocked` with `E_SOURCE_UNTRUSTED` and the `--trust-origin` command, at plan time, under `--update` and again under the writer lock. Any other backend, and a `github:` or `ubi:` name that is not the `owner/repo` shorthand (such as `github:npm:x`), is `E_SOURCE_UNTRUSTED` when the bound checkout does not declare it: "is not declared by the bound checkout, so it may be only a registry name or a github:, ubi: or npm: tool". A registry name needs no grant (docs/sync.md, "Source identities").
- A mise selector only mise can resolve (`latest`, `lts`, `lts-*`, `lts/*`, `sub-*`, `ref:`, `path:`, `prefix:`, `system`) is `E_MANIFEST_INVALID`. The probe runs without the network and cannot tell whether such a version is installed.
- A `uv-tool/v1` name is a package-index name. A Git, path or URL source, or a version, in `name` is `E_MANIFEST_INVALID` (docs/toolchains.md). A source goes in the optional `source` field. A source that the bound checkout declares needs no grant. A git source that a nested source of the lock declares or changes needs a grant for its repository, else the row is `blocked` with `E_SOURCE_UNTRUSTED` and the `--trust-origin` command; a `path:` source from a nested source is `E_MANIFEST_INVALID` (docs/sync.md, "Source identities"). It takes one of three forms:
  - `git+https://<repository>`, the rolling form. It installs the default branch with `uv tool install "<name> @ git+https://<repository>"`. A receipt whose requirement for the declared name has a `git` url equal to `https://<repository>` as declared (compared as text: a `.git` suffix, a trailing `/` or a change of case is another source) and no `?rev=` is installed. A receipt of that url at a `?rev=` is a source switch, because `uv tool upgrade` keeps a recorded tag or commit and the tool would never roll. When that receipt also records install options (`[tool.options]`), the plan cannot show them, so the row is `E_PROBE_FAILED` and names the reinstall command: `uv tool install --force "<name> @ git+https://<repository>"`. Under `--update` a `rolling` tool in this form is upgraded with `uv tool upgrade <name>`, as an index tool is.
  - `git+https://<repository>@<rev>`. The rev is a tag shaped like a version (`1.2.3`, `v1.2.3`, `2026.11.11`) or a 40-character lowercase hex commit. A branch is `E_MANIFEST_INVALID`; use the rolling form to follow a branch. The manager does not ask the remote whether a version-shaped ref is a tag. A receipt must name exactly `<repository>?rev=<rev>`, and `--update` holds the tool.
  - `path:<dir>`. The directory, resolved through links, must be inside the bound checkout. A path outside it is `E_MANIFEST_INVALID`.

A missing package needs an install. Switching an existing uv tool to a different source can change its installed version. The plan shows the old source and version and the declared source. A switch needs `--allow-adopt <operation-id>`. A direct `packages` run also needs the plan digest.

| Adapter | Probe (read-only, 60 s) | Installed when | Install (30 min) |
| --- | --- | --- | --- |
| `homebrew/v1` | `brew --cellar` and `brew --caskroom`, then the version directories under `<Cellar or Caskroom>/<short name>`. No formula or cask file is loaded, so a tap's code never runs before approval, and a cask is found as a cask. | A version directory under the rack (`.metadata` and other dot entries skipped). For a tap-qualified name, every install receipt (`<keg>/INSTALL_RECEIPT.json`, or the cask's `.metadata/INSTALL_RECEIPT.json`) must name that tap in `source.tap`, else another owner (`E_CONFLICT`). An unreadable receipt is `E_PROBE_FAILED`. A bare name accepts any tap. | `brew install homebrew/core/<name>` for a formula, `brew install --cask <name>` for a cask. Official packages only. |
| `mise/v1` | `mise ls --installed --json <tool>`. JSON, because the table truncates a long tool name. | Exit 0 and a JSON array with an installed `version` that matches. `[]` is missing. Any other answer is `E_PROBE_FAILED`. | `mise install <tool>@latest` for a bare name, `mise install <tool>@<version>` for a declared `tool@version`. The selector is always sent, because `mise install <tool>` installs only the version mise's configuration requests, and that configuration is hidden. |
| `uv-tool/v1` | `uv tool list` for index tools. For a declared source, read `~/.local/share/uv/tools/<name>/uv-receipt.toml` (regular file, at most 1 MiB). If no receipt matches the source, check the listing before planning an install or switch. | The index tool appears as `<name> v<version>`. For a declared source, the receipt must match the declared repository and requested revision, or the canonical directory. Unreadable or unknown installed sources and conflicting evidence block the operation. | `uv tool install <name>` for an index tool. A source install uses `uv tool install "<name> @ <source-url>"`. A checkout path becomes a file URL. uv checks the package name and protects unrelated executables. |
| `git-checkout/v1` | `git -C <path> config --get remote.origin.url` and `git -C <path> rev-parse --short HEAD`. Local only, no network. `GIT_CEILING_DIRECTORIES` is the path's parent, so git never reads an enclosing repository. | `<path>` has a `.git` and its origin has the same source identity as `url`. The version is the short HEAD. No path is missing. Any other path, a checkout of another repository, or a checkout whose HEAD does not resolve (no commit) is another owner. | Clone into an absent child of a new private sibling directory. Publish the clone at `<HOME>/<path>` with an exclusive rename. |
| `duckdb-extension/v1` | `mise exec -- duckdb -init /dev/null -noheader -csv -c "SELECT 'v:' \|\| coalesce(extension_version, '') FROM duckdb_extensions() WHERE (extension_name = '<name>' OR list_contains(aliases, '<name>')) AND installed;"`. An in-memory database; nothing is written. | One `v:<version>` line. No line is missing. A missing `mise` or `duckdb`, or any other answer, is `E_PROBE_FAILED` with the tool named. | `mise exec -- duckdb -init /dev/null -noheader -csv -c "INSTALL <name>;"` |
| `apt/v1` | `dpkg-query -W -f=${Status} <name>` | Exit 0 and `install ok installed` | None. Installing needs root, and a HOME adapter never escalates. A missing apt package is a blocker, `E_PRIVILEGE_UNSUPPORTED`, with the command to run by hand. |

Provider environment (the variables reach only the manager's child):

- `brew`: `HOMEBREW_NO_AUTO_UPDATE=1`, `HOMEBREW_NO_ANALYTICS=1`, `HOMEBREW_NO_ENV_HINTS=1`, `HOMEBREW_NO_INSTALL_CLEANUP=1`, `HOMEBREW_NO_INSTALL_UPGRADE=1`, `HOMEBREW_NO_INSTALLED_DEPENDENTS_CHECK=1`. An install upgrades neither the formula nor its installed dependents.
- `mise`: `MISE_YES=1`, `MISE_NOT_FOUND_AUTO_INSTALL=false`, `MISE_NO_CONFIG=1`. No config file is loaded, because config evaluation can run hooks, env sources and remote includes. The install uses the same variables, so no config hook (`postinstall`) runs.
- `uv`: `UV_NO_CONFIG=1`, `UV_NO_PROGRESS=1`, and `UV_PYTHON_DOWNLOADS=never`. The probe also sets `UV_OFFLINE=1` and `UV_NO_CACHE=1` to avoid network access and persistent cache writes.

A probe that cannot run (program not found or failed its checks), times out, or answers in a shape the adapter does not know is `Unknown` with a reason. The plan gets a blocker, `E_PROBE_FAILED`, exit 3: unknown support fails closed. The same code applies when the probe under the lock cannot answer.

### One owner

When the declared provider does not list the package, the adapter looks for an executable named like the package's short name (`atuin` for `homebrew/core/atuin`, `node` for `node@20`). It uses `stat` calls only (the entry, then what a link points to). It looks in the other prefixes a package can come from:

- the other search-path directories, less `/usr/bin`, `/bin`, `/usr/sbin` and `/sbin` (macOS system tools, which no package owns or replaces);
- `~/.nix-profile/bin` and `/nix/var/nix/profiles/default/bin`;
- `~/.local/bin` and `~/.cargo/bin`;
- the mise shim directory `~/.local/share/mise/shims`.

The declared provider's own directories are skipped by path component (`homebrew`) or exact path (the mise shims), never by substring. For uv, only a link at `~/.local/bin/<name>` into `~/.local/share/uv/tools` is uv's own. A hit is `E_CONFLICT`: "installed by another owner; a declared owner is not permission to replace it". A directory that cannot be examined makes the state `Unknown` (`E_PROBE_FAILED`), so the check fails closed.

The check compares the package name with the executable name. A package whose binary has another name (`ripgrep` installs `rg`) is not caught. The provider's own listing is still authoritative for what it installed.

### Homebrew dependencies and trust

`brew install` installs a formula's missing dependencies and upgrades outdated installed ones. The probe asks brew from local data only (auto-update off, no download):

1. `brew deps <name>`, then the Cellar racks of those dependencies.
2. One `brew ruby` call that asks whether brew would pour a bottle for the package and each missing dependency (`Formula#bottle && pour_bottle?`). The bottle may be one for an older macOS, and a pour condition such as `clt_installed` counts when it holds.
3. `brew outdated --json=v2 <installed deps>`.

Results:

- Missing dependencies are listed in the plan and installed with the package.
- A package or missing dependency that brew would not pour as a bottle blocks the plan (`E_PLATFORM_UNSUPPORTED`). A source build adds build-time and implicit dependencies that `brew deps` does not list.
- An outdated installed dependency blocks the plan (`E_CONFLICT`, fix: upgrade it yourself).

These calls load the formula's Ruby file, which for a non-official tap is third-party code. So they run only for an official name: one that `brew formulae` or `brew casks` prints bare, or `homebrew/core/<name>` and `homebrew/cask/<name>`. Any other missing package blocks the plan (`E_SOURCE_UNTRUSTED`, fix: install it by hand). Every later call, the install included, names the package in the namespace that matched (`homebrew/core/<name>` or `--cask <name>`) and its dependencies as `homebrew/core/<dep>`. Brew therefore cannot resolve the same short name to a tap's formula. The install checks the name again before it runs. `brew install --dry-run` is not used, because it downloads manifests. The mise and uv adapters have no dependency listing.

### Git checkouts

A `git-checkout/v1` resource clones one git repository to a path under HOME. Its fields are `url` (required), `path` (required, relative to HOME), `branch` (optional) and `update_policy` (optional).

- `url` is `https://<host>/<path>`, `ssh://git@<host>/<path>` or `git@<host>:<path>`. A local path, a `file://` URL, an `owner/repo` shorthand and userinfo other than `git@` are `E_MANIFEST_INVALID`. So is a `branch` with whitespace, a leading `-` or `..`.
- The probe compares the source identity of `url` with that of the checkout's `remote.origin.url`. A path that is not a git checkout, or a checkout of another repository, is another owner: `E_CONFLICT`, and nothing is written. The fix reads `move or remove ~/<path>, or point the declaration at the repository it holds`.
- The install runs `git clone [--branch <branch>] -- <url> <temporary>` with the runner's base environment (`PATH`, `HOME`, `LANG=C`) and `GIT_TERMINAL_PROMPT=0`. When the manager's own environment has `SSH_AUTH_SOCK`, the clone gets it too, so a key held only in an ssh-agent can clone. No other variable passes through. The URL is passed as declared. The clone runs inside a newly created private sibling directory. Publication refuses an existing destination, including an empty directory created during the clone. Cleanup removes the staging directory created by that invocation. An interrupted run can leave a private directory for manual inspection.
- `branch` matters only at clone time. The checkout then follows the branch its clone tracks.
- `update_policy` is `rolling` (the default when absent), `hold` or `native-request`. Another value is `E_MANIFEST_INVALID`. With `hold` or `native-request` the `checkouts` step of `dfm sync` never pulls the checkout: `native-request` is for a tool that pulls its own checkout (docs/upgrade.md). The packages scope still clones a missing checkout whatever the policy.
- `path` claims the checkout directory. A checkout and a file cannot claim the same path (compared without case). Two checkouts at one path (compared without case), or one checkout inside another, are `E_TARGET_COLLISION` at resolve time. A checkout below a directory link, or below any other resource's output, resolves: `~/.config/tmux/plugins/tpm` under a linked `~/.config/tmux` is the usual case, and the `checkouts` step allows it only where the source checkout's git ignores the path (docs/upgrade.md).
- The plan applies the same rule. A checkout path at or above the bound checkout or a nested source checkout, or inside one whose git does not ignore it, is `E_MANIFEST_INVALID` with the note `<id>: <path> is a dotfiles source checkout; sync updates it`, and nothing is cloned. During `sync` the ignore rules are read from the staged copy, the tree the run publishes. The install checks the rule again.
- A checkout that the bound checkout declares needs no grant (owner decision 2026-11-12). A checkout that a nested source of the lock declares, or whose `url` such a source changes, is cloned only with a grant for its url; without one its row is `blocked` with `E_SOURCE_UNTRUSTED` and the `--trust-origin` command (docs/sync.md, "Source identities"). The packages scope only clones a missing checkout and never pulls. The `checkouts` step fast-forwards it.

### DuckDB extensions

A `duckdb-extension/v1` resource installs one DuckDB extension from DuckDB's own extension repository. Its one field is `name` (required).

- `name` goes into a SQL statement, so it must be lower-case ASCII letters, digits or `_`, at most 64 characters, as DuckDB lists its extensions. Anything else is `E_MANIFEST_INVALID`, and DuckDB does not run.
- The probe matches `name` against the extension's name and its aliases. `sqlite` is an alias of `sqlite_scanner`, and `INSTALL sqlite` installs `sqlite_scanner`, so a declaration by the alias is current once it is installed.
- `duckdb` is a mise tool, so every call runs `mise exec -- duckdb`, as the `go` updater runs `go`. mise reads its global configuration to find the tool. So `MISE_NO_CONFIG=1`, which the `mise/v1` probe sets, cannot be set here: without the configuration mise has no DuckDB version to run. The file is the live `~/.config/mise/config.toml`, which a `mise activate` shell already evaluates at every prompt, so the probe adds no new evaluation of it (an accepted residual risk, docs/sync.md). `MISE_EXEC_AUTO_INSTALL=false` and `MISE_NOT_FOUND_AUTO_INSTALL=false` keep the probe read-only: a missing DuckDB is not installed.
- Every call sets `DUCKDB_AGENT_MODE=0`. DuckDB 2 changes its behavior when it sees an agent's variables. `-init /dev/null` skips `~/.duckdbrc`.
- DuckDB's extension repository is the tool's own owner, as Homebrew's is for `brew`, so no grant is needed (`SOURCE_ADAPTERS`).
- DuckDB keeps extensions per DuckDB version. After a DuckDB upgrade the probe finds the extension missing, and the next sync installs it again.
- `packages --update` does not update an extension. An installed extension stays `current`.

### Script declarations

A `script/v1` resource is a tool that installs only through its own script, written by `dfm adopt` from a script trial (docs/adopt.md, "Script trials", DFM-83). The tool owns its upgrades: dfm never runs the script again for a present binary.

```toml
[[resources]]
id = "boat"
kind = "package"
adapter = "script/v1"
[resources.value]
url = "https://boat.dev/install"
effective_url = "https://boat.dev/install"
shell = "sh"
args = ["--quiet"]
binary = ".local/bin/boat"
[resources.value.env]
BOAT_NO_UPDATE = "1"
```

The resolver checks the field types and that `binary` is a HOME-relative path (the `HomePath` rule). The adapter checks the rest when it probes; a bad value is `E_MANIFEST_INVALID`, a blocker, as for a bad package name:

- `url` and `effective_url`: `https://` with a host, no space or control character, at most 2048 bytes.
- `shell`: `sh`, `bash` or `zsh`.
- `args`: optional strings without a control character.
- `env_from`: optional list of names from an adopted trial. For each name, export `DFM_SCRIPT_ENV_<NAME>` to the dfm invocation on the destination machine. The installer receives the value under `<NAME>`. A missing value blocks installation before the script fetch. A present binary needs no value. The install uses the value supplied at execution.
- `env`: optional literal values for explicitly authored non-sensitive settings. A name matches `[A-Za-z_][A-Za-z0-9_]*` and is not one the run fixes (`HOME`, `PATH`, `TMPDIR` and the others of docs/trial.md, "The script's environment"). A value holds no control character other than a tab.

The probe and the install:

| State | When | Plan row |
| --- | --- | --- |
| `Installed` | `~/<binary>` is a regular file with the owner's execute bit, through links. Nothing is fetched or run. | `current` |
| `Held` | The same, under `packages --update`: the tool owns its upgrades. | `held` |
| `Ungranted` | The binary is missing and `state/grants.json` has no `script:<url>` grant (docs/sync.md, "Source identities"). Nothing is fetched. | `blocked`, `E_SOURCE_UNTRUSTED`, fix `dfm sync --trust-origin 'script:<url>'` |
| `Missing` | The binary is missing and the grant exists. A plan, a preview and `doctor` fetch nothing and write nothing. | `install`, planned (`doctor`: `D_PLAN_PENDING`) |

Only the approved run fetches, once, under the writer lock. The engine's probe before the install runs the trial's curl rule (`-q`, `https` only also after redirects, 1 MiB, `/usr/bin` first) and keeps the bytes in memory; the temporary download is removed and the trial's URL-keyed cache entry is never read or written. A fetch that fails the `https` check or ends at another URL than `effective_url` is `Unofficial`: the engine blocks the row as a stale plan (`E_PLAN_STALE`), the detail names both URLs, and nothing runs. Otherwise the install runs:

1. The fetched bytes of this run are taken (the postcondition probe then only checks the binary), and the grant is checked again.
2. The environment is the trial's rule (docs/trial.md, "The script's environment") with the declared `env`, without `TERM`.
3. The sandbox profile is the trial's, from the ledger as it is now, and `sandbox-exec` passes its dry run.
4. The tracked-file guard takes its snapshot of the bound checkout and its nested checkouts.
5. `/bin/<shell>` runs a private copy of the bytes (`<cache>/scripts/run-sync-<url hash>-<pid>`) with `args`, in a fresh directory under `TMPDIR`, without a terminal: standard input is `/dev/null` in a new session, so a script that reads `/dev/tty` fails. The limit is one hour.
6. A nonzero exit, a signal or a tracked change fails the row. The run copy and the work directory are removed in every case.
7. The engine probes again: the binary must exist and be executable, else the row is `failed`.

The install writes no trial record. The journal intent and outcome and the receipt row are the packages scope's own (see "One operation"). The script's output is inherited, as in the trial. A write to a path the sandbox denies (a dfm link, an adopted configuration file, the dotfiles checkout) fails the script, and the row fails.

`doctor` reads `grants.json` and fetches nothing: a missing binary without a grant is an `E_SOURCE_UNTRUSTED` row whose fix is the `--trust-origin` command, and with a grant a `D_PLAN_PENDING` row, "Run dfm sync, which installs it". Each declaration also gets a `binary` row (docs/doctor.md, "Script binaries").

## One operation

1. **Plan time.** The probe runs. The operation id is `<resource>@package`. It has no path, no mode and no ledger entry.
   - `Installed(version)`: `current`, "name is installed by homebrew/v1 (version)".
   - `Missing(deps)`: `install`, planned, with the precondition `probe:<adapter>:<name> = missing`, or `missing:with=<dep>,...` when the install adds dependencies. The effect names them, so the approved digest covers them.
   - `Upgrades(deps)`: a blocker, `E_CONFLICT`, because the install would upgrade installed dependencies.
   - `SourceBuild(names)`: a blocker, `E_PLATFORM_UNSUPPORTED`.
   - `Unofficial(why)`: a blocker, `E_SOURCE_UNTRUSTED`.
   - `OtherOwner(why)`: a blocker, `E_CONFLICT`. `Unsupported(why)` (apt): `E_PRIVILEGE_UNSUPPORTED`. `Unknown(why)`: `E_PROBE_FAILED`. Each has fix text.
2. **Apply.** The probe runs again under the lock. `Installed` is now `current`. `Missing` with the planned dependencies or a subset of them goes on, because an earlier install in the same run can add a shared dependency. Anything else blocks with `E_PLAN_STALE`. Then the stop check, the `intent` entry (no recovery output), the install, a third probe as the postcondition (`Installed`, else `failed`), and the `done` or `failed` entry. No ledger entry is written: a package is not an owned file, and removal is not planned (DESIGN.md section 8: no uninstall by inference).
3. **Receipt.** Class `normal`, status `updated`, `current` or `failed`, no fingerprints, no owned outputs, no reload.

**Interrupted install.** The intent has no path, so recovery cannot probe it. The resource blocks with `E_OP_INTERRUPTED` until `state resolve <journal-id> --as failed`, even when the provider lists it as installed. The next `packages` run probes and installs only if the package is missing. The same rule applies to a rolling upgrade (docs/toolchains.md), a trial install (docs/trial.md) and a service action (docs/lifecycle.md).

## Decisions

| Question | Choice |
| --- | --- |
| Command shape | A separate `packages` command. `sync` runs it without `--update` as its second scope (docs/sync.md). |
| Versions and pins | Not read and not written. The value schema has no version field and the source lock has no package pin. Install means "make present". |
| Probes at plan time | `packages` runs them before it plans. The read-only commands do not. Fixture tests against look-alikes verify the listings. `brew list --versions` (plain and tap-qualified) and `mise ls --installed` were run by hand against the real tools once. |
| `apt/v1` | Probe only. No privileged adapter exists. The binary runs only on macOS, where `dpkg-query` does not exist, so an apt resource in a plan is `E_PROBE_FAILED`. |
| Owner check | By executable name only (see "One owner"). |

## Known limits

- **Rerun cost.** Every `packages` run probes every package twice (plan and locked re-plan). A missing package is probed twice more (before and after its install). Homebrew's listing takes about a second. A missing formula adds local brew calls for the official check and its dependencies (`formulae`, `casks`, `deps`, `--cellar`, `--caskroom`, `ruby`, `outdated`).
- **Dependency freshness.** `brew outdated` compares with Homebrew's local formula data. With auto-update off, a dependency is outdated only relative to the last `brew update` the owner ran.
- **No update here.** The packages scope leaves an installed package at its installed version. `packages --update` (docs/toolchains.md) upgrades rolling mise and uv tools. `dfm sync` runs the profile's declared updaters after the scopes, `brew` among them, which upgrades every outdated formula and cask (docs/upgrade.md).
- **Signals.** A stop request during an install ends the provider. A half-installed package is the provider's state. The operation is `failed`, and the next run probes again. A stop that cuts off the postcondition probe is reported as the stop (exit 130 or 143), and the journal says the install may have completed. A stop seen right after the pre-install probe starts nothing.
- **Script bytes.** The approved digest does not cover the script bytes, and a preview cannot see a redirect: the grant is the trust, and the redirect check runs on the one fetch under the lock, whose bytes the install runs.
- **Script ledger snapshot.** The install builds the sandbox profile from the ledger as it reads before the install. A link that the configuration scope of the same `sync` records is in the bound checkout, which the profile denies as a tree.
- **Evidence scope.** Tests use the `test-isolation` build and `brew`, `mise` and `dpkg-query` look-alikes (`crates/cli/tests/packages.rs`); the `uv` look-alike is in `crates/cli/tests/toolchains.rs`. The `script/v1` tests use the `curl` look-alike and the real `sandbox-exec` (`crates/cli/tests/trial_script.rs` through `packages`, and one `dfm sync` test in `crates/cli/tests/sync.rs`). No test runs a real install.
