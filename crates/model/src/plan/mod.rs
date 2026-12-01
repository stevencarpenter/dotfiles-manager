//! The typed plan (docs/planner.md).
//!
//! Pure: [`requests`] says which local facts the planner needs, the caller observes them
//! (read-only), and [`build`] turns the resolved model, the observations, the ownership ledger
//! and the source identities into a [`Plan`]. The same inputs always give the same plan and the
//! same [`Plan::digest`]. [`stale`] compares a saved plan with a fresh one and names what
//! changed.

mod build;
mod graph;
mod stale;

pub use build::{
    ApprovedFile, Context, Definition, MergeFact, MergeVerdict, Owned, PRODUCED_BY, PackageState,
    SECRET_ADAPTER, Scope, SecretVerdict, ServiceFacts, ServiceState, build, followups, in_scope,
    ledger_state, matches_pattern, prerequisite_present, produced_by, requests, sensitive_paths,
    service_prerequisites,
};
pub use stale::{Stale, StaleKind, stale};

use crate::digest::sha256_hex;
use crate::refusal::{Code, Refusal};
use crate::state::{Class, canonical};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const SCHEMA: i64 = 1;
/// The resource id prefix of a trial tool rolled from its record (docs/toolchains.md, "Trials").
/// A manifest id never holds `:`, so no declared resource has it.
pub const TRIAL_PREFIX: &str = "trial:";
/// A saved plan is at most this large (the state document read limit, docs/state.md).
pub const MAX_PLAN_BYTES: usize = 16 << 20;
/// A directory listing or a regular file hash is bounded. A larger one is `Unknown`.
pub const MAX_LISTING: usize = 50_000;
pub const MAX_HASHED_BYTES: u64 = 16 << 20;

/// What the source loader reads of one tree: entries (files, links and directories), bytes per
/// file and bytes in total. The CLI loader refuses a tree over them, and apply uses the same
/// numbers when it reads a directory source again, so a tree that loaded is never refused for
/// size on the second read.
pub const MAX_SOURCE_ENTRIES: usize = 20_000;
pub const MAX_SOURCE_FILE_BYTES: u64 = 1 << 20;
pub const MAX_SOURCE_TOTAL_BYTES: u64 = 64 << 20;

/// What was found at one HOME-relative path, without following a link at the path itself.
/// `own` says whether the current user owns it. Raw user ids are not recorded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Node {
    Missing {},
    Dir {
        mode: u32,
        own: bool,
    },
    /// `sha256` is the [`file_fingerprint`] of the content (the field name is the serialized
    /// plan format). It is present only when the caller asked for it and the file is a bounded
    /// regular file. It is never recorded for a sensitive path.
    File {
        mode: u32,
        own: bool,
        size: u64,
        sha256: Option<String>,
    },
    Link {
        target: String,
        to: LinkTo,
        own: bool,
    },
    Other {
        mode: u32,
        own: bool,
    },
    /// A required fact that could not be observed. Planning fails closed on it.
    Unknown {
        reason: String,
    },
}

/// What a symlink resolves to when followed once from its directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkTo {
    Dir,
    File,
    Other,
    Dangling,
    Loop,
}

impl LinkTo {
    pub fn name(self) -> &'static str {
        match self {
            LinkTo::Dir => "dir",
            LinkTo::File => "file",
            LinkTo::Other => "other",
            LinkTo::Dangling => "dangling",
            LinkTo::Loop => "loop",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seen {
    pub node: Node,
    /// The spelling on disk when it differs from the requested one only by case. The target
    /// filesystem folds case, so the two names are one entry.
    pub alias: Option<String>,
}

/// Why a listing is not the full set of names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Incomplete {
    /// More entries than [`MAX_LISTING`].
    TooMany,
    /// The directory could not be opened or read.
    Failed,
    /// An entry name is not UTF-8.
    NonUtf8,
}

/// The names in one directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Listing {
    pub names: Vec<String>,
    pub incomplete: Option<Incomplete>,
}

