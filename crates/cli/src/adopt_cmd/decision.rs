//! The rules of an adoption decision (docs/adopt.md). Every function here is pure: `decide` in
//! the command reads the trial, the checkout, the ledger and the providers, and these decide on
//! what it read.

use super::{LiveFile, MAX_TOKEN, conflict, overlaps, rel_text};
use crate::adapters::package;
use dfm_model::adopt::{BrewKind, append, brewfile_has, brewfile_line, link_block, resource_id};
use dfm_model::digest::sha256_hex;
use dfm_model::display::visible;
use dfm_model::plan::{
    Action, ApprovedFile, Binary, MAX_SOURCE_FILE_BYTES, Plan, Status as PlanStatus,
    file_fingerprint,
};
use dfm_model::resolve::{Resolved, is_git_name};
use dfm_model::state::{Ledger, Stamp, TrialPackage, TrialRecord};
use dfm_model::{Code, Refusal};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

/// One live file the trial created or changed, as adopt read it once.
#[derive(Clone)]
pub(super) struct Candidate {
    /// The absolute live path.
    pub(super) live: String,
    /// The path relative to HOME: the link target.
    pub(super) rel: String,
    pub(super) bytes: Vec<u8>,
    pub(super) mode: u32,
    pub(super) sha256: String,
    /// The repo copy, relative to the root.
    pub(super) repo: String,
    /// The link source, relative to the module manifest.
    pub(super) source: String,
    pub(super) id: String,
    /// The baseline entry was a directory that existed before the trial.
    pub(super) preexisting_dir: bool,
    /// An interrupted run of this adoption already wrote the repo copy.
    pub(super) copied: bool,
    /// The live path already is the planned link to the repo copy; `bytes` were read from it.
    pub(super) linked: bool,
}

impl Candidate {
    pub(super) fn approved(&self) -> ApprovedFile {
        ApprovedFile {
            fingerprint: file_fingerprint(&self.bytes),
            content_id: format!("sha256:{}", self.sha256),
        }
    }
}

/// The `script/v1` declaration of a script trial (docs/adopt.md, "Script trials").
pub(super) struct Declaration {
    pub(super) id: String,
    /// The resource block appended to the manifest.
    pub(super) block: String,
    pub(super) adapter: String,
    pub(super) detail: String,
}

/// A repo file adopt appends to: its path relative to the root, the hash of its bytes before the
/// append, and the text it appends (empty: none). `done`: an interrupted run already appended it.
pub(super) struct Edit {
    pub(super) path: String,
    pub(super) pre: String,
    pub(super) post: String,
    pub(super) addition: String,
    pub(super) done: bool,
}

/// An appended file as the `trial-adopt` token records it.
pub(super) struct PriorEdit {
    pub(super) path: String,
    pub(super) pre: String,
    pub(super) post: String,
}

/// The token of the latest `trial-adopt` intent of this trial and module, in any phase: what an
/// interrupted run planned, so this run can recognise that run's work by content.
pub(super) struct Prior {
    pub(super) op_id: String,
    pub(super) manifest: PriorEdit,
    pub(super) brewfile: Option<PriorEdit>,
    /// `(target, repo path)` to the SHA-256 of the copy.
    pub(super) files: BTreeMap<(String, String), String>,
}

/// `current` without the interrupted run's append: `Some` only when `current` hashes to the
/// recorded `post` and is exactly bytes hashing to the recorded `pre` plus `addition`, as
/// `append` writes it (with the newline it adds to a file that lacks one).
fn prior_base<'a>(current: &'a [u8], addition: &str, prior: &PriorEdit) -> Option<&'a [u8]> {
    if addition.is_empty() || sha256_hex(current) != prior.post {
        return None;
    }
    let base = current.strip_suffix(addition.as_bytes())?;
    [base, base.strip_suffix(b"\n").unwrap_or(base)]
        .into_iter()
        .find(|b| sha256_hex(b) == prior.pre && append(b, addition) == current)
}

/// The refusal for a repo file that is neither as the interrupted run found it nor that plus
/// its planned append.
fn not_prior(path: &str, op_id: &str) -> Refusal {
    conflict(format!(
        "{path} is neither as the interrupted adopt {op_id} found it nor that plus its full planned append; nothing was changed. Fix: revert only what changed in it after the stop (a partial append at its end is such a change), then run adopt again"
    ))
}

/// What the preview shows and the digest covers.
pub(super) struct Decision {
    /// The canonical root. Not in the digest: the paths below are relative to it.
    pub(super) root: PathBuf,
    pub(super) trial_id: String,
    /// SHA-256 of the trial record's canonical JSON: a changed record makes the approval stale.
    pub(super) record: String,
    pub(super) module: String,
    pub(super) profile: String,
    pub(super) manifest: Edit,
    /// The Brewfile adopt edits; `None` when the trial has no `homebrew/v1` package.
    pub(super) brewfile: Option<Edit>,
    /// Why no Brewfile line is written, for the preview.
    pub(super) brew_note: Option<String>,
    pub(super) candidates: Vec<Candidate>,
    pub(super) declaration: Option<Declaration>,
    pub(super) unknown: Vec<String>,
    pub(super) binary: Binary,
    pub(super) stamp: Stamp,
    /// The op id of the interrupted run whose work this run completes.
    pub(super) resume: Option<String>,
}

