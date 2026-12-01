# Doctor and status

`doctor` and `status` in this build. This document describes the behavior at HEAD.

| Part | Location |
| --- | --- |
| Row type, code registry, exit rule, table and JSON output | `crates/model/src/doctor.rs` |
| The shared inspection and the two commands | `crates/cli/src/doctor_cmd.rs` |
| Plan building from an already resolved profile (`plan_for`) | `crates/cli/src/plan_cmd.rs` |

## The commands

```
dfm doctor [--root <dir>] [--json]
dfm status [--root <dir>] [--json]
```

Both run one inspection and show the same rows. `doctor` prints `detail` and `fix` for each row. `status` prints the status line and the subject only. `--json` prints one document (`schema: 1`) with the same rows for both commands. `--root` defaults to the root the binding records (docs/bootstrap.md).

Both commands are read-only. The only programs they start are the read-only package and service probes that `packages` and `services` use (docs/packages.md, docs/lifecycle.md), with the same fixed provider search path, variables and timeouts. A probe lists or reports and never installs, loads, starts or reaches the network. Provider probes start with `/` as their working directory and do not create or change the cache directory. No executable found on PATH is run: the PATH selection is read with `stat` and `readlink` only, so a shim or a stub that would open an installer dialog never starts. They fetch nothing, authenticate nothing, reload nothing, write nothing and take no lock. State is opened with the read-only store open, so the lock file is never created. A launchd definition whose path or file identity matches a sensitive output is excluded from probing. If doctor cannot establish its sensitivity, the service row is unknown.

## Exit codes

| Exit | Meaning |
| --- | --- |
| 0 | No row is ERROR and no required row is UNKNOWN. A WARN row does not change the exit. |
| 1 | Any ERROR row, or any UNKNOWN row of a required check. Standard error shows `E_DIAGNOSED`. |
| 2 | Usage error (no `--root` with a schema 1 binding, unknown flag, repeated flag, `--against`), or no report can be made at all. Arguments are parsed before HOME is resolved. |

`doctor` never exits 3 or 4. A malformed manifest, a missing profile, an unreadable state file or an unusable HOME is a row and exit 1. An unusable HOME gives an ERROR `binding` row and UNKNOWN `state` and `profile` rows.

## Row fields

| Field | Meaning |
| --- | --- |
| `kind` | `binding`, `state`, `lock`, `profile`, `module`, `resource`, `output`, `intent`, `receipt`, `upgrade`, `trial`, `binary` or `plan`. |
| `code` | A stable code: an existing `E_*` code, or a `D_*` code from the table below. |
| `status` | `OK`, `WARN`, `ERROR`, `UNKNOWN` or `N/A`. |
| `subject` | The path, file or resource. Output paths and stray state entries are relative to HOME or to the state directory. The `binding`, `profile` and `lock` subjects are absolute paths. A subject is cut at 4096 visible characters, after control and invisible characters became escapes, and never inside one escape. |
| `detail` | What was found. It never holds a file content or a secret value. |
| `fix` | One line of fix text. |
| `required` | `true` unless the row is a check this build cannot run. An UNKNOWN required row is exit 1. |
| `partial` | `true` when the row comes from an inventory that was read in part. |

All text passes through `dfm_model::display::visible`. Neither format has an ANSI escape or a raw control character.

The report also carries two header facts of the inspection: `observed_unix`, the time it ran in seconds since the Unix epoch, and `path`, the PATH of the invoking process that the package rows were resolved against (empty when PATH is unset). The table prints them as the first lines, `observed_unix:` and `path:`. A report made without a usable HOME has neither.

## Row catalogue