/// Every local fact the plan rests on, keyed by HOME-relative path.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observations {
    pub seen: BTreeMap<String, Seen>,
    pub listings: BTreeMap<String, Listing>,
}

/// One path to observe. The caller observes every proper prefix of `path` too, stopping at the
/// first one that is not a directory.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Request {
    pub path: String,
    /// Record the content hash of a regular file at `path`. Never set for a sensitive path.
    pub hash: bool,
    /// List the entries when `path` is a directory.
    pub list: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binary {
    pub version: String,
    pub sha256: String,
}

/// A source tree the plan was made from: `kind = "path"` identity: the canonical
/// absolute root plus the tree digest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub kind: String,
    pub root: String,
    pub tree: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    CreateDir,
    CreateLink,
    ReplaceLink,
    CreateFile,
    UpdateFile,
    /// Remove an output the ledger proves this manager wrote and nothing selects any more.
    /// Apply (DFM-18) executes it after re-checking the fingerprint precondition.
    Remove,
    /// Record ownership of an existing link that is exactly the link the resource would create.
    /// Apply writes nothing to HOME for it and needs `--allow-adopt <operation-id>`.
    Adopt,
    /// Replace a regular file that no ledger entry mentions with the link the resource would
    /// create, when the file holds the source's content. Only `dfm adopt` plans it, for a file it
    /// read and approved (`Context.adopt_files`); `apply` and `sync` refuse such a file. Apply
    /// re-checks the file fingerprint before the rename and needs `--allow-adopt <operation-id>`.
    AdoptFile,
    /// Retire only the handler entries the ledger says the manager added to a co-owned file
    /// whose resource is no longer selected. The file, its managed and seeded values and every
    /// foreign entry stay (docs/adapters.md, `claude-settings/v1`).
    Retire,
    /// Install a package with its declared provider (docs/packages.md). No path, no ledger
    /// entry: the provider's own listing is the record, probed before and after.
    Install,
    /// Upgrade an installed rolling package to the newest version its provider resolves at
    /// apply time (docs/toolchains.md). As `Install`: no path, no ledger entry; the listing
    /// before and after decides `updated` or `current`. Nothing is removed.
    Upgrade,
    /// Load a service that its launcher does not hold (docs/lifecycle.md). Nothing is running,
    /// so this is not disruptive. No path, no ledger entry: the launcher's own report is the
    /// record, probed before and after.
    Start,
    /// Reload a service its launcher holds: unload, then load the declared definition, or the
    /// launcher's own restart. Disruptive (docs/lifecycle.md): it needs
    /// `--allow-disruptive <operation-id>`.
    Restart,
    /// Nothing to do, or out of scope.
    None,
}

/// What recovery writes to the ledger before it journals a step `done`. Written first, a crash
/// between the two leaves the intent open, and the next recovery writes it again. Recovery
/// settles these steps before it reconciles the other open intents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LedgerFirst {
    /// Nothing. Ownership of a created output, if any, is recorded after `done`.
    Nothing,
    /// The output the step made: an approved takeover owns it.
    Record,
    /// The new fingerprint, when the ledger still holds another one for the path.
    Replace,
    /// The path the step removed is dropped.
    Forget,
}

impl Action {
    pub const ALL: [Action; 14] = [
        Action::CreateDir,
        Action::CreateLink,
        Action::ReplaceLink,
        Action::CreateFile,
        Action::UpdateFile,
        Action::Remove,
        Action::Adopt,
        Action::AdoptFile,
        Action::Retire,
        Action::Install,
        Action::Upgrade,
        Action::Start,
        Action::Restart,
        Action::None,
    ];