impl Decision {
    pub(super) fn digest(&self) -> Result<String, Refusal> {
        let files: Vec<_> = self
            .candidates
            .iter()
            .map(|c| {
                json!({"path": c.live, "size": c.bytes.len(), "mode": c.mode, "sha256": c.sha256,
                    "repo": c.repo, "id": c.id, "copied": c.copied, "linked": c.linked})
            })
            .collect();
        let doc = json!({
            "trial_id": self.trial_id,
            "record": self.record,
            "module": self.module,
            "profile": self.profile,
            "manifest": {"path": self.manifest.path, "sha256": self.manifest.pre,
                "done": self.manifest.done},
            "brewfile": self.brewfile.as_ref()
                .map(|b| json!({"path": b.path, "sha256": b.pre, "done": b.done})),
            "resume": self.resume,
            "brew_line": self.brewfile.as_ref().map(|b| &b.addition),
            "candidates": files,
            "declaration": self.declaration.as_ref().map(|d| &d.block),
            "binary": {"version": self.binary.version, "sha256": self.binary.sha256},
            "binding": {
                "profile": self.stamp.profile,
                "machine_id": self.stamp.machine_id,
                "binding_digest": self.stamp.binding_digest,
            },
        });
        serde_json::to_vec(&doc)
            .map(|b| sha256_hex(&b))
            .map_err(|e| Refusal::new(Code::IoFailed, format!("cannot digest the adoption: {e}")))
    }

    /// What a later run needs to recognise this run's partial work by content: the module, the
    /// repo paths with the hash each copy holds, and each appended file with its hash before
    /// and after the append. It is the intent entry's `token`.
    pub(super) fn token(&self) -> Result<String, Refusal> {
        let edit = |e: &Edit| json!({"path": e.path, "pre": e.pre, "post": e.post});
        let files: Vec<_> = self
            .candidates
            .iter()
            .map(|c| json!({"target": c.rel, "repo": c.repo, "sha256": c.sha256}))
            .collect();
        let doc = json!({
            "module": self.module,
            "manifest": edit(&self.manifest),
            "brewfile": self.brewfile.as_ref().filter(|b| !b.addition.is_empty()).map(edit),
            "files": files,
        });
        let t = serde_json::to_string(&doc).map_err(|e| {
            Refusal::new(Code::IoFailed, format!("cannot record the adoption: {e}"))
        })?;
        if t.len() > MAX_TOKEN {
            return Err(Refusal::new(
                Code::LimitExceeded,
                format!(
                    "the adoption record is {} bytes, over the journal's {MAX_TOKEN}; nothing was changed. Fix: shorten the candidate paths",
                    t.len()
                ),
            ));
        }
        Ok(t)
    }

    pub(super) fn print(&self, out: &mut dyn Write, digest: &str) -> std::io::Result<()> {
        let kept = |done: bool| {
            if done {
                " (kept from the interrupted run)"
            } else {
                ""
            }
        };
        writeln!(out, "adopt: {} module={}", self.trial_id, self.module)?;
        if let Some(op) = &self.resume {
            writeln!(
                out,
                "resume: {op} was interrupted; its own work below is kept, the rest runs now"
            )?;
        }
        writeln!(
            out,
            "manifest: {} (+{} fs-link/v1 resources{}, appended){}",
            visible(&self.manifest.path),
            self.candidates.len(),
            self.declaration
                .as_ref()
                .map(|d| format!(", +1 {} declaration", d.adapter))
                .unwrap_or_default(),
            kept(self.manifest.done)
        )?;
        if let Some(d) = &self.declaration {
            writeln!(
                out,
                "declaration: {} adapter={} {}",
                d.id, d.adapter, d.detail
            )?;
        }
        for c in &self.candidates {
            let mut note = String::new();
            if c.preexisting_dir {
                note.push_str(" (pre-existing directory)");
            }
            if c.linked {
                note.push_str(" (link kept from the interrupted run)");
            } else if c.copied {
                note.push_str(" (repo copy kept from the interrupted run)");
            }
            writeln!(
                out,
                "candidate: {} -> {} id={}{note}",
                visible(&c.live),
                visible(&c.repo),
                c.id
            )?;
        }
        match (&self.brewfile, &self.brew_note) {
            (Some(b), _) if !b.addition.is_empty() => writeln!(
                out,
                "brewfile: {} += {}{}",
                visible(&b.path),
                visible(b.addition.trim_end()),
                kept(b.done)
            )?,
            (_, Some(n)) => writeln!(out, "brewfile: none ({n})")?,
            _ => writeln!(out, "brewfile: none")?,
        }
        if self.candidates.is_empty() {
            writeln!(
                out,
                "takeover: none (no configuration file); nothing is committed"
            )?;
        } else {
            writeln!(
                out,
                "takeover: each live file becomes a link to its repo copy; nothing is committed"
            )?;
        }
        if !self.unknown.is_empty() {
            writeln!(
                out,
                "unknown: {} (not adopted; review them by hand)",
                visible(&self.unknown.join(" "))
            )?;
        }
        writeln!(out, "plan digest: {digest}")
    }
}

/// The candidate for one live file the trial left. Its repo copy goes to `home/<rel>` beside
/// the module manifest, in the module directory `module_dir` (empty: the root).
pub(super) fn candidate(
    home: &Path,
    module_dir: &str,
    (path, bytes, mode, preexisting_dir, linked): LiveFile,
) -> Result<Candidate, Refusal> {
    let rel = rel_text(&path, home)
        .ok_or_else(|| conflict(format!("{} is outside HOME", path.display())))?;
    let source = format!("home/{rel}");
    let repo = if module_dir.is_empty() {
        source.clone()
    } else {
        format!("{module_dir}/{source}")
    };
    Ok(Candidate {
        live: path.display().to_string(),
        id: resource_id(&rel),
        sha256: sha256_hex(&bytes),
        rel,
        bytes,
        mode,
        repo,
        source,
        preexisting_dir,
        copied: false,
        linked,
    })
}

