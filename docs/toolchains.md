# Toolchains

`packages --update`: the rolling update of runtime and CLI tools that `mise/v1` and `uv-tool/v1` own. The install path of the same adapters, their probes and provider variables are in [docs/packages.md](packages.md). This document describes the behavior at HEAD.

| Part | Location |
| --- | --- |
| `PackageState::Rolling`, `PackageState::Held`, `Action::Upgrade` and their plan rows (`Planner::package`) | `crates/model/src/plan/` |
| `maintain` (the update view of a probe), `upgrade`, `update_facts` | `crates/cli/src/adapters/package.rs` |
| Execution (`try_install` runs an `upgrade` as it runs an `install`) | `crates/engine/src/apply.rs` |
| `packages --update` | `crates/cli/src/apply_cmd.rs`, `crates/cli/src/lib.rs` |
| Tests with `mise`, `uv` and `brew` look-alikes | `crates/cli/tests/toolchains.rs`; trial tools in `crates/cli/tests/trial.rs` |
| Trial tools under `--update` (`probe_with_trials`) | `crates/cli/src/apply_cmd.rs` |

Two provider paths are built: mise (runtimes and tools from mise's registry and backends, by the name mise takes) and uv tools by package-index name. A uv tool declared with `source` (a git repository, a git tag or commit, or a checkout path, docs/packages.md) is installed by `packages` and `sync` without a grant when the bound checkout declares it. A git source that a nested source declares or changes needs a grant for its repository, and a path source from one is `E_MANIFEST_INVALID` (docs/sync.md, "Source identities"). A backend-qualified mise name from a nested source needs a grant too (docs/packages.md). Under `--update`, the source is checked as without it, so a branch ref is `E_MANIFEST_INVALID`. A tool that uv's receipt shows from the declared source is held when the source names a tag, a commit or a path, and rolls with `uv tool upgrade <name>` when it is the ref-less `git+https://<repository>` form and the receipt names the same url, compared as text, with no `?rev=`. A receipt pinned to a tag or commit under the ref-less form is a source switch, or `E_PROBE_FAILED` with the reinstall command when the receipt records install options. If the installed source differs, the plan shows the source switch and the installed version. The owner check must pass, and the switch requires `--allow-adopt <operation-id>`. An unknown source blocks the change.

## The command

```
dfm packages [--root <dir>] --update [--preview] [--all] [-y|--yes-plan <digest>] [--allow-adopt <operation-id>]
```

`packages --update` is `packages` with a rolling update as the decision for each installed tool. Everything else is as in docs/packages.md: read-only probes before the plan, signal handlers before the first probe, the digest, the probes again under the lock, and one journaled operation per tool. A plain `packages` digest does not approve an update: the plan rows and preconditions differ, so the digest differs (`E_PLAN_STALE`). A rolling tool is always `planned`, so an update run with one needs `--yes-plan`. `--update` on any other command is a usage error.

## One tool under `--update`

The probe is the one docs/packages.md describes, with the same provider variables. A listing never loads a configuration file, answers a prompt, installs a tool or reaches the network. For a tool the provider lists:

| Declaration and state | Plan row | Apply |
| --- | --- | --- |
| A mise or uv tool, no other owner, no local build | `planned`, action `upgrade`, precondition `probe:<adapter>:<name> = rolling:<installed versions>`, effect "upgrade `<name>` with `<adapter>` to the newest version the provider resolves at apply time; the installed `<versions>` stay" | `mise install <tool>@latest` (a bare name) or `mise install <tool>@<prefix>` (a declared prefix), each a no-op when that version is installed. Or `uv tool upgrade <name>`. Then the listing again: a changed listing is `updated`, the same listing is `current`. |
| A uv tool whose receipt (`~/.local/share/uv/tools/<name>/uv-receipt.toml`, `[tool].requirements`) names a `git`, `path`, `directory`, `url` or `editable` source, or whose receipt cannot be read | `held`, "held (`<version>`, installed from a `<key>` source, which an upgrade would resolve again outside the plan)", or the read error | nothing |
| A uv tool whose receipt writes a requirement as one PEP 508 string (uv's legacy form), even a bare name | `held`, "held (`<version>`, installed with a legacy string requirement in the receipt, whose source an upgrade would resolve again outside the plan)" | nothing |
| A uv tool whose receipt has a non-empty `[tool.options]` table | `held`, "held (`<version>`, installed with uv options (`<keys>`), which an upgrade would keep outside the plan)" | nothing |
| A mise version of the tool that is a local build (`ref:`, `path:`), inside or outside the declared prefix | `held`, "held (`<versions>`, `<version>` is a local build, which is kept)" | nothing |
| A mise declaration whose version the listing contains as it is (`node@20.20.2` with `20.20.2` installed) | `held`, "held (`<versions>`, an exact pin resolves to itself)" | nothing |
| `homebrew/v1` or `apt/v1` | `held`, "held (`<versions>`, `<adapter>` has no rolling update path in this build)" | nothing |
| An executable of the tool's name in another owner's directory (for uv, also a file or a foreign link at `~/.local/bin/<name>`) | a blocker, `E_CONFLICT`: "declared for `<adapter>` but an executable `<path>` exists; a declared owner is not permission to replace another owner" | not approved |

A tool the provider does not list is planned as docs/packages.md plans it: `install`, with the same owner check. A probe that cannot run is `E_PROBE_FAILED`. A bad name, or an `update_policy` other than `rolling` (docs/packages.md), is `E_MANIFEST_INVALID` in both modes.

**Never run:** `mise prune`, `mise uninstall`, `mise upgrade`, `mise use`, `mise self-update`, `uv tool uninstall`, `uv self update`, and `uv tool upgrade` of a held tool. A test asserts that every provider call of a rolling update is a listing, `mise install` or `uv tool upgrade`. No version is removed and no configuration file is written. These rules are `packages --update`'s. The `mise` updater of `dfm sync` (docs/upgrade.md, "The fixed set") runs `mise upgrade` for the tools the global configuration requests, and mise then removes the replaced version after its grace period; the `uv` updater upgrades every uv tool, held or not. Every installed version, a project's `.mise.toml` or `.tool-versions`, and mise's selection for the current directory stay as they were. `uv` runs with `UV_PYTHON_DOWNLOADS=never`, so a tool whose interpreter is missing fails (`failed`, journaled) instead of installing a Python the plan does not show.

**Identities.** The plan row reports the declared identity (`name` and the adapter) and the installed identity (every version the provider lists for the name, in the provider's order; a prefix such as `go@1.27` lists the versions that match). The selected identity is the provider's decision: mise selects per directory from its configuration, which the manager does not evaluate before approval, and uv keeps one version per tool.

**Interruption.** An interrupted upgrade follows the packages rule (docs/packages.md, "Interrupted install"). The installed versions, old and new, stay listed (test `an_interrupted_upgrade_keeps_the_installed_versions_and_blocks_until_resolved`).

## Trials

By the owner's decision of 2026-10-31, a trial is updated as if it were already adopted. `packages --update` reads the trial records (`state/trials/`) and adds the tool of each active trial whose `package.adapter` is `mise/v1` to the plan as a rolling tool. The resource id is `trial:<trial-id>`, so the row is `trial:<trial-id>@package`. A manifest id never holds `:`, so a trial id cannot collide with a declared resource. The tool is `package.name` from the record. It gets the probe, the plan row, the `mise install <tool>@latest` (or `@<prefix>`), the journaled operation and the `updated` or `current` accounting of a declared rolling tool, and the held and blocked rules of the table above.

- **Adopted.** A trial whose record has `adopted` is not active. Its tool is not rolled from the record. The module that took it declares it.
- **Declared too.** A tool that a declared `mise/v1` resource names (the same tool, any version) is rolled once, by the declared resource and its policy.
- **Two trials of one tool.** The tool is rolled once, by the first record in file name order whose probe rolls or holds it. A record that is left out (see below) does not stop the next record of the same tool.
- **Interrupted.** An interrupted trial upgrade follows the packages rule for its own journal entries (docs/packages.md, "Interrupted install"): `state check` reports `E_OP_INTERRUPTED` for `trial:<trial-id>`, and `state resolve <op_id> --as failed` settles it. While the operation is open (an `intent` with no terminal entry, or an unresolved `unknown`), or while the trial's own install is open (journaled under the bare trial id, docs/trial.md), `packages --update` leaves the trial out with the note `trial <id>: <name> is not rolled (interrupted op <op_id>; run dfm state resolve)`, so every declared tool still rolls in that run. A declared tool keeps its own rule: its open operation blocks its own row. A plain `packages` run and `apply` do not plan the trial row. The open intent only makes them ask for `--yes-plan`, as any open intent does.
- **Another binding.** A record whose binding stamp names another profile or machine is never used. The output has the note `trial record <file> was written for <profile> as <machine-id>; its tool is not rolled`.
- **Not installed.** A trial tool the provider does not list is left out of the plan with the note `trial <id>: <name> is not installed by mise/v1; it is not installed again`. A tool removed by hand stays removed.
- **Never a blocker.** A trial row stays in the plan only when the tool is `rolling` or `held` by the rules above. Any other state (another owner, a name the adapter refuses, a probe that fails) leaves the tool out with the note `trial <id>: <name> is not rolled (<state>)`, for example `(other-owner:...)`, `(refused:...)` or `(unknown:...)`. A trial never blocks the update of a declared tool.
- **Order and a failed roll.** The plan puts every trial row after every other operation (`finish` in `crates/model/src/plan/build.rs`). The added order is not written into the row's `after` list. A plan without a trial row keeps its order. A trial roll can pass its probe and still fail at apply time, for example when the download fails. The first failed operation stops all later mutation (docs/apply.md), so a failed roll can only leave the trial rows after it `not_started`. Every declared operation has already run. The row is `failed` and journaled as `failed`, and the run ends `result: failed` with exit 1, as any failed operation does.
- **Unreadable record.** A record that cannot be read blocks nothing. Its tool is not rolled, and the output has the note `trial record <file> cannot be read (<detail>); its tool is not rolled`. A trials directory that cannot be listed gives one note and rolls no trial tool.
- **`sync`.** `sync` runs `packages` without `--update` (docs/sync.md), so it rolls no declared or trial mise tool: both are installed with `mise install`, outside mise's configuration, and the `mise` updater upgrades configured tools only. A Homebrew trial is upgraded by the `brew` updater (docs/upgrade.md, "Trials").

The notes print after the plan and are not part of the digest. A trial tool is part of the plan, so a trial started or removed between the preview and the approval changes the digest (`E_PLAN_STALE`).

## Upgrading mise or uv themselves

The manager does not upgrade either. Both come from Homebrew on the inventoried machines, and `homebrew/v1` has no rolling update path. The manager is a static binary that needs neither at run time, so `state recover`, `state resolve` and `doctor` do not depend on a provider.

## Decisions

| Question | Choice |
| --- | --- |
| Command shape | A `--update` flag on `packages`. `update` (DFM-31, not built) is to compose sources, locks and every kind. `sync` runs `packages` without `--update` (docs/sync.md). |
| Candidate version | Not shown in the plan. Discovering it needs the provider's registry (`mise latest`, uv's index), which is the network, and a plan is read-only. The provider resolves it at apply time after approval. DESIGN.md section 7 item 1 asks for the eligible candidate before mutation. This gap stays open until `update` gets a network phase from trusted origins. |
| What `rolling` means for a pin | A declared `tool@version` is a prefix: `mise install tool@1.27` resolves the newest `1.27.x`. A declared version the listing contains as it is, is an exact pin, and the row holds it, because `mise install node@20.20.2` cannot advance. The rule reads the listing, not the number of components, because the listing format differs by backend. Advancing a pin is a manifest edit. |
| Policy values | None. A package has no hold (owner decision of 2026-11-30): the `uv` updater of `dfm sync` upgrades every uv tool, so a declared hold had no effect on the daily command, and dfm rolls every package manager. `update_policy = "rolling"` is still accepted; any other value is refused with the fix. A tool is still held when an upgrade cannot advance it or would act outside the plan (the rows above). |
| A copy from another owner | Under plain `packages`, a tool the declared provider lists is `current` even when another owner also has a copy. Under `--update` that copy is a blocker, because an upgrade would deepen the duplicate ownership. uv links its entry points into `~/.local/bin`, which other installers use too. There, only a link whose target is under `~/.local/share/uv/tools` is uv's. |
| Local builds | A mise version starting with `ref:`, `ref-`, `path:` or `path-` holds the tool. The check reads the whole listing before the declared prefix narrows it, so `go@1.27` is held by an installed `ref:feature`. The spellings `ref-` and `path-` are a guess at mise's listing, marked as a shortcut in the code. |
| `mise install` as the upgrade | Chosen over `mise upgrade`, which reads and can edit mise's configuration, and over `mise latest` plus `mise install`, which is two network calls. The selector is always explicit (`<tool>@latest` or `<tool>@<prefix>`), because `MISE_NO_CONFIG=1` hides the configuration a bare `mise install <tool>` reads. The look-alike in the test refuses a bare name. |
| `uv tool list` names | Compared as uv normalizes them (PEP 503: lowercase, each run of `_`, `.` and `-` as one `-`). The first word of a `<name> v<version>` line, so a source note after the version does not break the read. The receipt directory is looked up by the same name. |
| uv receipt forms | Only a receipt whose requirements are all tables, without a source key and without a version `specifier`, and with no `[tool.options]` entry, rolls. `uv tool upgrade` respects the recorded constraint, so a tool installed as `ruff==0.5` cannot advance and is held. A string requirement hides its source from the table keys, so any string requirement holds. uv persists index, find-links, prerelease, resolution and build settings in `[tool.options]`, and `uv tool upgrade` reuses them, so such an upgrade could fetch from an index the plan never showed. A harmless key (`compile-bytecode`) holds too, because an allow list of uv's options would need upkeep with every uv release. |
| Receipt | `command = packages` for both modes, with `update = true` for a rolling update. An update that changed nothing still writes a receipt, because the provider was asked (the journal holds its `intent` and `done`). |
| `homebrew/v1` under `--update` | Held with the reason in the row, not a blocker, so a module that mixes brew and mise tools can still run `packages --update`. A rolling Homebrew upgrade upgrades dependents and needs its own owner check. |

## Known limits

- **No candidate in the preview.** The reviewer approves "the provider's newest" without seeing the version.
- **Selected identity.** Which version a shim selects in a given directory is mise's decision. `doctor` does not probe tools.
- **mise backends.** A tool of a mise backend (`npm:`, `go:`, `github:`, `ubi:`, `vfox:` and the others) resolves its newest version from that backend's origin. The backend's origin, not a plan row, decides what is fetched, as for the install path.
- **`mise ls` without configuration.** The listing shows every installed version and no `active` or `requested_version` field. The adapter does not read those.
- **Evidence scope.** Tests use the `test-isolation` build and `mise`, `uv` and `brew` look-alikes. `mise ls --json`, `mise --version` and `uv tool list` were run by hand against the real tools once to learn their output. No test runs a real install or upgrade.