| Kind | When | Status and code |
| --- | --- | --- |
| `binding` | The binding file | OK `D_OK`. ERROR `E_BINDING_INVALID` (unbound, unreadable or unsafe). |
| `state` | `state.json`, `ledger.json`, `journal.jsonl` | OK `D_OK`. ERROR with the document's own code (`E_STATE_INVALID`, `E_IDENTITY_MISMATCH`, `E_SCHEMA_UNSUPPORTED`, and so on). |
| `state` | The state directory | ERROR `E_STATE_INVALID` for state loss (binding without state) or state without a binding. ERROR `E_STORAGE_INVALID` for a redirected or badly owned directory. N/A `D_STATE_ABSENT` when neither exists. |
| `state` | A receipt or trial record that cannot be read, or belongs to another identity | WARN with the file's code, labeled partial. Receipts and trial records are audit evidence, never authority. |
| `trial` | Each readable, active trial record of the bound identity (docs/trial.md). An adopted record has ended and gets no row. | OK `D_TRIAL`. The subject is `trials/<file>`. The detail names the trial, the tool, its start time, the provider and package and whether the trial installed it, and the number of owned outputs. |
| `binary` | Each active script trial and each `script/v1` declaration (docs/trial.md, docs/packages.md) | `D_SCRIPT_BINARY`. OK, or WARN when the binary path or its link target is missing, when the file lacks the owner execute bit, when it is a sensitive managed output (not hashed), or when PATH holds more than one file named like the tool. See "Script binaries". |
| `state` | Stray entries (interrupted writes, staging directories) | WARN `D_STATE_PARTIAL`, labeled partial. |
| `intent` | A journal intent with no outcome | ERROR `E_OP_INTERRUPTED`. A running apply also leaves an intent until it ends, and doctor cannot tell the two apart. Fix: wait for a running apply, then run `apply`, which settles it. The intent of a trial install, a script trial run (`trial-script`) or a purge uninstall names no path, so neither apply nor `state recover` settles it: its fix names `state resolve '<journal-id>' --as failed` and `dfm purge <trial-id>` (for a purge uninstall, run first). An interrupted `trial-adopt` names `dfm adopt` again (docs/adopt.md). |
| `intent` | A journal `unknown` entry that no later entry settled | ERROR `E_OP_INTERRUPTED`, required. The detail names the operation and its journal id, and says whether it blocks one path or, with no intent record, a whole resource. Fix: `state recover` or `apply`, which probe it again, or `state resolve '<journal-id>' --as done|failed`. `done` is refused for an entry with no intent record, with more than one path, or with no recorded fingerprint (a sensitive output records none), so the fix offers only `--as failed` for such an entry. An entry of a trial install, a script trial run or a purge uninstall gets the fix of its open intent (row above). Doctor never settles. The row stays until a later entry settles the operation. |
| `receipt` | The newest readable receipt that is not an upgrade receipt | OK `D_OK`, WARN `D_LAST_RUN` when its outcome is not `ok`, N/A `D_NO_RECEIPT`. |
| `upgrade` | The newest readable `upgrade` receipt (docs/upgrade.md); no row before the first one | OK `D_OK`, WARN `D_UPGRADE` when its outcome is not `ok`. Fix: "Run dfm sync." |
| `lock` | The lock file | OK `D_OK` (no file, or an empty file with no note) or OK `D_LOCK_NOTE`. WARN `E_STORAGE_INVALID` when the file is a link, a directory or a FIFO, is owned by another user, has a mode other than 0600, has more than one hard link, or cannot be opened or read. The writer lock opens the file read-write, so it cannot use 0400, 0200 or 0000, and it refuses group or other bits. The file is opened without following a link and checked on the descriptor. |
| `profile` | The resolved profile | OK `D_OK`. ERROR with the resolver's code (`E_MANIFEST_INVALID`, `E_SOURCE_MISSING`, `E_PROFILE_INVALID`, and so on). UNKNOWN `D_DEPENDS_UNKNOWN` without a readable binding. |
| `module` | Each selected module | OK `D_OK`. |
| `resource` | A package, from the provider's read-only listing | Not required. OK `D_OK` with the provider and the installed version. WARN `D_PLAN_PENDING` when the provider does not list it. WARN `E_CONFLICT` when an executable of its name has another owner: an interfering installation, reported and never adopted. WARN `E_CONFLICT`, `E_SOURCE_UNTRUSTED`, `E_PLATFORM_UNSUPPORTED` or `E_PRIVILEGE_UNSUPPORTED` when `packages` would block it. UNKNOWN `E_PROBE_FAILED` when the probe cannot decide. ERROR `E_MANIFEST_INVALID` for a bad declaration. The detail ends with the executable PATH selects (see the next paragraph). |
| `resource` | A service, from the launcher's read-only report | Not required. OK `D_OK` when the launcher holds the declared definition in the wanted state. WARN `D_PLAN_PENDING` when it is not loaded. WARN `E_CONFLICT` when it is loaded and not running, loaded from another definition (reported, never adopted), or a prerequisite is missing. UNKNOWN `E_PROBE_FAILED` and ERROR `E_MANIFEST_INVALID` as for a package. The detail names the program the definition runs when it was read. |
| `resource` | Any other resource that is not a file output: a secret, or a package or service with no probe result | N/A `D_NA_SENSITIVE` when it is sensitive. A secret always is, and a sensitive package or service gets this row too. Otherwise UNKNOWN `D_PROBING_NOT_BUILT`, not required: the provider probes were refused, and the `package probes` or `service probes` row gives the refusal. |
| `plan` | The plan could not be made | ERROR with the planner's code. UNKNOWN `E_OBSERVATION_UNKNOWN`. UNKNOWN `D_DEPENDS_UNKNOWN` after a profile failure. |
| `output` | A planner blocker | ERROR with the blocker's code (`E_CONFLICT`, `E_PARENT_UNSAFE`, `E_TARGET_RESERVED`, and so on). The blocker's correction is the fix. |
| `output` | A name beside an owned output or an open-intent path with the older staged-copy shape `.<name>.<digits>.<digits>.<digits>.tmp` or `.stage` | WARN `D_STAGED_COPY`. Fix: "A staged copy from an interrupted run; check it, then remove it by hand." Doctor lists each directory once and reads no content. A directory with more than 100000 entries (names that are not UTF-8 count too) is read only in part, and doctor adds one partial WARN `D_STAGED_COPY` row for it. Nothing sweeps such a name, because a user file can have the same shape. |
| `output` | An owned output (ledger) or a claimed output (plan) | See the next table. |