/// The source loader refuses these in the checkout. The edited composition holds the bytes in
/// memory and would not, so the adoption would break every later `plan` and `sync`.
pub(super) fn loadable(c: &Candidate) -> Result<(), Refusal> {
    if u64::try_from(c.bytes.len()).unwrap_or(u64::MAX) > MAX_SOURCE_FILE_BYTES {
        return Err(Refusal::new(
            Code::LimitExceeded,
            format!(
                "{} is larger than {MAX_SOURCE_FILE_BYTES} bytes, the limit for a source file, so its repo copy {} would not load; nothing was changed. Fix: keep the file out of the module",
                c.live, c.repo
            ),
        ));
    }
    if c.repo.split('/').any(is_git_name) {
        return Err(Refusal::new(
            Code::SourceUntrusted,
            format!(
                "{} would be copied to {}, under a nested .git, which the source loader refuses (submodules and gitlinks); nothing was changed. Fix: keep the file out of the module",
                c.live, c.repo
            ),
        ));
    }
    Ok(())
}

/// Whether the repo path of `c`, which exists, may stand as its copy. Only the interrupted run's
/// copy may: it holds the bytes that run recorded, and those are still the candidate's bytes.
/// `copy_sha` reads the existing copy and hashes it (`None`: unreadable).
pub(super) fn kept_copy(
    c: &Candidate,
    prior: Option<&Prior>,
    copy_sha: impl FnOnce() -> Option<String>,
) -> Result<(), Refusal> {
    let (Some(p), Some(sha)) = (
        prior,
        prior.and_then(|p| p.files.get(&(c.rel.clone(), c.repo.clone()))),
    ) else {
        return Err(conflict(format!(
            "{} already exists in the root; adopt never overwrites a repo file",
            c.repo
        )));
    };
    let copy_ok = copy_sha().as_ref() == Some(sha);
    let why = if c.linked && *sha != c.sha256 {
        format!(
            "the repo copy {} changed after the takeover (a write through the link {}); nothing was changed. Fix: review the change; commit it or revert it in the copy, then run adopt again",
            c.repo, c.live
        )
    } else if !copy_ok {
        format!(
            "{} is not the copy the interrupted adopt {} wrote (changed, or cut short by the stop); nothing was changed. Fix: compare it with {}; if it is a partial copy, remove it, then run adopt again",
            c.repo, p.op_id, c.live
        )
    } else if *sha != c.sha256 {
        format!(
            "{} changed after the interrupted adopt {} copied it to {}; nothing was changed. Fix: restore the live file to the copied bytes, or remove the copy to adopt the new bytes, then run adopt again",
            c.live, p.op_id, c.repo
        )
    } else {
        return Ok(());
    };
    Err(conflict(why))
}

/// The text appended to the manifest: a `fs-link/v1` block per candidate, with a package
/// declaration first and a `script/v1` declaration last.
pub(super) fn manifest_blocks(
    candidates: &[Candidate],
    declaration: Option<&Declaration>,
) -> String {
    let mut blocks: String = candidates
        .iter()
        .map(|c| link_block(&c.id, &c.rel, &c.source))
        .collect();
    if let Some(d) = declaration {
        if d.adapter == crate::adapters::script::ADAPTER {
            blocks.push_str(&d.block);
        } else {
            blocks.insert_str(0, &d.block);
        }
    }
    blocks
}

/// The manifest without the interrupted run's append, when that run appended `blocks` to it.
/// `None`: the manifest is as found, and this run appends. A manifest that is neither is refused.
pub(super) fn appended_before<'a>(
    manifest: &str,
    bytes: &'a [u8],
    blocks: &str,
    prior: Option<&Prior>,
) -> Result<Option<&'a [u8]>, Refusal> {
    match prior.filter(|p| p.manifest.path == manifest) {
        Some(p) if sha256_hex(bytes) != p.manifest.pre => prior_base(bytes, blocks, &p.manifest)
            .map(Some)
            .ok_or_else(|| not_prior(manifest, &p.op_id)),
        _ => Ok(None),
    }
}

/// Refuses an adoption that would give a package, a resource id or a path a second owner in the
/// composition `resolved`.
pub(super) fn unclaimed(
    package: Option<&TrialPackage>,
    declaration: Option<&Declaration>,
    candidates: &[Candidate],
    resolved: &Resolved,
) -> Result<(), Refusal> {
    let mut ids: BTreeMap<&str, &str> = BTreeMap::new();
    if let Some(p) = package
        && let Some(r) = resolved.resources.values().find(|r| {
            r.adapter == p.adapter
                && r.value.get("name").and_then(|n| n.as_str()) == Some(p.name.as_str())
        })
    {
        return Err(conflict(format!(
            "{} is already declared by {}; adopt cannot add a second owner",
            visible(&p.name),
            r.id
        )));
    }
    if let Some(d) = declaration {
        ids.insert(&d.id, "the package declaration");
        if let Some(r) = resolved
            .resources
            .values()
            .find(|r| r.id.strip_prefix(&format!("{}.", r.module)) == Some(d.id.as_str()))
        {
            return Err(conflict(format!(
                "the resource id {} of the {} declaration already exists in module {}; nothing was changed",
                d.id, d.adapter, r.module
            )));
        }
    }
    for c in candidates {
        if let Some(other) = ids.insert(&c.id, &c.rel) {
            return Err(conflict(format!(
                "{other} and {} both give the resource id {}; nothing was changed. Fix: rename one of them",
                c.rel, c.id
            )));
        }
        for r in resolved.resources.values() {
            let dirs = r.dir_claims.iter().map(|d| &d.dir);
            if r.claims.iter().chain(dirs).any(|p| overlaps(p, &c.rel)) {
                return Err(conflict(format!(
                    "{} is already claimed by resource {} in module {}; adopt never overrides another resource",
                    c.rel, r.id, r.module
                )));
            }
            // A resolved id is `<module>.<id>`; an id may not repeat in any module.
            if r.id.strip_prefix(&format!("{}.", r.module)) == Some(c.id.as_str()) {
                return Err(conflict(format!(
                    "the resource id {} already exists in module {}",
                    c.id, r.module
                )));
            }
        }
    }
    Ok(())
}

