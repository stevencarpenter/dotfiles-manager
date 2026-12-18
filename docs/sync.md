# Sync

The `sync` command: pull the latest configuration and bring the machine to it: configuration, packages, secrets and services. It is the one daily command, and the only one that runs without a digest (DFM-76). This document describes the behavior at HEAD. Apply is in [docs/apply.md](apply.md), the source loader in [docs/resolver.md](resolver.md).

| Part | Location |
| --- | --- |
| The lock `[[sources]]` entries, their validation, the canonical origin check and the origin grants document | `crates/model/src/lock.rs` |
| `state/grants.json` read and write | `crates/engine/src/store.rs` (`read_grants`, `write_grants`) |
| The command: trust, staging, rehearsal, the combined plan and its parts, publication, then the run | `crates/cli/src/sync_cmd.rs` |
| Git through the runner (`Git`, `GIT_SETTINGS`), the checkout configuration rule, the lock read, the guarded checkouts and the tracked-file snapshot (`tracked_status`) | `crates/cli/src/git.rs` |
| The probes, the pre-lock checks and the locked run (`probe`, `check_before_lock`, `execute_locked`) | `crates/cli/src/apply_cmd.rs` |
| The combined plan (`Scope::Sync`) and the `produced-by:` prerequisite of a service | `crates/model/src/plan/build.rs` |
| The act-time check of a published prerequisite (`service_prerequisites`) | `crates/engine/src/apply.rs` |
| A plan built from a staged copy that names the live root | `crates/cli/src/lib.rs` (`Loaded`, field `staged`), `crates/cli/src/plan_cmd.rs` |
| Tests with temporary local remotes and `brew`, `op` and `launchctl` look-alikes | `crates/cli/tests/sync.rs` |

Git is the `git` binary on the runner's fixed search path (docs/secrets.md, "How `op` is run"). A Homebrew git in `/opt/homebrew/bin` wins over `/usr/bin/git`. Git never runs through a shell or with the caller's environment.

## The command

```
dfm sync [--root <dir>] [--preview] [--all] [-y|--yes-plan <digest>] [--allow-disruptive <operation-id>]...
         [--allow-adopt <operation-id>]... [--restart <resource-id>]... [--trust-origin <origin>]...
         [--no-upgrade]
```

- `--root` is the user's checkout: the git working tree that holds the bound profile and `dotfiles-manager.lock`. It defaults to the root the binding records (docs/bootstrap.md).
- `--yes-plan <digest>` is optional. Without it the run approves the plan it prints (see "Approval"). The digest that `sync` prints and `--yes-plan` takes is the **sync digest** (step 3), not a scope plan's.
- Each `--allow-adopt` id goes to the scope whose plan has that operation. `--allow-disruptive` is accepted as in `apply` (docs/apply.md), but `sync` needs it for nothing. An id that names no planned operation of that kind in any scope is a usage error.
- `--restart <resource-id>` goes to the services scope, as for `services` (docs/lifecycle.md). It is the restart's approval: no `--allow-disruptive` flag is needed. An id that names no service is a usage error.
- `--no-upgrade` skips the upgrade step (see "The upgrade step").
- `--trust-origin <origin>` grants one source identity: a canonical origin, an `npm:<package>` identity or a `script:<url>` identity (see "Source identities"). It is a usage error with `--preview` (a preview writes nothing) or with `--yes-plan`. A run with it and without `--yes-plan` grants, prints the plan and stops (step 4): one command never both widens trust and publishes. A checkout without a sync lock (no `dotfiles-manager.lock`, or one without `[[sources]]`) still takes the grant, under the same writer lock and journal rules: the run writes it, fetches nothing and stops with `E_APPROVAL_REQUIRED`, and `dfm apply` can then run the configuration that needed it. Any other lock that sync refuses is refused before a grant is written. Every `--trust-origin` command that the manager prints quotes the identity as one shell word.

## Source identities

A grant names one source identity, and a source is trusted when its identity is in `state/grants.json`, by exact string equality (DFM-25, C04).

| Source | Example | Identity |
| --- | --- | --- |
| A canonical origin | `https://github.com/o/r` | the same string |
| A GitHub shorthand | `o/r` | `https://github.com/o/r` |
| A URL with a `.git` suffix | `https://github.com/o/r.git` | `https://github.com/o/r` |
| The SCP form of an SSH remote | `git@github.com:o/r.git` | `ssh://git@github.com/o/r` |
| An npm package on the default registry | `npm:skills`, `npm:@scope/name` | the same string |
| The install script of a `script/v1` declaration | `url = "https://boat.dev/install"` | `script:https://boat.dev/install`, the declared URL as written |