### PATH selection

For a package row, doctor walks the PATH of the invoking process in order for an executable file with the package's short name (`atuin` for `homebrew/core/atuin`, `node` for `node@20`). It follows the links of the first match with `readlink`, at most 16, and shows the chain: `PATH selects <dir>/<name> -> <target>`, or `PATH selects no executable named <name>`. A relative PATH entry is skipped. Nothing is executed, so a version-manager shim shows as the shim, not as the version it would pick. The selection holds for the invoking process only, not for another shell's aliases, hash table or environment. A package whose executable has another name shows no selection.

### Script binaries

A `binary` row covers the executable of a tool that a script installed: one row per active script trial and one per `script/v1` declaration. The subject is the binary path: the path the trial recorded (`script.binary.path`), or HOME joined with the declared `binary`. A sensitive declaration, or one the resolver accepts but the adapter refuses, has its package row only. An active trial that recorded no binary gets a row for the executable that PATH (see the second-copy check) finds now, with the note `no digest was recorded; PATH finds the tool`: the trial records no binary it cannot hash (over 16 MiB or unreadable). When PATH finds no executable either, the row is WARN with the subject `trials/<id>.json` and the note `no binary was recorded and PATH finds no executable named <tool> now`. The record does not say whether the run found an executable.

Each run resolves the binary path through its links again and hashes the file it points to now, up to 16 MiB. A sensitive managed output is never hashed (see the table). It never hashes the recorded `real_path`, because an updater can point the link to a new file and leave the old one in place. The tool is never executed. The row compares the new digest with the one its trial recorded. For a declaration, that is the adopted trial whose recorded path is the declared one (the newest when there are several).