/// A ledger entry at the target, or above or below it, is another owner, even when no module
/// declares its resource now (an orphan). Only a kept link of the interrupted run may already
/// be recorded, and only for its own new resource.
pub(super) fn unrecorded(
    ledger: &Ledger,
    module: &str,
    candidates: &[Candidate],
) -> Result<(), Refusal> {
    for c in candidates {
        let own = format!("{module}.{}", c.id);
        let owner = ledger.resources.iter().find(|r| {
            !(c.linked && r.resource == own)
                && r.owned_outputs.iter().any(|o| overlaps(&o.path, &c.live))
        });
        if let Some(r) = owner {
            return Err(conflict(format!(
                "{} is recorded in the ledger for resource {}; adopt never takes over an output the manager records, and nothing was changed",
                c.live, r.resource
            )));
        }
    }
    Ok(())
}

/// Refuses a candidate that another active trial owns.
pub(super) fn unclaimed_by_trials(
    trials: impl IntoIterator<Item = TrialRecord>,
    trial_id: &str,
    candidates: &[Candidate],
) -> Result<(), Refusal> {
    for t in trials {
        if !t.is_active() || t.trial_id == trial_id {
            continue;
        }
        if let Some(c) = candidates
            .iter()
            .find(|c| t.owned_outputs.iter().any(|o| overlaps(o, &c.live)))
        {
            return Err(conflict(format!(
                "{} is claimed by the active trial {}",
                c.live, t.trial_id
            )));
        }
    }
    Ok(())
}

/// Sets the Brewfile line of `b` and the hash after its append. The line names the package as a
/// formula, or as a cask when brew holds it as one. A line of that kind for any spelling of the
/// same package counts as present, unless the interrupted run appended it: then the file must be
/// its recorded bytes plus that line, and `bytes` becomes those recorded bytes. `kind` asks brew,
/// and runs only when the kind decides something: the line to write, or which of two kinds an
/// existing line must be. Returns why no line is appended, when none is.
pub(super) fn brew_line(
    b: &mut Edit,
    bytes: &mut Vec<u8>,
    package: &str,
    prior: Option<&Prior>,
    kind: impl Fn() -> Result<BrewKind, Refusal>,
) -> Result<Option<String>, Refusal> {
    let (name, spellings) = package::brewfile_names(package);
    let mut note = None;
    let resumed = prior.and_then(|r| {
        r.brewfile
            .as_ref()
            .filter(|e| e.path == b.path && e.pre != b.pre)
            .map(|e| (e, &r.op_id))
    });
    if let Some((e, op_id)) = resumed {
        let line = brewfile_line(kind()?, &name);
        *bytes = prior_base(bytes, &line, e)
            .ok_or_else(|| not_prior(&b.path, op_id))?
            .to_vec();
        b.pre.clone_from(&e.pre);
        b.addition = line;
        b.done = true;
    } else {
        let text = String::from_utf8_lossy(bytes);
        let listed = |k| spellings.iter().any(|n| brewfile_has(&text, k, n));
        let listed_as = match (listed(BrewKind::Formula), listed(BrewKind::Cask)) {
            (false, false) => None,
            (true, false) => Some(Some(BrewKind::Formula)),
            (false, true) => Some(Some(BrewKind::Cask)),
            // Both kinds are listed: whichever brew holds is there, so no probe runs.
            (true, true) => Some(None),
        };
        match listed_as {
            None => b.addition = brewfile_line(kind()?, &name),
            Some(None) => note = Some(format!("{} already lists {name}", b.path)),
            Some(Some(have)) => match kind() {
                Ok(k) if k != have => b.addition = brewfile_line(k, &name),
                Ok(_) => note = Some(format!("{} already lists {name}", b.path)),
                // A stop still ends the run. Any other probe failure leaves the line the
                // owner wrote: adopt only skips its own append.
                Err(r) if matches!(r.code, Code::Interrupted | Code::Terminated) => {
                    return Err(r);
                }
                Err(_) => {
                    note = Some(format!(
                        "{} already lists {name}; brew could not say whether it is a formula or a cask",
                        b.path
                    ));
                }
            },
        }
    }
    b.post = sha256_hex(&append(bytes, &b.addition));
    Ok(note)
}

/// The repo files this run appends to, which must be clean and writable, and those the
/// interrupted run already appended to. Those are not written again, so they are not checked
/// for changes or for writability; the walk for links still covers them.
pub(super) fn edits<'a>(
    manifest: &'a str,
    manifest_done: bool,
    brewfile: Option<&'a Edit>,
) -> (Vec<&'a str>, Vec<&'a str>) {
    let mut written = Vec::new();
    let mut kept = Vec::new();
    for (path, done) in [
        Some((manifest, manifest_done)),
        brewfile.map(|b| (b.path.as_str(), b.done)),
    ]
    .into_iter()
    .flatten()
    {
        if done {
            kept.push(path);
        } else {
            written.push(path);
        }
    }
    (written, kept)
}

/// What the secret scan reads: each candidate, and a `script/v1` declaration, whose arguments can
/// contain secrets.
pub(super) fn scanned(
    candidates: &[Candidate],
    declaration: Option<&Declaration>,
) -> Vec<(String, Vec<u8>)> {
    candidates
        .iter()
        .map(|c| (c.live.clone(), c.bytes.clone()))
        .chain(
            declaration
                .filter(|d| d.adapter == crate::adapters::script::ADAPTER)
                .map(|d| {
                    (
                        format!("the script/v1 declaration {}", d.id),
                        d.block.clone().into_bytes(),
                    )
                }),
        )
        .collect()
}