- A mapped value must then pass the canonical check of step 1. A value that maps to nothing (a local path, another scheme, a version or a registry in an npm name) is `E_SOURCE_UNTRUSTED`, and it is never fetched.
- The `https` and `ssh` forms of one repository are two identities.
- `--trust-origin` takes the identity itself, not a form that maps to it. An origin grant goes to `origins`, an `npm:` grant to `packages`, a `script:` grant to `scripts` (docs/state.md). A `script:` identity needs an `https://` URL without spaces or control characters, at most 2048 bytes. Both are written with the same rules: under the writer lock, between a `grant-origin` journal intent and its `done` entry, and the run then stops with `E_APPROVAL_REQUIRED`.
- A `script/v1` declaration whose binary is missing installs only with a `script:<url>` grant. Without it, its packages row is `blocked` (`E_SOURCE_UNTRUSTED`) with the `dfm sync --trust-origin 'script:<url>'` command, and the other scopes run (docs/packages.md, "Script declarations").
- A source that the bound checkout declares needs no grant: a `uv-tool/v1` `source`, a `git-checkout/v1` `url`, a backend-qualified `mise/v1` `name` (`github:`, `ubi:`, `npm:` and the others). A source that a nested source of the lock declares, or whose value a change from a nested source sets, needs a grant for its identity. The rule compares the declaring manifest and the manifest that supplied the value with each nested `path`, by whole path components after the case fold (`dfm_model::resolve::owner_declared`). When the lock cannot be read, no source counts as declared by the bound checkout. Without the grant, a missing tool or checkout is `blocked` with `E_SOURCE_UNTRUSTED` and the `--trust-origin` command, and the install checks the grant again under the writer lock. A `path:` source from a nested source is `E_MANIFEST_INVALID`. Accepted residual risks: an overlay from a nested source can change the `path` or the `branch` of a checkout that the bound checkout declares without a grant, because the repository stays the owner's. An overlay from a nested source can change the `name` or the `update_policy` of a `uv-tool/v1` tool without a grant, for the same reason. An overlay from a nested source can also set the `update_policy` of a `git-checkout/v1` checkout without a grant: `hold` or `native-request` only stops the `checkouts` pull of that checkout and never starts a fetch. Each package adapter states its rule in `SOURCE_ADAPTERS` (`crates/cli/src/adapters/package.rs`), and a test fails for an adapter that is not listed. The `duckdb-extension/v1` probe runs `mise exec`, which evaluates the live global mise configuration before the plan is shown; a `mise activate` shell evaluates the same file at every prompt (docs/packages.md, "DuckDB extensions").
- The lock's sources need origin grants (step 1). A grant for a tracking nested origin trusts every future commit on its ref, because sync takes the head without a pin, and a plain `dfm sync` applies it. Grant a tracking origin only when you trust everyone who can push to that ref; pin a third-party source with `commit`. No updater needs a grant (docs/upgrade.md, "Source trust"): `agents` installs from the owner's working copy and never fetches (PR #105), and the `skills`, `npm` and `uv` updaters need none (owner decision of 2026-11-12). The `checkouts` updater checks a grant only for a checkout that a nested source declares. A grant is never written because a source is already present on the machine.
- A configuration operation that adds a source identity to a tool's configuration needs a grant at plan time: the identity is in the planned content and not in the live file. Without the grant the operation is `blocked` with `E_SOURCE_UNTRUSTED` and the `dfm sync --trust-origin <identity>` command, so the run is refused before publication as for any blocked configuration plan. An identity that the live file already names is not checked, and a `current` operation is never blocked. `claude-settings/v1` is the only adapter that reports identities (docs/adapters.md, "Source identities").

## Approval

A plain `dfm sync` prints the plans, then runs them. It needs no digest and no `--allow-disruptive` flag. The run approves the sync digest it printed, and under the writer lock that digest must hold (step 5). Three kinds of change never run on their own:

1. **A new origin.** An origin without a grant refuses the run before any fetch with `E_SOURCE_UNTRUSTED`, exit 3, and prints the `dfm sync --trust-origin <origin>` command to run.
2. **An adoption or takeover.** An `adopt` operation (an exact link the ledger does not record) and a `takeover` (the first write into an existing file the ledger does not prove the manager wrote: a `claude-settings/v1` merge or a secret destination, docs/apply.md and docs/secrets.md) run only when `--allow-adopt <operation-id>` names them. Without the flag, the operation is **withheld**: it does not run, an operation that runs after it does not run either, and the rest of the scope runs. The preview lists each withheld operation (`withheld: <id> (needs --allow-adopt)`), and a warning at the end of standard output gives the flags to paste. A scope with only withheld operations reports `withheld (<ids>)` in the summary. A withheld secret is not rendered, so its account needs no 1Password session. A withheld configuration operation publishes nothing, so a service that waits for its file runs after it and is withheld with it, not blocked, and the services review reads the HOME file at that path, not the bytes the withheld operation would generate. A withheld adoption writes nothing, and the exact link it would record stays in HOME, so the services review reads that link's staged target. A planned operation of a later scope that runs after a withheld configuration operation other than an adoption (its `after:` names that resource's `<resource>@scope` entry) is withheld too: a service would start or restart on a file the run did not write. The preview shows `withheld: <id> (runs after withheld <operation-id>)`, the summary `services: withheld (<ids>)`, and the warning names the earlier scope's operation as the cause. A withheld adoption does not hold a later operation, because HOME already holds the exact link it would record. A configuration scope that fails stops every later scope (`not_started`).
3. **A restart.** A running service restarts only when `--restart <resource-id>` names it.

Every other planned operation runs, removals included: the planner plans a removal only for an output the ledger proves the manager owns (docs/planner.md). With `--yes-plan` the same rules apply, and the digest must be the run's.

The combined plan digest still covers a withheld operation, so the second plan under the lock and the plan of the published tree detect a change in it. Only the run leaves it out (`Excluded::of`, `Review::runnable`).

The `sync` receipt records how the run was approved: `approval.kind` is `unattended` for a run without `--yes-plan` and `yes_plan` with it (docs/state.md). A removal or restart that ran without a flag has no `approvals[]` entry. An adoption that ran has one (`allow_adopt`).