| Situation | Status and detail |
| --- | --- |
| Same digest as the trial | OK, `binary unchanged since trial (sha256 <digest>)` |
| Another digest (a self-update) | OK, `binary changed since trial: sha256 <old> -> <new>`, then `; real path <old> -> <new>` when the real paths differ |
| No trial record to compare (a declaration whose trial record is gone) | OK, the real path and the digest |
| The real file is over 16 MiB, or cannot be read | OK, a note that the file is not hashed |
| The binary path is missing, its link target is missing, or it resolves to something that is not a file | WARN. Fix: install the tool again (`dfm sync` for a declaration) |
| The file it resolves to lacks the owner execute bit (`mode & 0o100`, the trial's rule) | WARN, not hashed. Fix: restore the execute bit (`chmod u+x <real path>`) or reinstall the tool |
| The binary path, or the file it resolves to, is a sensitive managed output (the set the output rows use, whichever resource owns it, compared with case folded), either one lies at or below a fragment directory a sensitive merge reads (`dir_claims`, whatever the fragment pattern, as spelled and with its links resolved), or the file it resolves to has the same device and inode as the resolved target of a sensitive path (a hard link). A file with more than one hard link on the device of a sensitive path or of such a fragment directory is not hashed either, because one of its other names can be a fragment. Only metadata of the sensitive paths is read, each by its original spelling (a path that does not exist is skipped). When the metadata of any other sensitive path cannot be read, no binary is hashed in that run and the row is WARN with a note that names the path and the reason | WARN, `the binary resolves to a sensitive managed output, which is not read`, with no digest. Fix: point the binary path to the tool's own file, then install the tool again |
| The ledger cannot be read, so the sensitive set may miss a stale output path | No binary is hashed in that run. Each row still reports presence, the owner execute bit and duplicates, and carries the note `no digest: the ledger cannot be read, so no binary is hashed`. The status follows the other checks |
| The ledger is readable but the profile is not resolved, so the fragment directories of sensitive merges are unknown | No binary is hashed in that run, as above, with the note `no digest: the profile is not resolved, so its sensitive fragment directories are unknown and no binary is hashed` |
| The file it resolves to has more than one hard link, and a sensitive path's resolved target is on the same device | OK, a note that the file is not hashed |
| PATH holds more than one executable named like the binary, and they resolve to different files (compared by device and inode, so hard links to one file are one copy; the canonical path is used when `metadata` fails) | WARN, `PATH holds <n> different files named <tool>:` and each path with its owner |

The PATH for the second-copy check is the doctor process PATH, then the fixed provider directories. Relative and empty entries are skipped, and each directory is read once. Two paths that resolve to the same file are one copy. The owner of each path is the first that matches:

- `script trial <id>`: the path, or the file it resolves to, is a script trial's recorded `binary.path` or `real_path`.
- `homebrew/v1`: a path component is `homebrew`, the rule of the package owner check.
- `mise/v1`: the path is below `~/.local/share/mise/shims` or `~/.local/share/mise/installs`.
- `unknown`: anything else.

The Homebrew second-copy note of the `claude`, `codex` and `opencode` updaters (docs/upgrade.md) is separate and unchanged.

### Output rows

An output row joins three facts: the ledger entry (who owns it), the live entry (present, fingerprint) and the plan operation (would the plan change it). A path that no ledger entry and no plan operation names has no row, so a project-local override or any other foreign file is never a finding.

| Situation | Status and code |
| --- | --- |
| Owned, present, fingerprint matches, plan changes nothing | OK `D_OK` |
| Owned, present, matches, plan would update it (the wanted result changed) | WARN `D_PLAN_PENDING` |
| Owned, matches, nothing selects it any more | WARN `D_PLAN_REMOVAL` |
| Owned and gone | WARN `D_OUTPUT_MISSING` |
| Owned, edited, replaced or retargeted | ERROR `E_CONFLICT` |
| Owned, a parent is a link or not a directory | ERROR `E_PARENT_UNSAFE` (found from the ledger when no plan exists) |
| Owned, live entry cannot be read | UNKNOWN `E_OBSERVATION_UNKNOWN` |
| Claimed by the plan, not owned, plan would create it | WARN `D_PLAN_PENDING` |
| Claimed, not owned, already the wanted result | WARN `D_PLAN_PENDING` when the plan adopts it (an exact link that no ledger entry mentions; the fix names `--allow-adopt`), else WARN `D_UNRECORDED` |
| Sensitive output: a ledger entry of the sensitive class (compared with case folded), a path a selected sensitive resource claims, or a sensitive plan operation | N/A `D_NA_SENSITIVE`. A planner blocker for the path is shown instead, because it needs no content. For a `claude-settings/v1` merge output, see the next paragraph. |

An owned output is compared by fingerprint: `file_fingerprint` of the file content (SHA-256 of `file\0` and the bytes), or `link_fingerprint` of the target text for a link. The comparison reads the file and never writes it.

Doctor's own inspection reads and hashes no content of a sensitive output, whoever owns the path. The plan it embeds is the one exception: for a `claude-settings/v1` merge output, the plan reads the live file in memory and compares the managed fields by salted hash (docs/adapters.md). A healthy merge output is N/A. A lost or unusable salt is the plan's `E_STATE_INVALID` or `E_STORAGE_INVALID` blocker, and `state check` reports the salt file itself (docs/state.md). A foreign edit of a managed field, a malformed file, or a file open to group or others is ERROR with the plan's `E_CONFLICT` and fix text. Doctor prints no content, hash or value for it.

## Codes

`D_*` codes belong to `doctor`. They are registered in one place, `DoctorCode::ALL` (`dfm_model::doctor`). A test requires each code and its description to appear in this table.

| Code | Meaning |
| --- | --- |
| `D_OK` | The check passed. |
| `D_NA_SENSITIVE` | A sensitive output. Its content is never read or hashed. |
| `D_OUTPUT_MISSING` | An owned output no longer exists. Apply publishes it again. |
| `D_PLAN_PENDING` | The plan would create or update this output, or install or start this resource. Nothing owned was edited. |
| `D_PLAN_REMOVAL` | The plan would remove this owned output. Nothing selects it any more. |
| `D_UNRECORDED` | The output already is the wanted result, but the ledger does not record it. |
| `D_STATE_PARTIAL` | A state file that is only audit evidence is unreadable or stray. The inventory is partial. |
| `D_LAST_RUN` | The last recorded run did not end with `ok`. |
| `D_NO_RECEIPT` | No run has been recorded yet. |
| `D_STATE_ABSENT` | No binding and no state exist yet. |
| `D_LOCK_NOTE` | The lock file holds a note from an earlier holder. |
| `D_DEPENDS_UNKNOWN` | A check cannot run because an earlier check failed. |
| `D_PROBING_NOT_BUILT` | The provider probes were refused, so this package or service was not probed. |
| `D_STAGED_COPY` | A name beside an owned output has the shape of a staged copy of an older build. Nothing removes it. |
| `D_UPGRADE` | The last upgrade did not end with `ok`. |
| `D_TRIAL` | An active trial: a tool installed to try it, outside the profile. |
| `D_SCRIPT_BINARY` | The binary of a script trial or a `script/v1` declaration, resolved and hashed again. |

`E_*` codes keep the meaning given in [state.md](state.md), [resolver.md](resolver.md), [planner.md](planner.md) and [apply.md](apply.md).

## Independent rows

Each source is read on its own. A parse failure in the ledger, the journal, a module manifest or the profile gives one ERROR row for that source and leaves the other rows in place.

- The ledger, journal and state document are read with the lenient reads. One output with an unsafe parent does not hide the rest of the ledger.
- When the profile or the plan fails, owned outputs still get rows from the ledger and the live entry. They are labeled `partial`, because drift against the plan was not assessed.
- When the ledger fails, the plan cannot know ownership, so the plan row fails and output rows for the plan are absent.
- A ledger path outside HOME is refused when the ledger is read, so it fails the ledger row. The per-path ERROR row for such a path is a second line of defense.
- The plan's observations serve the output rows. A second read-only pass covers only owned paths the plan did not observe or hash.

## Table format

Each row starts a line with `STATUS CODE kind`. Indented lines follow: `subject:`, and for `doctor` also `detail:` and `fix:`. Text wraps at spaces, and a word longer than a line breaks inside the word. No line is longer than the width. The width is fixed at 80 columns. No terminal size is read. Only a `test-isolation` build reads `DFM_WIDTH` (minimum 40). The last lines give the result and the counts. Full paths are in `--json`, where nothing wraps. The table is not colored.

## Not probed in this build

A row for these is UNKNOWN `D_PROBING_NOT_BUILT` and not required, or it is absent.

- A package or a service whose provider probe was refused. The `package probes` or `service probes` row gives the refusal.
- The version a shim would select: doctor does not parse version-manager configuration and runs no shim. The wanted version is not compared, and no running version is read beyond the service report's state.
- `explain` does not use the inspection.
- Remote eligibility and update freshness.
- Unmanaged installations that no declared package names.
- Whether the process that wrote a lock note still runs. Doctor does not take the lock.

## Known limits

- A parent of an owned output that is a link is an error even when the link stays inside HOME, because apply refuses to write through it.
- The planner reports a link that leaves HOME as `E_TARGET_RESERVED`. Doctor shows the planner's code.
- A receipt that fails the claim check (for example, its output now sits below a link) is shown as an unreadable receipt, a WARN row.
- Doctor reads file content to compare fingerprints. It does not read a path that another resource's ledger entry claims. It applies the planner's exclusion (`dfm_model::plan::sensitive_paths`: sensitive ledger entries, ledger entries owned by a selected sensitive resource, and the claims of selected sensitive resources) and compares paths case-folded. Without a resolved profile, only the sensitive ledger classes protect a path. In that case, doctor hashes a normal ledger entry that a sensitive resource owns or now claims.
- `plan_for` opens the store and reads the ledger on its own, so doctor reads the ledger twice.