/// Each new resource must resolve from `manifest` in `module` in the edited composition.
pub(super) fn resolves(
    resolved: &Resolved,
    module: &str,
    manifest: &str,
    candidates: &[Candidate],
    declaration: Option<&Declaration>,
) -> Result<(), Refusal> {
    for c in candidates {
        let ok = resolved.resources.values().any(|r| {
            r.id == format!("{module}.{}", c.id)
                && r.module == module
                && r.declared_in == manifest
                && r.target.as_deref() == Some(c.rel.as_str())
        });
        if !ok {
            return Err(conflict(format!(
                "the resource {} does not resolve from {manifest} in module {module}",
                c.id
            )));
        }
    }
    if let Some(d) = declaration {
        let ok = resolved.resources.values().any(|r| {
            r.id == format!("{module}.{}", d.id)
                && r.module == module
                && r.declared_in == manifest
                && r.adapter == d.adapter
        });
        if !ok {
            return Err(conflict(format!(
                "the {} declaration {} does not resolve from {manifest} in module {module}",
                d.adapter, d.id
            )));
        }
    }
    Ok(())
}

/// `plan` cut to the operations of the new resources. Each must be a planned `adopt-file` with
/// nothing to run first, and no blocker may name one. A candidate whose live path already is its
/// link (an interrupted run) is `current`, or a planned `adopt` that records the owner when
/// recovery closed the engine's intent without one.
pub(super) fn takeover(
    mut plan: Plan,
    module: &str,
    candidates: &[Candidate],
) -> Result<Plan, Refusal> {
    let gid = |c: &Candidate| format!("{module}.{}", c.id);
    let ids: BTreeSet<String> = candidates.iter().map(gid).collect();
    plan.blockers.retain(|b| ids.contains(b.resource.as_str()));
    if let Some(b) = plan.blockers.first() {
        return Err(b.refusal());
    }
    plan.operations
        .retain(|o| ids.contains(o.resource.as_str()));
    for c in candidates {
        let ok = plan
            .operations
            .iter()
            .filter(|o| o.resource == gid(c))
            .all(|o| {
                o.after.is_empty()
                    && match (o.action, o.status) {
                        (Action::AdoptFile, PlanStatus::Planned) => !c.linked,
                        (Action::Adopt, PlanStatus::Planned)
                        | (Action::None, PlanStatus::Current) => c.linked,
                        _ => false,
                    }
            });
        let n = plan
            .operations
            .iter()
            .filter(|o| o.resource == gid(c))
            .count();
        if !ok || n != 1 {
            return Err(conflict(format!(
                "the plan does not replace {} with its link as one approved takeover; nothing more was changed",
                c.live
            )));
        }
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dfm_model::resolve::{DirClaim, ResolvedResource};
    use dfm_model::state::{Class, LedgerResource, OwnedOutput};

    fn cand(rel: &str, linked: bool) -> Candidate {
        Candidate {
            live: format!("/h/{rel}"),
            rel: rel.into(),
            bytes: b"x".to_vec(),
            mode: 0o644,
            sha256: sha256_hex(b"x"),
            repo: format!("m/home/{rel}"),
            source: format!("home/{rel}"),
            id: resource_id(rel),
            preexisting_dir: false,
            copied: false,
            linked,
        }
    }

    fn decl(adapter: &str) -> Declaration {
        Declaration {
            id: "tool".into(),
            block: format!("[{adapter}]\n"),
            adapter: adapter.into(),
            detail: String::new(),
        }
    }

    fn prior(files: &[(&Candidate, &str)]) -> Prior {
        let edit = |path: &str| PriorEdit {
            path: path.into(),
            pre: String::new(),
            post: String::new(),
        };
        Prior {
            op_id: "adopt-1-2".into(),
            manifest: edit("m/module.toml"),
            brewfile: None,
            files: files
                .iter()
                .map(|(c, sha)| ((c.rel.clone(), c.repo.clone()), (*sha).to_string()))
                .collect(),
        }
    }

    fn resource(id: &str, module: &str, claims: &[&str]) -> ResolvedResource {
        ResolvedResource {
            id: format!("{module}.{id}"),
            module: module.into(),
            declared_in: format!("{module}/module.toml"),
            kind: "link".into(),
            adapter: "fs-link/v1".into(),
            target: claims.first().map(|c| (*c).to_string()),
            value: toml::Value::Table(toml::Table::new()),
            defaults: vec![],
            extensions: vec![],
            secret_values: false,
            sensitive: false,
            native_document: false,
            provenance: BTreeMap::new(),
            claims: claims.iter().map(|c| (*c).to_string()).collect(),
            dir_claims: vec![],
            precedence: None,
        }
    }

    fn resolved(resources: Vec<ResolvedResource>) -> Resolved {
        Resolved {
            profile: "p.toml".into(),
            platform: "macos".into(),
            architecture: "arm64".into(),
            modules: vec!["core".into()],
            resources: resources.into_iter().map(|r| (r.id.clone(), r)).collect(),
            updaters: vec![],
            includes: vec![],
        }
    }

    fn conflict_with(r: Result<(), Refusal>, text: &str) {
        let e = r.expect_err(text);
        assert_eq!(e.code, Code::Conflict, "{}", e.detail);
        assert!(e.detail.contains(text), "{}", e.detail);
    }

    #[test]
    fn a_candidate_is_copied_to_home_below_the_module_directory() {
        let live = |rel: &str| {
            (
                PathBuf::from(format!("/h/{rel}")),
                b"x".to_vec(),
                0o600,
                true,
                false,
            )
        };
        let c = candidate(Path::new("/h"), "mods/t", live(".config/t/c")).unwrap();
        assert_eq!(
            (c.rel.as_str(), c.source.as_str(), c.repo.as_str()),
            (".config/t/c", "home/.config/t/c", "mods/t/home/.config/t/c")
        );
        assert_eq!(
            (c.id, c.sha256, c.mode),
            (resource_id(".config/t/c"), sha256_hex(b"x"), 0o600)
        );
        assert!(c.preexisting_dir && !c.copied && !c.linked);
        let c = candidate(Path::new("/h"), "", live(".zshrc")).unwrap();
        assert_eq!(c.repo, "home/.zshrc");
        let outside = (PathBuf::from("/elsewhere/f"), vec![], 0o644, false, false);
        assert_eq!(
            candidate(Path::new("/h"), "m", outside)
                .err()
                .map(|e| e.code),
            Some(Code::Conflict)
        );
    }

    #[test]
    fn a_candidate_the_source_loader_would_refuse_is_refused() {
        assert!(loadable(&cand(".zshrc", false)).is_ok());
        let mut big = cand(".zshrc", false);
        big.bytes = vec![0; usize::try_from(MAX_SOURCE_FILE_BYTES).unwrap() + 1];
        assert_eq!(loadable(&big).unwrap_err().code, Code::LimitExceeded);
        let nested = cand(".config/x/.git/config", false);
        assert_eq!(loadable(&nested).unwrap_err().code, Code::SourceUntrusted);
    }

    #[test]
    fn an_existing_repo_path_stands_only_as_the_interrupted_runs_unchanged_copy() {
        let c = cand(".zshrc", false);
        let same = || Some(c.sha256.clone());
        conflict_with(kept_copy(&c, None, same), "already exists in the root");
        let other = cand(".bashrc", false);
        let p = prior(&[(&other, &other.sha256)]);
        conflict_with(kept_copy(&c, Some(&p), same), "already exists in the root");
        let p = prior(&[(&c, &c.sha256)]);
        assert!(kept_copy(&c, Some(&p), same).is_ok());
        conflict_with(kept_copy(&c, Some(&p), || None), "is not the copy");
        conflict_with(
            kept_copy(&c, Some(&p), || Some("partial".into())),
            "is not the copy",
        );
        // The live file changed after the interrupted run copied it.
        let p = prior(&[(&c, "older")]);
        conflict_with(
            kept_copy(&c, Some(&p), || Some("older".into())),
            "changed after the interrupted adopt",
        );
        // A write through a kept link changed the copy.
        let l = cand(".zshrc", true);
        conflict_with(
            kept_copy(&l, Some(&p), || Some("older".into())),
            "changed after the takeover",
        );
    }

    #[test]
    fn a_package_declaration_comes_first_and_a_script_declaration_last() {
        let cs = [cand(".zshrc", false)];
        let links = link_block(&cs[0].id, &cs[0].rel, &cs[0].source);
        assert_eq!(manifest_blocks(&cs, None), links);
        let pkg = decl("homebrew/v1");
        assert_eq!(
            manifest_blocks(&cs, Some(&pkg)),
            format!("{}{links}", pkg.block)
        );
        let script = decl(crate::adapters::script::ADAPTER);
        assert_eq!(
            manifest_blocks(&cs, Some(&script)),
            format!("{links}{}", script.block)
        );
    }

    #[test]
    fn a_manifest_is_as_found_or_exactly_the_interrupted_runs_append() {
        let base = b"[module]\n".to_vec();
        let blocks = "[[resources]]\nid = \"x\"\n";
        let now = append(&base, blocks);
        let mut p = prior(&[]);
        p.manifest = PriorEdit {
            path: "m/module.toml".into(),
            pre: sha256_hex(&base),
            post: sha256_hex(&now),
        };
        assert_eq!(
            appended_before("m/module.toml", &now, blocks, None).unwrap(),
            None
        );
        assert_eq!(
            appended_before("other.toml", &now, blocks, Some(&p)).unwrap(),
            None
        );
        assert_eq!(
            appended_before("m/module.toml", &base, blocks, Some(&p)).unwrap(),
            None
        );
        assert_eq!(
            appended_before("m/module.toml", &now, blocks, Some(&p)).unwrap(),
            Some(&base[..])
        );
        let mut edited = now.clone();
        edited.extend_from_slice(b"# hand edit\n");
        conflict_with(
            appended_before("m/module.toml", &edited, blocks, Some(&p)).map(|_| ()),
            "is neither as the interrupted adopt adopt-1-2 found it",
        );
    }

    #[test]
    fn an_adoption_never_gives_a_path_an_id_or_a_package_a_second_owner() {
        let cs = [cand(".config/t/c", false)];
        let empty = resolved(vec![]);
        assert!(unclaimed(None, None, &cs, &empty).is_ok());
        let claims = resolved(vec![resource("other", "core", &[".config/t"])]);
        conflict_with(
            unclaimed(None, None, &cs, &claims),
            "is already claimed by resource core.other",
        );
        let mut dir = resource("other", "core", &[]);
        dir.dir_claims = vec![DirClaim {
            dir: ".config".into(),
            pattern: "*".into(),
        }];
        conflict_with(
            unclaimed(None, None, &cs, &resolved(vec![dir])),
            "is already claimed",
        );
        let same_id = resolved(vec![resource(&cs[0].id, "extra", &[".elsewhere"])]);
        conflict_with(
            unclaimed(None, None, &cs, &same_id),
            "already exists in module extra",
        );
        let twice = [cand(".config/t/c", false), cand(".config/t/c", false)];
        conflict_with(
            unclaimed(None, None, &twice, &empty),
            "both give the resource id",
        );
        let d = decl("homebrew/v1");
        let taken = resolved(vec![resource("tool", "core", &[])]);
        conflict_with(
            unclaimed(None, Some(&d), &[], &taken),
            "of the homebrew/v1 declaration already exists",
        );
        let mut brew = resource("atuin", "core", &[]);
        brew.adapter = "homebrew/v1".into();
        brew.value = toml::Value::Table(toml::Table::from_iter([(
            "name".to_string(),
            toml::Value::String("atuin".into()),
        )]));
        let pkg = TrialPackage {
            adapter: "homebrew/v1".into(),
            name: "atuin".into(),
            install: None,
        };
        conflict_with(
            unclaimed(Some(&pkg), None, &[], &resolved(vec![brew])),
            "is already declared by core.atuin",
        );
    }

    #[test]
    fn a_path_the_ledger_records_is_refused_unless_it_is_the_kept_link_of_its_own_resource() {
        let ledger = |resource: &str, path: &str| Ledger {
            schema: 1,
            binding: Stamp {
                profile: "p".into(),
                machine_id: "m".into(),
                binding_digest: "d".into(),
            },
            resources: vec![LedgerResource {
                resource: resource.into(),
                adapter: "fs-link/v1".into(),
                class: Class::Normal,
                op_id: "o".into(),
                owned_outputs: vec![OwnedOutput {
                    path: path.into(),
                    mode: 0o777,
                    fingerprint: None,
                    coowned: None,
                }],
            }],
        };
        let c = cand(".config/t/c", false);
        let own = format!("core.{}", c.id);
        assert!(unrecorded(&ledger("x", "/h/.other"), "core", std::slice::from_ref(&c)).is_ok());
        conflict_with(
            unrecorded(
                &ledger("x", "/h/.config/t"),
                "core",
                std::slice::from_ref(&c),
            ),
            "is recorded in the ledger for resource x",
        );
        conflict_with(
            unrecorded(&ledger(&own, "/h/.config/t/c"), "core", &[c]),
            "is recorded in the ledger",
        );
        let kept = cand(".config/t/c", true);
        assert!(
            unrecorded(
                &ledger(&own, "/h/.config/t/c"),
                "core",
                std::slice::from_ref(&kept)
            )
            .is_ok()
        );
        conflict_with(
            unrecorded(&ledger("x", "/h/.config/t/c"), "core", &[kept]),
            "is recorded in the ledger",
        );
    }

    fn brewfile(bytes: &[u8]) -> Edit {
        Edit {
            path: "Brewfile".into(),
            pre: sha256_hex(bytes),
            post: String::new(),
            addition: String::new(),
            done: false,
        }
    }

    #[test]
    fn the_brewfile_gets_the_line_of_the_kind_brew_holds_unless_it_lists_one() {
        let formula = || Ok(BrewKind::Formula);
        let cask = || Ok(BrewKind::Cask);
        let never = || -> Result<BrewKind, Refusal> { panic!("brew was asked") };
        let run = |text: &[u8], kind: &dyn Fn() -> Result<BrewKind, Refusal>| {
            let mut b = brewfile(text);
            let mut bytes = text.to_vec();
            let note = brew_line(&mut b, &mut bytes, "atuin", None, kind);
            (b, note)
        };
        let (b, note) = run(b"", &cask);
        assert_eq!(
            (b.addition.as_str(), note.unwrap()),
            (brewfile_line(BrewKind::Cask, "atuin").as_str(), None)
        );
        assert_eq!(b.post, sha256_hex(&append(b"", &b.addition)));
        let listed = brewfile_line(BrewKind::Formula, "atuin");
        let (b, note) = run(listed.as_bytes(), &formula);
        assert!(b.addition.is_empty() && note.unwrap().unwrap().contains("already lists atuin"));
        assert_eq!(b.post, b.pre);
        // Listed as a formula, held as a cask: the cask line is added.
        let (b, _) = run(listed.as_bytes(), &cask);
        assert_eq!(b.addition, brewfile_line(BrewKind::Cask, "atuin"));
        let both = format!("{listed}{}", brewfile_line(BrewKind::Cask, "atuin"));
        let (b, note) = run(both.as_bytes(), &never);
        assert!(b.addition.is_empty() && note.unwrap().unwrap().contains("already lists"));
        let unsure = || Err(Refusal::new(Code::ProbeFailed, "no brew"));
        let (b, note) = run(listed.as_bytes(), &unsure);
        assert!(b.addition.is_empty());
        assert!(note.unwrap().unwrap().contains("could not say"));
        let stop = || Err(Refusal::new(Code::Terminated, "stop"));
        assert_eq!(
            run(listed.as_bytes(), &stop).1.unwrap_err().code,
            Code::Terminated
        );
    }

    #[test]
    fn a_brewfile_line_the_interrupted_run_appended_is_kept() {
        let base = b"brew \"git\"\n".to_vec();
        let line = brewfile_line(BrewKind::Formula, "atuin");
        let now = append(&base, &line);
        let mut p = prior(&[]);
        p.brewfile = Some(PriorEdit {
            path: "Brewfile".into(),
            pre: sha256_hex(&base),
            post: sha256_hex(&now),
        });
        let mut b = brewfile(&now);
        let mut bytes = now.clone();
        let note = brew_line(&mut b, &mut bytes, "atuin", Some(&p), || {
            Ok(BrewKind::Formula)
        });
        assert_eq!(note.unwrap(), None);
        assert_eq!(bytes, base);
        assert!(b.done && b.addition == line);
        assert_eq!((b.pre, b.post), (sha256_hex(&base), sha256_hex(&now)));
        // Bytes that are not the recorded ones plus the line are refused.
        let mut b = brewfile(b"brew \"other\"\n");
        let mut bytes = b"brew \"other\"\n".to_vec();
        let r = brew_line(&mut b, &mut bytes, "atuin", Some(&p), || {
            Ok(BrewKind::Formula)
        });
        assert_eq!(r.unwrap_err().code, Code::Conflict);
    }

    #[test]
    fn a_file_the_interrupted_run_appended_to_is_kept_not_written() {
        let mut b = brewfile(b"");
        assert_eq!(
            edits("m.toml", false, Some(&b)),
            (vec!["m.toml", "Brewfile"], vec![])
        );
        b.done = true;
        assert_eq!(
            edits("m.toml", false, Some(&b)),
            (vec!["m.toml"], vec!["Brewfile"])
        );
        assert_eq!(edits("m.toml", true, None), (vec![], vec!["m.toml"]));
    }

    #[test]
    fn the_scan_reads_each_candidate_and_only_a_script_declaration() {
        let cs = [cand(".zshrc", false)];
        let names = |d: Option<&Declaration>| -> Vec<String> {
            scanned(&cs, d).into_iter().map(|(n, _)| n).collect()
        };
        assert_eq!(names(Some(&decl("homebrew/v1"))), ["/h/.zshrc"]);
        assert_eq!(
            names(Some(&decl(crate::adapters::script::ADAPTER))),
            ["/h/.zshrc", "the script/v1 declaration tool"]
        );
    }

    #[test]
    fn each_new_resource_must_resolve_from_the_manifest_in_the_module() {
        let c = cand(".zshrc", false);
        let mut r = resource(&c.id, "m", &[".zshrc"]);
        r.declared_in = "m/module.toml".into();
        let ok = resolved(vec![r.clone()]);
        assert!(resolves(&ok, "m", "m/module.toml", std::slice::from_ref(&c), None).is_ok());
        conflict_with(
            resolves(&ok, "m", "other.toml", std::slice::from_ref(&c), None),
            "does not resolve from other.toml",
        );
        r.target = Some(".bashrc".into());
        conflict_with(
            resolves(&resolved(vec![r]), "m", "m/module.toml", &[c], None),
            "does not resolve",
        );
        conflict_with(
            resolves(&ok, "m", "m/module.toml", &[], Some(&decl("homebrew/v1"))),
            "the homebrew/v1 declaration tool does not resolve",
        );
    }
    #[test]
    fn the_digest_covers_the_files_the_edits_the_binary_and_the_binding() {
        let edit = |pre: &str| Edit {
            path: "m/module.toml".into(),
            pre: pre.into(),
            post: "p".into(),
            addition: "a".into(),
            done: false,
        };
        let cand = |sha: &str, mode: u32| Candidate {
            live: "/h/.config/t/c".into(),
            rel: ".config/t/c".into(),
            bytes: b"x".to_vec(),
            mode,
            sha256: sha.into(),
            repo: "m/home/.config/t/c".into(),
            source: "home/.config/t/c".into(),
            id: "config-t-c".into(),
            preexisting_dir: false,
            copied: false,
            linked: false,
        };
        let decision =
            |pre: &str, brew: Option<&str>, sha: &str, mode: u32, machine: &str, record: &str| {
                Decision {
                    root: PathBuf::from("/r"),
                    trial_id: "trial-t".into(),
                    record: record.into(),
                    module: "core".into(),
                    profile: "p.toml".into(),
                    manifest: edit(pre),
                    brewfile: brew.map(|line| Edit {
                        path: "Brewfile".into(),
                        pre: "b".into(),
                        post: "b2".into(),
                        addition: line.into(),
                        done: false,
                    }),
                    brew_note: None,
                    candidates: vec![cand(sha, mode)],
                    declaration: None,
                    unknown: vec![],
                    binary: Binary {
                        version: "0".into(),
                        sha256: "s".into(),
                    },
                    stamp: Stamp {
                        profile: "p".into(),
                        machine_id: machine.into(),
                        binding_digest: "d".into(),
                    },
                    resume: None,
                }
            };
        let dr =
            |pre: &str, brew: Option<&str>, sha: &str, mode: u32, machine: &str, record: &str| {
                decision(pre, brew, sha, mode, machine, record)
                    .digest()
                    .unwrap()
            };
        let d = |pre: &str, brew: Option<&str>, sha: &str, mode: u32, machine: &str| {
            dr(pre, brew, sha, mode, machine, "t1")
        };
        let base = d("m1", Some("brew \"t\"\n"), "c1", 0o644, "m");
        assert_eq!(base, d("m1", Some("brew \"t\"\n"), "c1", 0o644, "m"));
        assert_ne!(base, d("m2", Some("brew \"t\"\n"), "c1", 0o644, "m"));
        assert_ne!(base, d("m1", Some("cask \"t\"\n"), "c1", 0o644, "m"));
        assert_ne!(base, d("m1", None, "c1", 0o644, "m"));
        assert_ne!(base, d("m1", Some("brew \"t\"\n"), "c2", 0o644, "m"));
        assert_ne!(base, d("m1", Some("brew \"t\"\n"), "c1", 0o600, "m"));
        assert_ne!(base, d("m1", Some("brew \"t\"\n"), "c1", 0o644, "n"));
        // A changed trial record changes the digest.
        assert_ne!(base, dr("m1", Some("brew \"t\"\n"), "c1", 0o644, "m", "t2"));
        // What an interrupted run left, and which run it was, change the digest.
        let changed = |f: &dyn Fn(&mut Decision)| {
            let mut x = decision("m1", Some("brew \"t\"\n"), "c1", 0o644, "m", "t1");
            f(&mut x);
            x.digest().unwrap()
        };
        assert_eq!(base, changed(&|_| {}));
        assert_ne!(base, changed(&|x| x.resume = Some("adopt-1-2".into())));
        assert_ne!(base, changed(&|x| x.manifest.done = true));
        assert_ne!(base, changed(&|x| x.brewfile.as_mut().unwrap().done = true));
        assert_ne!(base, changed(&|x| x.candidates[0].copied = true));
        assert_ne!(base, changed(&|x| x.candidates[0].linked = true));
    }

    #[test]
    fn prior_base_accepts_only_the_recorded_bytes_plus_the_planned_append() {
        let rec = |pre: &[u8], add: &str| PriorEdit {
            path: "m".into(),
            pre: sha256_hex(pre),
            post: sha256_hex(&append(pre, add)),
        };
        let add = "[[resources]]\nid = \"x\"\n";
        for pre in [&b"a = 1\n"[..], b"a = 1", b""] {
            let r = rec(pre, add);
            let now = append(pre, add);
            assert_eq!(prior_base(&now, add, &r), Some(pre), "{pre:?}");
            // Not yet appended, edited after the append, or another append: not its work.
            assert_eq!(prior_base(pre, add, &r), None);
            let mut edited = now.clone();
            edited.extend_from_slice(b"# hand edit\n");
            assert_eq!(prior_base(&edited, add, &r), None);
            assert_eq!(prior_base(&now, "[[resources]]\nid = \"y\"\n", &r), None);
            assert_eq!(prior_base(&now, "", &r), None);
        }
    }
}