## The four scopes

After publication, `sync` runs one combined plan (`Scope::Sync`) with four parts (scopes), in this order. Each part plans its resources as its own command does, with the same gates, lock and journal:

1. **config**: `apply` (docs/apply.md).
2. **packages**: `packages` without `--update`: install what is missing (docs/packages.md).
3. **secrets**: `secrets` (docs/secrets.md).
4. **services**: `services`: start what is not loaded, and restart on `--restart` (docs/lifecycle.md).

The planner orders the operations of all four parts by their `after` edges, so an operation of a later part runs after the operations of an earlier part that it depends on. The engine checks each operation's preconditions when it acts, as within any plan. The run writes one receipt (`command` = `sync`, the outer sync digest printed for approval, docs/state.md) when it changed something. A part whose operations change nothing does not run. A part that fails stops the parts after it: the summary reports them `not_started`, and the run exits with the failure (exit 1 when an earlier part or a publication changed something).

Two kinds of scope do not run and stop nothing (a withheld operation, see "Approval", is the third kind of warning):

- **Secrets without a session.** In the review, the secrets scope runs the session check of `secrets` (`op whoami` per account, then one `op signin` and `op whoami` again when it fails, `secret::missing_sessions`; docs/secrets.md). Only the first check of a run that finds no session signs in. That is usually the review, but it can be a check under the lock or after publication, when the review's check passed or did not run (a plan that only renders again). So a run shows at most one app prompt per account, and a review that found no session is not reversed by a later prompt. An `op signin` that fails, times out or is ended by a signal counts as no session. When `op whoami` still exits nonzero for an account, the planned secret resources are listed `skipped: no session` in the preview and in the summary, and the other scopes run. Under the writer lock, after publication, the check runs again: a session that ended since the review gives the same result. Only that answer skips. An `op whoami` that times out or is ended by a signal is `E_CREDENTIAL_UNAVAILABLE`, and an `op` that is missing or fails its executable checks is `E_PROBE_FAILED`: either refuses the review, or fails the scope. `dfm secrets` on its own still refuses a locked vault (docs/secrets.md).
- **A blocked packages, secrets or services plan.** The scope is listed `blocked` with each blocked operation and its code, in the preview and in the summary, and the other scopes run. A blocked configuration plan still refuses the whole run before publication.

In these cases, and for withheld operations, the last lines of standard output, after the `result:` line, are one `warning:` line per such scope, and two for a secrets scope that is both blocked and skipped (unlocking clears only the skip). It names the skipped resources, each account with what `op whoami` and `op signin` answered, the blocked operations or the withheld ones, and the fix: unlock 1Password, then run `dfm sync` or `dfm secrets` again, the blocker's own fix text and the standalone command, or `dfm sync --allow-adopt '<id>'...`. A skip found only when the secrets scope starts names `dfm secrets` alone, because those secrets were re-renders and a plain `dfm sync` does not render them again. The exit is 0 when every scope that ran succeeded. A preview ends with the same lines after the digest. A run that refuses (a granting run, a stale digest, a failed scope) ends with its refusal and prints no warning.

The services scope is planned against the tree as it will be after publication and the configuration scope:

- A launchd definition that resolves into `--root` is read from the staged copy, so the preview, its `content:` precondition and "the definition runs ..." show what publication puts there. When the configuration plan of the same run changes the definition's link to another target, the definition is read at that new target. When the configuration plan generates the definition (for example `text-fragments/v1`), the definition is read from the bytes that plan will write, not from the HOME file, so an approved start or restart completes in the same run. A generated definition over 1 MiB leaves the service unknown in the review, as the services scope reads the published file within that limit. The service is then blocked, not deferred, even while its definition is not yet published, so the configuration scope does not write a file the services scope would refuse after it. A definition that cannot be read from the copy (for example, its source was removed upstream) leaves the service unknown, and the reason names the HOME-relative definition path, never the staging directory, so two previews of the same sync give the same digest. The configuration plan reads the generator sources from the staged copy. The copy holds each file with one link, so a source that publication keeps unchanged (same content in `--root`) is also checked in `--root` as apply reads it: a second hard link or another owner there is `E_SOURCE_UNTRUSTED` at the preview, the code apply gives. The same check applies to the source of a link resource that a `claude-settings/v1` merge layers as a fragment. The declared definition path and the link path are compared after the file system fold, so a declaration in another case finds the link. The same fold applies when sync looks for the configuration operation that publishes a service's missing definition or configuration file, so a service declared in another case than its link is deferred and starts in the same run.
- A service whose definition or configuration file is not published yet, while the configuration plan of the same run publishes it, is not blocked. Every missing file must have such a publisher, an operation that leaves a link or a file at that path (a removal publishes nothing): the review lists each missing file as its own blocker, and one missing file that the configuration plan does not publish blocks the services scope. The probe must also plan a start, a restart or `current` once the files are published. The review reads and checks the launchd definition that the configuration plan will publish (its staged link target or its generated bytes: XML, `Label`, size) even before its HOME path exists. A probe state that blocks on its own (a wrong definition, a formula that is not installed, an unknown state, a foreign definition, a stale daemon without `--restart`) is listed as a blocker next to the missing files, and it blocks the services scope: the run publishes the configuration, warns and exits 0, and does not fail with `E_PLAN_STALE` after publication. The preview shows it as a start "after the configuration scope publishes" the file. When `--restart` names it, the preview shows it as a restart. The `--restart` id is its approval, so it needs no `--allow-disruptive` flag.
- A launchd agent that is loaded from the file its definition link resolved to before the configuration plan retargets that link is loaded from an earlier definition inside `--root`. It is current, not foreign (docs/lifecycle.md), in the review, after the configuration scope, and in every later run. A requested restart loads the new definition.