    /// The operation name the journal records for this action.
    pub fn step(self) -> &'static str {
        match self {
            Action::CreateDir => crate::state::JournalEntry::CREATE_DIR,
            Action::CreateLink => "create-link",
            Action::ReplaceLink => "replace-link",
            Action::CreateFile => "create-file",
            Action::UpdateFile => "update-file",
            Action::Remove => "remove",
            Action::Adopt => "adopt",
            Action::AdoptFile => "adopt-file",
            Action::Retire => "retire",
            Action::Install => "install",
            Action::Upgrade => "upgrade",
            Action::Start => "start",
            Action::Restart => "restart",
            Action::None => "none",
        }
    }

    /// The action a journal operation name records. `None` for a step that no plan operation
    /// writes, such as a trial step or a journal repair.
    pub fn from_step(step: &str) -> Option<Action> {
        Action::ALL.into_iter().find(|a| a.step() == step)
    }

    pub fn ledger_first(self) -> LedgerFirst {
        match self {
            Action::AdoptFile => LedgerFirst::Record,
            Action::UpdateFile | Action::ReplaceLink => LedgerFirst::Replace,
            Action::Remove => LedgerFirst::Forget,
            _ => LedgerFirst::Nothing,
        }
    }

    /// Whether the operation carries a link target that apply checks against its source root and
    /// fingerprints: it creates, replaces or adopts a link.
    pub fn carries_link(self) -> bool {
        matches!(
            self,
            Action::CreateLink | Action::ReplaceLink | Action::Adopt | Action::AdoptFile
        )
    }

    /// Whether the operation puts a link or file into HOME. Adoption records ownership of what
    /// is already there, so it publishes nothing and has no reload state.
    pub fn publishes(self) -> bool {
        matches!(
            self,
            Action::CreateLink
                | Action::ReplaceLink
                | Action::AdoptFile
                | Action::CreateFile
                | Action::UpdateFile
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Planned,
    Current,
    /// Installed and kept on purpose under a rolling update (docs/toolchains.md): a policy, a
    /// local build, an exact pin or a provider without an update path. Apply treats it as
    /// `Current` and the receipt counts it as `held`.
    Held,
    NotInScope,
    Blocked,
}

/// Who owns the output, from the ledger (the only source of delete authority, docs/state.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ownership {
    /// The output does not exist. Nothing is owned.
    Absent,
    /// A ledger entry for this resource and path matches the live output.
    Owned,
    /// The output already is the desired result and the ledger has no entry for it.
    UnrecordedCurrent,
    /// A ledger entry exists and the live output differs from it.
    Modified,
    /// The output exists and the ledger has no entry for it, or another resource owns it.
    Foreign,
    /// Ownership cannot be decided: a sensitive output has no comparable fingerprint yet.
    Unverifiable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    /// Path of the source file in the source tree.
    pub path: String,
    pub content_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fragment {
    pub name: String,
    /// `selected:<resource>` or `foreign`.
    pub origin: String,
    /// The [`file_fingerprint`] of a foreign fragment's content as the planner observed it. Apply reads the
    /// fragment again and compares. A selected fragment has none: its content is the planned
    /// output of its producer (`Operation::output_sha256`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// A fact that must still hold at apply time: `subject` names it, `state` is its fingerprint
/// as [`node_state`] builds it. Apply observes again and compares the strings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Precondition {
    pub subject: String,
    pub state: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Operation {
    /// Stable within one plan: `<resource>@<path>`, `mkdir@<path>`, `<resource>@scope` or
    /// `remove@<resource>@<path>`.
    pub id: String,
    /// The journal operation id for this operation (docs/state.md: lowercase letters, digits,
    /// `.`, `_`, `-`). It is derived from the model digest, the sources and `id`, not from the
    /// plan digest, which covers this field.
    pub journal_id: String,
    pub resource: String,
    pub module: String,
    pub adapter: String,
    pub class: Class,
    pub action: Action,
    pub status: Status,
    pub path: Option<String>,
    /// The file mode the resource declares for its output, if it declares one.
    pub mode: Option<u32>,
    /// The absolute link target for a link or distribution leaf. Apply reads this field and
    /// never parses `effect` or `postcondition`, which are prose for people.
    pub link: Option<String>,
    /// Always `user`: a HOME adapter never escalates.
    pub privilege: String,
    /// What the operation does, without content or secret values.
    pub effect: String,
    pub ownership: Ownership,
    pub inputs: Vec<Input>,
    pub fragments: Vec<Fragment>,
    /// The fragment directory (HOME-relative) an `assemble` operation reads. Apply lists it and
    /// reads each fragment in `fragments` from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fragment_dir: Option<String>,
    /// SHA-256 of the content the adapter generates for this operation (render and assemble).
    /// The CLI computes it at plan time from the same inputs apply reads again, and apply
    /// compares the generated bytes with it before the intent entry (docs/adapters.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_sha256: Option<String>,
    /// SHA-256 of the canonical JSON of the managed values a co-owned merge declares. The module
    /// declares them, so the digest is not secret. A sensitive output has no content hash
    /// (`output_sha256` stays unset); this covers the declared set only, never the live file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_sha256: Option<String>,
    /// Writing an existing co-owned file for the first time, or switching an installed package
    /// to a different source, requires `--allow-adopt <operation-id>`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub takeover: bool,
    /// Size in bytes of the generated content. For people: `plan` prints it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_bytes: Option<u64>,
    /// The settings a generated file sets, as names only (for `git-config/v1`:
    /// `section.key` or `section.subsection.key`), never values. For people: a reviewer sees a
    /// new SSH-program setting before approving.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sets: Vec<String>,
    /// Excluded entries inside a directory source of this operation (`[sources].exclude`). They
    /// exist on disk, were not read and are not in the source hash, so a reviewer should know the
    /// directory holds more than the plan shows. Absent when there are none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded: Option<u64>,
    /// Operation ids that must finish first.
    pub after: Vec<String>,
    pub preconditions: Vec<Precondition>,
    pub postcondition: String,
}

/// Why a plan cannot be approved: the source, resource and field, the conflicting claim or
/// failed precondition, and one correction. It never carries a secret value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Blocker {
    #[serde(with = "code_str")]
    pub code: Code,
    pub resource: String,
    pub source: String,
    pub field: Option<String>,
    pub path: Option<String>,
    pub detail: String,
    pub correction: String,
}

mod code_str {
    use super::Code;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(c: &Code, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(c.as_str())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Code, D::Error> {
        let s = String::deserialize(d)?;
        Code::parse(&s).ok_or_else(|| serde::de::Error::custom(format!("unknown code {s}")))
    }
}

impl Blocker {
    /// The refusal a blocked plan ends with: one stable code and the first failing location.
    pub fn refusal(&self) -> Refusal {
        let place = match (&self.path, &self.field) {
            (Some(p), Some(f)) => format!("{} ({p}, {f})", self.resource),
            (Some(p), None) => format!("{} ({p})", self.resource),
            _ => self.resource.clone(),
        };
        Refusal::new(
            self.code,
            format!(
                "{place} in {}: {}. Fix: {}",
                self.source, self.detail, self.correction
            ),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub schema: i64,
    pub command: String,
    /// `config`: links, rendered and merged files, assembled files and distributions.
    /// `secrets`: rendered secret outputs. `packages`: package installs. Every other resource
    /// appears as `not_in_scope` (DESIGN.md section 7; [`Scope`]).
    pub scope: String,
    pub binary: Binary,
    pub profile: String,
    pub machine_id: String,
    /// Digest of the resolved model (secret-bearing values excluded).
    pub model_digest: String,
    pub sources: Vec<Source>,
    pub observations: Observations,
    pub operations: Vec<Operation>,
    pub blockers: Vec<Blocker>,
}

impl Operation {
    /// Whether apply journals this operation: it is `planned`, or it is a `current` removal,
    /// whose stale ledger entry apply prunes. Every other row writes nothing.
    pub fn journaled(&self) -> bool {
        self.status == Status::Planned
            || (self.status == Status::Current && self.action == Action::Remove)
    }
}

impl Plan {
    /// Whether applying this plan would write nothing: no blocker, and no operation is
    /// `blocked` or journaled (`Operation::journaled`).
    pub fn changes_nothing(&self) -> bool {
        self.blockers.is_empty()
            && self
                .operations
                .iter()
                .all(|o| o.status != Status::Blocked && !o.journaled())
    }

    /// SHA-256 of the canonical JSON of the plan (sorted keys, no insignificant whitespace).
    pub fn digest(&self) -> Result<String, Refusal> {
        // `canonical` reports an impossible serialization failure as E_STATE_INVALID; it is passed on.
        Ok(sha256_hex(&canonical(self)?))
    }

    pub fn saved(&self) -> Result<Saved, Refusal> {
        Ok(Saved {
            plan_digest: self.digest()?,
            plan: self.clone(),
            isolated: None,
            stale: Vec::new(),
        })
    }
}

/// The inspectable form: the plan and its digest, as `plan --json` prints it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Saved {
    pub plan_digest: String,
    pub plan: Plan,
    /// Set by a `test-isolation` build to show the overrides in force. It is
    /// outside the plan, so it is not part of the digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolated: Option<String>,
    /// Set by `plan --json --against`: how this plan differs from the saved one. Outside the
    /// plan, so not part of the digest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale: Vec<Stale>,
}

impl Saved {
    pub fn to_json(&self) -> Result<Vec<u8>, Refusal> {
        canonical(self)
    }

    /// Parses a saved plan. A file whose digest does not match its content was edited and is
    /// refused, so a reviewer cannot be shown one plan while another is checked.
    pub fn parse(bytes: &[u8]) -> Result<Saved, Refusal> {
        let bad = |d: String| Refusal::new(Code::PlanInvalid, d);
        if bytes.len() > MAX_PLAN_BYTES {
            return Err(Refusal::new(
                Code::LimitExceeded,
                "the saved plan exceeds 16 MiB",
            ));
        }
        let v: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|e| bad(format!("not valid JSON: {e}")))?;
        match v
            .pointer("/plan/schema")
            .and_then(serde_json::Value::as_i64)
        {
            Some(SCHEMA) => {}
            Some(n) => {
                return Err(Refusal::new(
                    Code::SchemaUnsupported,
                    format!("plan schema {n} is not supported; this build reads {SCHEMA}"),
                ));
            }
            None => return Err(bad("the saved plan has no integer plan.schema".into())),
        }
        let saved: Saved =
            serde_json::from_value(v).map_err(|e| bad(format!("not a saved plan: {e}")))?;
        if saved.plan.digest()? != saved.plan_digest {
            return Err(bad(
                "plan_digest does not match the plan content; the file was edited".into(),
            ));
        }
        Ok(saved)
    }
}

/// The precondition string for what was seen at one path. Apply observes the path again with
/// the same request and compares this string, so both sides must build it here. A sensitive
/// path carries no hash and no size.
pub fn node_state(seen: &Seen, sensitive: bool) -> String {
    let base = match &seen.node {
        Node::Missing {} => "missing".to_string(),
        Node::Dir { mode, .. } => format!("dir:{mode:o}"),
        Node::File {
            mode, size, sha256, ..
        } => match (sha256, sensitive) {
            (Some(h), false) => format!("file:{mode:o}:sha256:{h}"),
            (None, false) => format!("file:{mode:o}:size:{size}"),
            (_, true) => format!("file:{mode:o}"),
        },
        // The target text is compared exactly: a case-only retarget is a different link.
        Node::Link { target, to, .. } => format!("link:{target}:{}", to.name()),
        Node::Other { mode, .. } => format!("other:{mode:o}"),
        Node::Unknown { reason } => format!("unknown:{reason}"),
    };
    match &seen.alias {
        Some(a) => format!("{base} alias={a}"),
        None => base,
    }
}

/// The ledger fingerprint of a link: SHA-256 of `link\0` and the link target text. DFM-17 left
/// link fingerprints open; the planner and apply both use this function. A file's fingerprint is
/// [`file_fingerprint`]. The two prefixes keep the kinds apart: a regular file whose bytes are
/// `link\0` and a target has a different fingerprint from that link, so it is never taken for
/// that link, not for ownership and not for a deletion (DFM-45). A ledger written before the
/// prefix holds the plain hash. Such an entry no longer matches its live output, so the planner
/// calls it modified and nothing removes it until the output is applied or adopted again.
pub fn link_fingerprint(target: &str) -> String {
    let mut bytes = b"link\0".to_vec();
    bytes.extend_from_slice(target.as_bytes());
    sha256_hex(&bytes)
}

/// The ledger fingerprint of a regular file: SHA-256 of `file\0` and the content. It is also
/// what an observation records as the hash of a regular file, so the planner,
/// apply, recovery and `doctor` compare one value. Content that must match a plan hash
/// (`output_sha256`, an input `content_id`) stays a plain SHA-256.
pub fn file_fingerprint(content: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"file\0");
    h.update(content);
    crate::digest::hex(h.finalize().as_slice())
}

/// The identity of a source tree read from `root`: the
/// canonical absolute root and the tree digest. The tree includes directories, links, and the contents
/// and executable bit of each regular file.
pub fn source_identity(root: &str, set: &crate::resolve::SourceSet) -> Source {
    use crate::digest::{EntryKind, TreeEntry, tree_digest};
    use crate::resolve::Entry;
    let entries = set
        .paths()
        .filter_map(|p| {
            let kind = match set.get(p)? {
                Entry::File { bytes, executable } => EntryKind::File {
                    exec: *executable,
                    sha256: sha256_hex(bytes),
                },
                Entry::Link(t) => EntryKind::Symlink { target: t.clone() },
            };
            Some(TreeEntry {
                path: p.to_string(),
                kind,
            })
        })
        .chain(set.dirs().map(|d| TreeEntry {
            path: d.to_string(),
            kind: EntryKind::Dir,
        }))
        .collect();
    Source {
        kind: "path".into(),
        root: root.into(),
        tree: format!("sha256:{}", tree_digest(entries)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An exhaustive match: a new variant does not compile until it is listed here, and then
    /// `Action::ALL` must list it too.
    fn index(a: Action) -> usize {
        match a {
            Action::CreateDir => 0,
            Action::CreateLink => 1,
            Action::ReplaceLink => 2,
            Action::CreateFile => 3,
            Action::UpdateFile => 4,
            Action::Remove => 5,
            Action::Adopt => 6,
            Action::AdoptFile => 7,
            Action::Retire => 8,
            Action::Install => 9,
            Action::Upgrade => 10,
            Action::Start => 11,
            Action::Restart => 12,
            Action::None => 13,
        }
    }

    #[test]
    fn every_action_has_one_journal_step_that_parses_back() {
        let idx: Vec<usize> = Action::ALL.iter().map(|a| index(*a)).collect();
        assert_eq!(idx, (0..Action::ALL.len()).collect::<Vec<_>>());
        for a in Action::ALL {
            assert_eq!(Action::from_step(a.step()), Some(a));
        }
        for other in ["trial-adopt", "trial-script", "repair", "grant-origin", ""] {
            assert_eq!(Action::from_step(other), None, "{other}");
        }
    }

    #[test]
    fn recovery_writes_the_ledger_before_done_for_the_same_steps_as_before() {
        // The step names that `settle_all` and `close_done` matched as strings.
        let first = [
            ("adopt-file", LedgerFirst::Record),
            ("update-file", LedgerFirst::Replace),
            ("replace-link", LedgerFirst::Replace),
            ("remove", LedgerFirst::Forget),
        ];
        for a in Action::ALL {
            let want = first
                .iter()
                .find(|(s, _)| *s == a.step())
                .map_or(LedgerFirst::Nothing, |(_, f)| *f);
            assert_eq!(a.ledger_first(), want, "{}", a.step());
        }
    }

    fn empty() -> Plan {
        Plan {
            schema: SCHEMA,
            command: "plan".into(),
            scope: "config".into(),
            binary: Binary {
                version: "0".into(),
                sha256: "0".repeat(64),
            },
            profile: "/p".into(),
            machine_id: "m".into(),
            model_digest: "0".repeat(64),
            sources: vec![],
            observations: Observations::default(),
            operations: vec![],
            blockers: vec![],
        }
    }

    #[test]
    fn a_saved_plan_round_trips_and_detects_an_edit() {
        let p = empty();
        let bytes = p.saved().unwrap().to_json().unwrap();
        let back = Saved::parse(&bytes).unwrap();
        assert_eq!(back.plan, p);
        assert_eq!(back.plan_digest, p.digest().unwrap());
        let edited = String::from_utf8(bytes)
            .unwrap()
            .replace("\"/p\"", "\"/q\"");
        assert_eq!(
            Saved::parse(edited.as_bytes()).unwrap_err().code,
            Code::PlanInvalid
        );
        assert_eq!(Saved::parse(b"{}").unwrap_err().code, Code::PlanInvalid);
    }

    #[test]
    fn unknown_keys_are_refused_inside_the_plan() {
        let p = empty();
        let mut v = serde_json::to_value(p.saved().unwrap()).unwrap();
        v["plan"]["extra"] = 1.into();
        let e = Saved::parse(&serde_json::to_vec(&v).unwrap()).unwrap_err();
        assert_eq!(e.code, Code::PlanInvalid);
        assert!(e.detail.contains("extra"), "{}", e.detail);
    }

    #[test]
    fn the_digest_changes_with_any_field() {
        let a = empty();
        let mut b = a.clone();
        b.machine_id = "n".into();
        assert_ne!(a.digest().unwrap(), b.digest().unwrap());
        let mut c = a.clone();
        c.observations.seen.insert(
            "x".into(),
            Seen {
                node: Node::Missing {},
                alias: None,
            },
        );
        assert_ne!(a.digest().unwrap(), c.digest().unwrap());
    }

    fn operation(class: Class, path: &str, hash: Option<&str>) -> Operation {
        Operation {
            id: "r@x".into(),
            journal_id: "j".into(),
            resource: "r".into(),
            module: "m".into(),
            adapter: "git-config/v1".into(),
            class,
            action: Action::CreateFile,
            status: Status::Planned,
            path: Some(path.into()),
            mode: None,
            link: None,
            privilege: "user".into(),
            effect: String::new(),
            ownership: Ownership::Absent,
            inputs: vec![],
            fragments: vec![],
            fragment_dir: None,
            output_sha256: hash.map(String::from),
            managed_sha256: None,
            takeover: false,
            output_bytes: None,
            excluded: None,
            sets: vec![],
            after: vec![],
            preconditions: vec![],
            postcondition: String::new(),
        }
    }

    #[test]
    fn a_plan_changes_nothing_only_without_planned_blocked_or_pruning_operations() {
        let op = |status, action| Operation {
            status,
            action,
            ..operation(Class::Normal, "x", None)
        };
        let mut p = empty();
        assert!(p.changes_nothing());
        p.operations = vec![
            op(Status::Current, Action::CreateLink),
            op(Status::Held, Action::Install),
            op(Status::NotInScope, Action::CreateFile),
        ];
        assert!(p.changes_nothing());
        for (status, action) in [
            (Status::Planned, Action::CreateLink),
            (Status::Blocked, Action::CreateLink),
            // apply prunes the stale ledger entry of a current removal
            (Status::Current, Action::Remove),
        ] {
            let mut q = p.clone();
            q.operations.push(op(status, action));
            assert!(!q.changes_nothing(), "{status:?} {action:?}");
        }
    }

    #[test]
    fn an_output_hash_only_change_prints_a_visible_difference() {
        let op = |hash: &str| operation(Class::Normal, "x", Some(hash));
        let (mut a, mut b) = (empty(), empty());
        a.operations = vec![op(&"a".repeat(64))];
        b.operations = vec![op(&"b".repeat(64))];
        let d = stale(&a, &b).unwrap();
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].what, StaleKind::Operation);
        assert!(d[0].subject.ends_with(" output"), "{:?}", d[0]);
        assert_eq!(d[0].now, "output changed");
        // A hash is never printed.
        assert!(!format!("{d:?}").contains(&"a".repeat(12)), "{d:?}");
        assert!(!format!("{d:?}").contains(&"b".repeat(12)), "{d:?}");

        // A fragment hash change names the fragment and nothing else.
        let frag = |h: &str| Fragment {
            name: "10-a.md".into(),
            origin: "foreign".into(),
            sha256: Some(h.into()),
        };
        let (mut c, mut e) = (a.clone(), a.clone());
        c.operations[0].fragments = vec![frag(&"c".repeat(64))];
        e.operations[0].fragments = vec![frag(&"d".repeat(64))];
        let d = stale(&c, &e).unwrap();
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].now, "fragment 10-a.md changed");
        assert!(!format!("{d:?}").contains(&"c".repeat(12)), "{d:?}");
    }

    fn file_seen(size: u64) -> Seen {
        Seen {
            node: Node::File {
                mode: 0o600,
                own: true,
                size,
                sha256: None,
            },
            alias: None,
        }
    }

    #[test]
    fn the_observation_diff_of_a_sensitive_claim_shows_no_size() {
        let plan = |class: Class, size: u64| {
            let mut p = empty();
            p.operations = vec![operation(class, "s", None)];
            p.observations.seen.insert("s".into(), file_seen(size));
            p
        };
        let shown = |class: Class| {
            let d = stale(&plan(class, 3), &plan(class, 4)).unwrap();
            format!("{d:?}")
        };
        let sensitive = shown(Class::Sensitive);
        assert!(!sensitive.contains("size"), "{sensitive}");
        // The size change is still found: the digest entry says the plan differs.
        assert!(sensitive.contains("digest"), "{sensitive}");
        assert!(shown(Class::Normal).contains("file:600:size:3"));
    }

    #[test]
    fn a_content_token_on_one_side_only_is_never_shown() {
        // A blocked merge has no token; the fresh plan has one (docs/adapters.md).
        let plan = |state: &str| {
            let mut p = empty();
            let mut o = operation(Class::Sensitive, "s", None);
            o.preconditions = vec![Precondition {
                subject: "fragments:d".into(),
                state: state.into(),
            }];
            p.operations = vec![o];
            p
        };
        let token = "f".repeat(64);
        let with = format!("10-a.json content=[10-a.json:{token}]");
        for (a, b) in [("10-a.json", with.as_str()), (with.as_str(), "10-a.json")] {
            let d = stale(&plan(a), &plan(b)).unwrap();
            let all = format!("{d:?}");
            assert!(!all.contains(&token) && !all.contains("content=["), "{all}");
            assert!(all.contains("fragment content"), "{all}");
        }
        assert!(
            !serde_json::to_string(&stale(&plan("x"), &plan(&with)).unwrap())
                .unwrap()
                .contains(&token)
        );
    }

    #[test]
    fn a_link_fingerprint_is_never_the_hash_of_a_file_with_the_same_bytes() {
        assert_ne!(link_fingerprint("/src/x"), sha256_hex(b"/src/x"));
        assert_eq!(link_fingerprint("/src/x"), link_fingerprint("/src/x"));
        // The crafted file: its bytes are the link domain prefix and the target.
        assert_ne!(
            file_fingerprint(b"link\0/src/x"),
            link_fingerprint("/src/x")
        );
        assert_ne!(file_fingerprint(b"/src/x"), sha256_hex(b"/src/x"));
    }

    #[test]
    fn node_state_hides_what_a_sensitive_path_must_not_show() {
        let file = |sha: Option<&str>| Seen {
            node: Node::File {
                mode: 0o600,
                own: true,
                size: 9,
                sha256: sha.map(String::from),
            },
            alias: None,
        };
        assert_eq!(node_state(&file(Some("ab")), false), "file:600:sha256:ab");
        assert_eq!(node_state(&file(None), false), "file:600:size:9");
        assert_eq!(node_state(&file(Some("ab")), true), "file:600");
    }
}