Within the one plan, the engine checks at act time what each operation of a later part depends on:

- A directory that two parts need is one `create-dir` operation, in the earliest part that needs it, and the later operations run after it. Example: a new link and a new secret both need a missing `.config/example`.
- A `path:` or `sensitive-path:` precondition is checked by the engine when the operation acts, as in `apply`. A link that another process changes between two operations is `E_PLAN_STALE` for the operation that depends on it.
- A service whose definition or configuration file an earlier operation publishes carries a `produced-by:<operation-id>` precondition. That operation must have ended updated or current, and the file must be what it left there: the link it published, the bytes it generated (their SHA-256), or for a secret a regular file. Example: another process points the published definition link at another plist, or rewrites a generated definition with bytes of the same size, before the service acts. The service fails with `E_PLAN_STALE`, and nothing is loaded. A file that is already in place at plan time and that an operation publishes again (a secret re-render, a relink) carries `present-or-produced-by:<operation-id>` instead. When that operation runs, the same check applies. When the run leaves it out (a skipped or blocked part), the file in place is enough and the service runs. Only a planned service whose file is missing waits for a part that does not run.

A secrets plan never says `current` for an existing destination: the content exists only after the render (docs/secrets.md). A secrets plan whose planned operations only render again destinations the ledger proves (no new file, no takeover) is therefore treated as no change: the review runs no `op whoami` for it, and the summary says `current, not rendered again`. A run with something else to change renders them, and a result equal to the file writes nothing. So a `dfm sync` with nothing else to change does not contact the vault, and a rotated secret is rendered by the next sync that changes something else or by `dfm secrets`. Nothing is skipped on that path, so it prints no warning.

## The upgrade step

After the scopes, also after "nothing to change", `sync` runs the updaters the profile declares (`updaters`, a fixed set: `agents`, `brew`, `cargo`, `checkouts`, `claude`, `codex`, `go`, `lefthook`, `mise`, `npm`, `opencode`, `pi`, `rustup`, `side-channels`, `skills`, `uv`) and writes one `upgrade` receipt. A refused run runs none, and a skipped or blocked scope stops none. No updater is gated by a grant; only the `checkouts` updater blocks a checkout that a nested source declares without one (docs/upgrade.md, "Source trust"). An updater that changes a tracked file in the bound checkout or a nested source checkout fails its row with `E_CONFLICT`, and the change stays in place (docs/upgrade.md, "Tracked files"). An updater that fails or is blocked adds a warning at the end of standard output, and the exit stays 0. A stop request during the step ends the run with the stop's exit code, and the warnings still print. An error of the step itself (for example `E_LOCKED`) keeps the scope summary, reports `upgrade: failed (<code>)` and exits with that error. `--no-upgrade` skips the step. The updaters and what each would run, a blocked one included, are listed after the plan and before publication; `--preview` ends after that list. See docs/upgrade.md.

## What the lock declares

`dotfiles-manager.lock` at `--root` carries `[[sources]]` entries:

```toml
[[sources]]
id = "work"
kind = "git"
origin = "ssh://git@github.com/example/work-dotfiles"  # canonical form, see below
ref = "refs/heads/main"                                # the tracking ref; no commit: the root tracks
                                                       # path defaults to "." (the root checkout)

[[sources]]
id = "base"
kind = "git"
origin = "https://github.com/example/dotfiles"
ref = "refs/heads/main"                                # no commit: tracks the head of ref
path = "base"                                          # a nested checkout inside the root

[[sources]]
id = "tools"
kind = "git"
origin = "ssh://git@github.com/example/team-modules"
ref = "refs/heads/main"
commit = "<40 hex>"                                    # exact: must be reachable from ref
path = "vendor/team"
```

- The **root source** (`path = "."`, exactly one) is the **tracking** source. It holds the lock, so it carries no `commit`: sync advances it to the head of `ref`. A root entry with a `commit` is `E_MANIFEST_INVALID`.
- A **nested source** (any other `path`) is **tracking** when it has no `commit`: each sync fetches `ref` and fast-forwards the checkout to its head, as for the root. With `commit` it is **exact**: the commit must be reachable from `ref` in the fetched history, and it is what gets checked out. Sync never changes a pin or writes the lock. A nested source that an external bundle takes from another repository (the owner's public dotfiles as `base`) is usually tracking, so the newest commit of its branch reaches the host with each `dfm sync`. What such a source declares counts as declared by a nested source: its `uv-tool/v1` sources, `git-checkout/v1` urls and backend-qualified `mise/v1` names each need a grant on that host, and a `path:` source from it is refused (see "Source identities").
- Paths are compared after the APFS case fold (`dfm_model::fold`). Two paths that differ only by case are a duplicate, and a path under a case alias of another source lies inside it. Both are `E_MANIFEST_INVALID`. Unicode normalization forms are not folded (docs/planner.md, known limits).
- **The staged root's lock decides the nested sources.** Sync reads the live lock for the root entry only, fetches the root into the staged copy and fast-forwards it, then reads the lock from that copy for the nested entries. The copy holds the fetched revision (for a checkout ahead of its ref, its HEAD) plus any uncommitted edit of the live checkout that the fast-forward keeps, so a local edit to the lock takes effect on this host at once; only a committed and pushed lock reaches other hosts. The staged lock must name the same origin and ref for the root, else `E_SOURCE_UNTRUSTED`: a source may not redirect itself.
- A nested checkout is a git checkout with its own `.git` at `<root>/<path>`. Every component of `path` that already exists, under the root and under the staged copy, must be a real directory. A symlink is `E_SOURCE_ESCAPE`, anything else is `E_CONFLICT`. The loader refuses a `.git` below a source root (docs/resolver.md, item 8), so the bundle that the profile names must exclude it: `[sources] exclude = ["base/.git", "vendor/team/.git"]`.
- A lock that carries `tree` is refused (`E_MANIFEST_INVALID`), because this build does not compare it.
- A lock without `[[sources]]` is `E_MANIFEST_INVALID`, exit 3. Only `kind = "git"` is supported.

## Order of one run

1. **Binding, lock, trust.** The binding names the profile, and `--root` must contain it. The live lock is read. Every `--trust-origin` value must be a source identity (see "Source identities"), else `E_SOURCE_UNTRUSTED`: a canonical origin (S2: `https` or `ssh`, lowercase host, no userinfo except `git` for `ssh`, no trailing `/`, no `.git`, no query or fragment), `npm:<package>`, or `script:<https url>`. A new grant is written under the writer lock, before any fetch, between a `grant-origin` journal `intent` entry and its `done` entry. An origin already granted writes nothing. The root origin must have a grant, else exit 3 `E_SOURCE_UNTRUSTED` with the `--trust-origin` command to run, and nothing is fetched.
2. **Copy and rehearse.** The review pass takes the shared manager lock (`E_LOCKED` when a writer holds it) and keeps it while its staging directory exists.
   - The checkout at `--root` is copied as it is (dirty, untracked and ignored files, nested checkouts, `.git`) into `<cache dir>/staging/<pid>-<start>`. The directory is a real directory owned by the user, mode 0700, and is removed when the run ends. The run holds a lock file inside it.
   - Only the run that holds the writer lock (step 5) removes sibling `<pid>-<start>` directories whose lock nobody holds. A review pass removes only its own.
   - In the copy: `git fetch` of the root's ref from its origin, then `git merge --ff-only` to the fetched head.
   - The fetched lock is read from the copy. Every nested origin is checked against the grants (exit 3 before any nested fetch when one is missing). Each nested source is fetched and fast-forwarded to the head of its ref (tracking) or to its pin (exact), or checked out fresh when the checkout does not exist yet.
   - **A checkout ahead of its ref is current.** When a checkout's HEAD already holds the fetched head or the pin under local commits (a branch with unpushed work), sync does not move it. Sync never moves a checkout back. Its digest line has old = new = HEAD, publication leaves it where it is, and the configuration is applied from the checkout as it is.
   - What git refuses in the copy, it would refuse in the user's checkout: divergence (`Not possible to fast-forward`), a local change to a file the update changes, an untracked file the update would create, including an ignored file. The refusal is `E_CONFLICT`, exit 3, with git's own lines. The user's checkout is not touched.
3. **The plan and the sync digest.** The staged copy is resolved and planned as the tree `--root` will hold after publication, as one combined plan over the four parts: config, packages, secrets, services. The packages and services plans probe their providers read-only first, as their commands do. Then the secrets session check runs (see "The four scopes"). The sources are read from the copy, and link targets and the plan's `source:` line name `--root`. A HOME link whose absolute target is inside `--root` is observed with the kind of the file the copy holds at that place (file, directory, other or dangling), because publication makes the link resolve to it. A link whose source the update deletes is dangling in the review and after publication, so its removal does not go stale. The **sync digest** is the SHA-256 of one line for the combined plan (`plan sync <plan digest>`), one line for the upgrade mode (`upgrade true` or `upgrade false`), one line per skipped secret resource (`skip secrets <resource>`) and one line per source (`source id origin ref old branch new`). A change in the plan changes it. It covers the commits that publication moves between, not only the tree they produce: a commit that changes only files outside the scoped roots leaves the plan digest unchanged. The preview prints each scope under a `scope:` heading with its own operations (the `not_in_scope` ones belong to another scope), then the one `plan digest:` line. Then, for the operations that will run (the excluded ones left out), the machine check, the plan blockers, the gates that need no write, the approval ids and the journal capacity are checked once with the code `apply` uses before its lock (`apply_cmd::check_before_lock`). A sync whose operations do not fit the journal is refused with `E_LIMIT_EXCEEDED` before publication. `--preview` ends here with exit 0 and the sync digest.
4. **Approval.** A run with `--trust-origin` and without `--yes-plan` stops first, also when nothing would change: exit 3 `E_APPROVAL_REQUIRED`, nothing published and no updater run, so the owner reads what the new source brings first (the plan and the updater listing). When every source is `current` and no scope that would run changes anything, withheld operations aside (docs/apply.md, step 4), the run prints `nothing to change: no approval needed`, the summary and `result: ok`, and exits 0. A `--yes-plan` digest that is not the sync digest is `E_PLAN_STALE`, exit 3. Otherwise the run continues with the printed sync digest, or the `--yes-plan` one, as its approval.
5. **Publication, under the writer lock.** A second copy, a second rehearsal and a second combined plan. The sync digest must still match, else `E_PLAN_STALE`, exit 3, nothing published. Without `--yes-plan` the refusal says the plan changed after it was printed: run `dfm sync` again. This rechecks the sources immediately before publication, and catches an upstream that moved between preview and approval, also a new commit over the same tree. Then, for each source in order, root first:
   - The checkout's HEAD must still be what the copy saw (`E_PLAN_STALE`).
   - The new commit is fetched from the staged copy into the checkout, and the checkout is fast-forwarded (`git merge --ff-only`). A new nested checkout is published from its complete staged copy by an exclusive rename. If the cache and checkout are on different volumes, sync first copies it privately under the root checkout’s `.git`. When the nested destination is itself on a separate mount, the temporary directory must be a sibling on that mount. Sync records the temporary directory and checkout identities in a private per-root cache record before copying their contents. After interruption, preview skips the verified copy. The next writer removes it before rehearsing the publication again. A directory or checkout replaced by the user stays in place. An interrupted publication leaves the destination absent or complete.
   - HEAD is read back as the postcondition. A checkout that is already at its commit prints `current` and is left alone.
6. **The run, under the same writer lock.** The published tree (now `--root`) is planned again. Its operations without the approved exclusions must equal the approved run, else `E_PLAN_STALE` (exit 1 after a publication) and nothing runs. The session check runs again (see "The four scopes"). Then the engine runs the combined plan without the excluded operations (docs/apply.md), with the run's `--allow-adopt` and `--restart` ids, and writes one `sync` receipt. The lock is held through every part, brew installs included. A stop request between two operations starts no later operation: the parts after it are `not_started`, and the run exits 130 or 143.

Output: one `source:` line per source, the scope plans and the digest, `published:` lines, then for each scope that runs a `scope:` line and its report (the operations of other scopes left out) without a `result:` line of its own. Then `scopes:` with one line per scope (`ok`, `current`, `skipped: no session (...)`, `blocked (...)`, `not_started`, or the exit and code of a failure), the `result:` line and the `warning:` lines. The change in a `source:` line is one of:

- `<old>..<new>`
- `current at <commit>`
- `current at <head> (ahead of <commit>)` for a checkout ahead of its ref or pin
- `new checkout at <commit>`

followed by `(tracking)` or `(exact)`. When the root checkout has another branch out than the lock's ref, the parentheses add `; checkout on <branch>` (for example `(tracking; checkout on refs/heads/topic)`), or `; detached` for a detached HEAD. The digest covers each checkout’s branch (or detached HEAD) and whether the upgrade step is enabled.

## Exit codes

| Code | When |
| --- | --- |
| 0 | Published (or nothing to publish) and every scope that ran succeeded, or nothing to change. Skipped and blocked scopes (other than config) do not change the exit. A repeat sync with nothing new publishes nothing and writes no receipt. |
| 1 | After some publication or an earlier scope: a later source failed to publish (`sync: published a; b was not published; no scope was run`), or a scope refused or failed. Also each scope's own exit 1 cases. |
| 2 | Usage, `--trust-origin` with `--preview` or with `--yes-plan`, a non-UTF-8 path. |
| 3 | Before any publication: untrusted origin, a run that granted an origin (`E_APPROVAL_REQUIRED`), a fetch that failed (`E_SOURCE_MISSING`), a pin not in its ref (`E_SOURCE_MISSING`), a conflict in the rehearsal (`E_CONFLICT`), an invalid lock or composition, a blocked configuration plan, a gate refusal of a scope that would run, a provider probe that failed, a stale digest or a plan that changed under the lock (`E_PLAN_STALE`), the lock held. |
| 5 | The services scope ended `pending` (docs/lifecycle.md), and nothing failed. |
| 130, 143 | A signal during a scope (docs/apply.md). The fetch, probe and publication phases install no handler (see Known limits). |

## Git isolation

### Fetch environment

Built from empty:

- `PATH` (the search path), `HOME` = `<cache dir>/sync-home` (empty, manager-owned), `LANG=C`.
- `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_SYSTEM=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`, `GIT_TERMINAL_PROMPT=0`, `GIT_NO_REPLACE_OBJECTS=1`.
- `GIT_ALLOW_PROTOCOL=https:ssh` for a fetch from an origin, and `file` for the local fetches between the copy and the checkout. A `test-isolation` build allows `file` origins, so tests use bare repositories in a temporary directory.

Every call carries `-c http.followRedirects=false -c core.hooksPath=/dev/null -c core.fsmonitor=false -c transfer.fsckObjects=true -c core.useReplaceRefs=false -c core.autocrlf=false -c core.eol=lf`.

`http.followRedirects=false` makes an `https` origin that answers with a redirect fail its fetch, because the redirect target is a host the grant never named. The same setting closes the dumb-HTTP alternates path. A server without smart HTTP makes `git-remote-https` fall back to the dumb walker, which reads `objects/info/http-alternates` and `objects/info/alternates`, and an entry there may name another host. Git's `is_alternate_allowed` (`http-walker.c`) admits an alternate only when `http.followRedirects` is `true`. A fetch that needs one fails with `E_SOURCE_MISSING`. A unit test asserts the setting and that no other `http.followRedirects` value is set.

No credential helper is configured. An `https` origin that needs one fails its fetch (`E_SOURCE_MISSING`, exit 3), because prompts are off.

### Self-contained checkouts

Every checkout the command drives (the staged copy and the live one, root and nested) must keep its git directory inside itself (`rev-parse --absolute-git-dir`) and have itself as top level (`rev-parse --show-toplevel`), else `E_SOURCE_UNTRUSTED`. A linked worktree (a gitfile), a separate git directory or `core.worktree` would otherwise send the rehearsal or the publication to another place.

### Checkout configuration

The scrubbed environment removes the global and system configuration, but every git command in a checkout still reads its `.git/config` (with `.git/config.worktree` and whatever `include.path` names). A key there can send a fetch to another host (`url.*.insteadOf`, `http.proxy`, `remote.*.proxy`), run a command (`credential.helper`, `core.sshCommand`, `core.gitProxy`, `core.askPass`, `alias.*`, `core.fsmonitor`) or rewrite the files a fast-forward writes (`filter.*`, `core.attributesFile`). That would bypass the exact-origin grant.

So before any git command runs in a checkout, `git config --list --show-origin` is read through the runner. Every key outside an allowlist is `E_SOURCE_UNTRUSTED`, named by key with its subsection elided, because a value or a `url.<base>` subsection can hold a credential. The `-c` settings show origin `command line:` and are skipped.

The allowlist is what `git init` and `git clone` write, plus the identity keys:

- `core.repositoryformatversion`, `core.filemode`, `core.bare`, `core.logallrefupdates`, `core.ignorecase`, `core.precomposeunicode`
- `core.symlinks` (it only picks a link or a plain file for a tracked link)
- `notes.rewriteMode`, `notes.rewriteRef`, `notes.rewrite.amend`, `notes.rewrite.rebase` (notes rewriting runs on `commit --amend` and `rebase` only)
- `remote.<name>.url`, `remote.<name>.fetch`, `remote.<name>.pushurl`
- `branch.<name>.remote`, `branch.<name>.merge`, `branch.<name>.vscode-merge-base`
- `user.name`, `user.email`
- the whole `worktrunk.*` section (a tool namespace git never reads)

A `remote.<name>.*` key is allowed only under a plain nickname (no `/`, no `:`). Git matches a fetch argument against the configured nicknames before it treats it as a URL, so `[remote "https://host/x"] url = elsewhere` would redirect a fetch of `https://host/x` (tested). A canonical origin always holds `://` and a staging path starts with `/`, so neither can equal a plain nickname. The listed `branch.*` keys are inert, because `merge --ff-only <commit>` and `checkout --detach <commit>` read no remote. `branch.<name>.mergeOptions` and `.rebase` stay refused, because `mergeOptions` reaches `merge`. `user.*` is inert, because sync never commits.

To keep an unlisted key, move it out of the checkout: `git config --unset <key>` in the checkout, then `git config --global <key> <value>`. Sync never reads the global file; the user's own git still does.

A non-empty `.git/info/attributes`, `.git/info/grafts` or `.git/shallow` is also `E_SOURCE_UNTRUSTED` (`bootstrap.sh install` has the same rule for attributes). Grafts and a shallow file rewrite the ancestry that `merge-base --is-ancestor` and `merge --ff-only` report, so a graft could move HEAD over local-only history. `GIT_NO_REPLACE_OBJECTS` does not cover them.

## Decisions

| Question | Choice |
| --- | --- |
| Where sources are declared | The `[[sources]]` of `dotfiles-manager.lock` at `--root`, plus `path` (where a nested checkout lives, default `.`). The binding's `origins` field stays unsupported. |
| Tracking versus exact | By `commit`: a source without one tracks the head of its ref, a source with one is exact. The root must track, because it holds the lock. |
| Which lock names the nested sources | The lock in the staged copy after the root's fast-forward: the fetched revision plus the live checkout's uncommitted edits that git keeps. The root entry must match between the live lock and that one. |
| Trust without an interactive prompt | No prompt exists. `--trust-origin <origin>` is the explicit grant: it names the origin, is refused with `--preview`, and `--yes-plan` never grants. A grant may be written for an origin that no lock names yet. It has no effect until a lock names it. |
| Grant record | `state/grants.json` (state schema 2): `{origin, grant_id, granted_at}` in `origins`, and `{package, grant_id, granted_at}` in the optional `packages` for an `npm:` identity, replaced atomically under the writer lock between a `grant-origin` journal `intent` (op id = the grant id, resource = the origin, no recovery outputs) and its `done` entry. The grants are read again under the lock before an origin is tested or added, so two concurrent `--trust-origin` runs cannot overwrite each other's grant (tested with the `sync-before-grant-lock` failpoint). A run that dies in between leaves the intent open, which `doctor`, `status` and `state recover` report. |
| Staging is a copy of the checkout | The plan digest covers the loaded source tree, which holds the user's dirty and untracked files. A staging tree built from the fetched commit alone would never match the tree after publication. The copy keeps them, so the rehearsal and the plan see exactly what publication produces, and git's own fast-forward rules decide conflicts the same way in both places. A socket or FIFO inside `.git` (a file monitor) is skipped; elsewhere it is `E_SOURCE_UNTRUSTED`. At most 1,000,000 entries. |
| Approval bound to commits | The sync digest covers each source's `(id, origin, ref, old, branch, new)` and the upgrade mode, so a `--yes-plan` from a preview is stale after any new upstream commit. The second rehearsal under the lock recomputes it and also compares the per-source commits with the review pass. |
| A checkout ahead of its ref | Current, not moved back (DFM-70). The digest line has old = new = HEAD. |
| One lock, one plan, one approval (DFM-77) | The writer lock is held from the rehearsal under the lock through publication and the whole run, brew installs included, so no other manager command runs between them. The four parts are one combined plan with one digest: the planner's `after` edges order operations across parts, and the engine checks act-time preconditions. The run writes one `sync` receipt. The upgrade step takes the lock again after it. |
| A run without a digest (DFM-76) | A plain `dfm sync` runs. The owner wants the daily command to just run (owner decision 2026-10-26). Three kinds of change keep an explicit flag, because each widens what the manager touches: a new origin (`--trust-origin`), a file the manager does not own yet (`--allow-adopt`) and a running service (`--restart`). The locked re-plan still binds the run to the printed plan. A withheld adoption does not stop the rest, as with a blocked later scope. |
| One run for four scopes (DFM-63) | DESIGN.md section 7 asks for one combined preview and approval. Each scope keeps its own command path, plan, receipt and failure rules, so no second planner or executor exists. The order (config, packages, secrets, services) follows the prerequisites: a service needs its published definition and its installed formula. |
| A locked vault | Skipped in `sync`, refused in `secrets`. The daily run should not stop for a locked 1Password app. The warning at the end of standard output names what waits (owner decision 2026-10-26). |
| A blocked later scope | It does not run, the others do, and the warning names it (owner decision 2026-10-26). One exited daemon or one unknown package probe then does not hold back the configuration. A blocked configuration plan still refuses the run, because publication without the configuration would leave the checkout ahead of HOME. |
| Re-renders on a run with nothing else new | Not rendered. The plan cannot tell a re-render that writes nothing from one that writes. A rotated vault value reaches the file at the next sync that changes something else, or at `dfm secrets`. A destination whose mode is not the declared mode is a visible change, so a plain sync renders it. |
| Partial publication | Sources publish in lock order, root first. A failure after one source published is reported by name and exits 1. The checkouts already moved stay moved: a fast-forward is not undone. |
| Failed fetch, missing pin | `E_SOURCE_MISSING`, exit 3, before any plan. No fallback to the checkout's current content, and no digest is printed. A pin absent from its ref is refused with the head named and never substituted. |
| Read-only commands | `plan`, `doctor`, `status`, `explain` and `state check` read `--root` as it is and never fetch. A test keeps it so. |

## Known limits

- **Signals.** The gate test allows `signal::install` only in `apply_cmd.rs` and `trial_cmd.rs`, so sync's fetch, rehearsal, probe and publication phases run with no handler. The run installs them before it executes the plan. A SIGINT ends the manager and its git child together, because the child shares the manager's process group before the handlers exist. A stop during a fast-forward leaves what git left. Git updates refs last, so the checkout is at the old or the new commit, and the next sync rehearses again. The staging directory of a stopped run stays until the next approved run removes it. The kernel releases its lock.
- **Tree digest.** The lock's `tree` is not recomputed or compared (refused when present). Commit identity rests on git's object hashing with `transfer.fsckObjects=true`.
- **Copy cost.** Each approved run copies the whole checkout twice (review, then under the lock). A checkout with large ignored trees (`node_modules`, virtual environments) is slow to copy.
- **Credentials.** No credential helper from the binding (the binding's `origins` and helper fields are not implemented). `ssh` origins use the user's `~/.ssh` through the password database. The host-key policy is a device-gate item.
- **A run can go stale after publication.** The published tree is planned again under the lock. A change that makes its runnable operations differ from the approved run fails with `E_PLAN_STALE` (exit 1 when a source was published), and nothing runs. Run `dfm sync` again.
- **A brew service whose formula the same run installs.** It is blocked (`Missing`) in the review and starts at the next sync. Only a definition or configuration file that the configuration part publishes gives a service a `produced-by:` prerequisite.
- **Probe cost.** A run probes the packages and services providers three times: in the review, under the lock before publication, and for the published tree. The engine probes again before an install.
- **Receipts.** The sync receipt records the approved outer digest, scoped path identity, and confirmed Git commit for each source. Existing checkouts also record their previous commit. Source-only changes write the same receipt. A failure after publication records the confirmed sources even when no scope ran. The grant is in the journal and `grants.json`, not in a receipt (`origin_grants[]` waits for the sync receipt of DFM-31, a `shortcut` in `sync_cmd.rs`). `doctor` has no row for an unreceipted grant.
- **Nested checkout branches.** A new nested checkout is created detached, at its pin (exact) or at the head of its ref (tracking). An existing one is fast-forwarded on whatever HEAD it has, so a branch moves with it. A tracking checkout stays detached unless the owner checks out a branch, so a local commit there makes it ahead of its ref (current, not moved), and a later upstream commit makes it diverge (`E_CONFLICT`).
- **Evidence scope.** Tests use the `test-isolation` build, a temporary HOME, `file://` bare remotes and `/usr/bin/git`. No test runs an `https` or `ssh` fetch or a GitHub origin. The DFM-70 commit message records a `dfm sync` run against the live `~/.dotfiles` on the personal M5 on 2026-10-24.
