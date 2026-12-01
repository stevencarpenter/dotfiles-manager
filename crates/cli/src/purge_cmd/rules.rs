//! The decision rules of `purge` that read no file, run no provider and write nothing: what
//! happens to the trial package and its dependencies, which paths another trial protects, and
//! when every candidate of a run is retained. `decide` gathers the facts and applies them.

use super::{PathItem, Seen, Step, inexact};
use crate::adapters::package::{self, BrewKeg, HOMEBREW, MISE};
use crate::trial_cmd::window;
use dfm_model::display::visible;
use dfm_model::state::{Receipt, Status, TrialPackage, TrialRecord, TrialScript, TrialVersions};
use dfm_model::{Code, Refusal};

/// Whether two recorded names can share an install: brew treats `atuin` and
/// `homebrew/core/atuin` as one formula, and two mise trials of one tool (`node`, `node@22`,
/// `node@22.1`) can use the same installed version, so mise compares the tool alone.
pub(super) fn same_package(adapter: &str, a: &str, b: &str) -> bool {
    match adapter {
        HOMEBREW => package::brewfile_names(a).0 == package::brewfile_names(b).0,
        MISE => package::tool_and_version(a).0 == package::tool_and_version(b).0,
        _ => a == b,
    }
}

/// The id of another active trial whose package, or one of whose dependencies, is `name`.
pub(super) fn used_by(others: &[TrialRecord], adapter: &str, name: &str) -> Option<String> {
    others
        .iter()
        .find(|o| {
            o.package.as_ref().is_some_and(|p| {
                p.adapter == adapter
                    && (same_package(adapter, &p.name, name)
                        || p.install.as_ref().is_some_and(|i| {
                            i.dependencies
                                .iter()
                                .any(|d| same_package(adapter, d, name))
                        }))
            })
        })
        .map(|o| o.trial_id.clone())
}

/// A package that a module of the bound profile declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Declared {
    pub(super) id: String,
    pub(super) module: String,
    pub(super) adapter: String,
    pub(super) name: String,
}

/// The declaration of `name` with `adapter`, if a module has one: `sync` would install the
/// package again, so purge keeps it. Two mise names of one tool are the same package only when
/// their versions can overlap: a declared `node@20` leaves a `node@22` trial to purge.
pub(super) fn declared_by<'a>(
    declared: &'a [Declared],
    adapter: &str,
    name: &str,
) -> Option<&'a Declared> {
    declared.iter().find(|d| {
        d.adapter == adapter
            && match adapter {
                MISE => {
                    let ((a, av), (b, bv)) = (
                        package::tool_and_version(&d.name),
                        package::tool_and_version(name),
                    );
                    let exact = |v: &str| v.as_bytes().first().is_some_and(u8::is_ascii_digit);
                    a == b
                        && (!exact(av)
                            || !exact(bv)
                            || package::version_matches(av, bv)
                            || package::version_matches(bv, av))
                }
                _ => same_package(adapter, &d.name, name),
            }
    })
}

fn declared_why(d: &Declared) -> String {
    format!("module {} declares it ({})", d.module, d.id)
}

/// The verified versions of the trial's install, when a successful `trial` receipt of the same
/// binding records that install with the same fingerprint. Without that receipt the versions are
/// no evidence of what the trial installed.
pub(super) fn confirmed<'a>(
    t: &TrialRecord,
    p: &'a TrialPackage,
    receipts: &[&Receipt],
) -> Result<Option<&'a TrialVersions>, Refusal> {
    let Some((i, versions)) = p
        .install
        .as_ref()
        .and_then(|i| i.verified.as_ref().map(|v| (i, v)))
    else {
        return Ok(None);
    };
    let digest = versions.fingerprint()?;
    let found = receipts.iter().any(|r| {
        r.op_id == i.op_id
            && r.command == "trial"
            && r.stamp() == t.binding
            && r.result.exit_code == 0
            && r.operations.iter().any(|o| {
                o.id == i.op_id
                    && o.adapter == p.adapter
                    && o.resource == t.trial_id
                    && o.status == Status::Updated
                    && o.after.as_ref() == Some(&digest)
            })
    });
    Ok(found.then_some(versions))
}

/// Proof that purge may list the installed versions of a package and uninstall what the
/// trial installed: the tool was absent before the trial, no other trial uses it, and a
/// successful trial receipt confirms the versions. Only these rules construct one, and
/// [`super::item::PackageItem::probe`] needs one.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct FreshInstall {
    selector: String,
    version: String,
}

impl FreshInstall {
    pub(super) fn selector(&self) -> &str {
        &self.selector
    }

    pub(super) fn version(&self) -> &str {
        &self.version
    }
}

/// What purge does with a package before it asks the provider: keep it for a reason, or list
/// the installed versions and uninstall what the trial installed.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PackageRule {
    Keep(String),
    Probe(FreshInstall),
}

/// The rule for the trial package `p` of `t`, with `verified` from [`confirmed`].
pub(super) fn package_rule(
    t: &TrialRecord,
    p: &TrialPackage,
    others: &[TrialRecord],
    declared: &[Declared],
    verified: Option<&TrialVersions>,
) -> Result<PackageRule, Refusal> {
    Ok(if t.baseline.tool_preexisting || p.install.is_none() {
        PackageRule::Keep(format!(
            "existed before the trial ({})",
            t.baseline.owners.join("; ")
        ))
    } else if let Some(o) = used_by(others, &p.adapter, &p.name) {
        PackageRule::Keep(format!("trial {o} also uses it"))
    } else if let Some(d) = declared_by(declared, &p.adapter, &p.name) {
        PackageRule::Keep(declared_why(d))
    } else if let Some(v) = verified {
        if !same_package(&p.adapter, &v.selector, &p.name) {
            return Err(Refusal::new(
                Code::StateInvalid,
                "the verified install belongs to a different trial package",
            ));
        }
        PackageRule::Probe(FreshInstall {
            selector: v.selector.clone(),
            version: v.version.clone(),
        })
    } else {
        PackageRule::Keep("no verified install versions and successful trial receipt".into())
    })
}

/// The rule for the Homebrew dependency `dep` that the trial's install added, once the trial
/// package has the step `package`. A retained package keeps every dependency.
pub(super) fn dependency_rule<K>(
    package: &Step<K>,
    dep: &str,
    others: &[TrialRecord],
    declared: &[Declared],
    verified: Option<&TrialVersions>,
) -> PackageRule {
    if !matches!(package, Step::Do | Step::Absent) {
        PackageRule::Keep("the trial package is retained".into())
    } else if let Some(o) = used_by(others, HOMEBREW, dep) {
        PackageRule::Keep(format!("trial {o} also uses it"))
    } else if let Some(d) = declared_by(declared, HOMEBREW, dep) {
        PackageRule::Keep(declared_why(d))
    } else if let Some(v) = verified.and_then(|v| v.dependencies.get(dep)) {
        PackageRule::Probe(FreshInstall {
            selector: format!("homebrew/core/{dep}"),
            version: v.clone(),
        })
    } else {
        PackageRule::Keep("no verified dependency version".into())
    }
}

/// What to do with a package whose versions matching the trial's selector are `installed`. A
/// Homebrew rack is uninstalled only when it holds one version, because `brew uninstall`
/// without `--force` removes one. Mise names each version, so each must be exact.
pub(super) fn probe_step(
    adapter: &str,
    version: &str,
    installed: &[String],
) -> Step<super::PackageKeep> {
    use super::PackageKeep;
    if installed.is_empty() {
        Step::Absent
    } else if adapter == HOMEBREW {
        match installed.len() {
            1 => Step::Do,
            _ => Step::Keep(PackageKeep::SeveralVersions),
        }
    } else if [version]
        .into_iter()
        .chain(installed.iter().map(String::as_str))
        .all(package::exact_mise_version)
    {
        Step::Do
    } else {
        Step::Keep(PackageKeep::InexactVersion)
    }
}

/// One installed Homebrew formula that purge would uninstall, before the receipts are read.
pub(super) struct Formula<'a> {
    /// The rack name.
    pub(super) name: &'a str,
    /// Its step is `Do`; otherwise it stays installed whatever the receipts say.
    pub(super) removable: bool,
    /// A dependency the trial's install added, not the trial package.
    pub(super) dependency: bool,
}

/// Why each formula stays, from the install receipts in `kegs`, as `brew uninstall` would
/// decide: an installed keg or cask that this run does not remove requires it, or (for a
/// dependency) its receipt does not say `installed_on_request: false`, so the user asked for it
/// or brew cannot tell. `removed` names the racks (name, cask) the run also removes outside
/// `formulae`, so a cask's own receipt does not keep what it needs. A kept
/// formula stays installed and can require another, so the rules repeat until nothing changes.
pub(super) fn brew_keep(
    formulae: &[Formula<'_>],
    removed: &[(&str, bool)],
    kegs: &[BrewKeg],
) -> Vec<Option<String>> {
    let mut keep: Vec<Option<String>> = vec![None; formulae.len()];
    loop {
        let removing: Vec<(&str, bool)> = removed
            .iter()
            .copied()
            .chain(
                formulae
                    .iter()
                    .zip(&keep)
                    .filter(|(f, k)| f.removable && k.is_none())
                    .map(|(f, _)| (f.name, false)),
            )
            .collect();
        let mut changed = false;
        for (f, k) in formulae.iter().zip(keep.iter_mut()) {
            if k.is_some() {
                continue;
            }
            let mut users: Vec<&str> = kegs
                .iter()
                .filter(|g| {
                    (g.cask || g.name != f.name)
                        && !removing.contains(&(g.name.as_str(), g.cask))
                        && g.requires.iter().any(|r| r == f.name)
                })
                .map(|g| g.name.as_str())
                .collect();
            users.dedup();
            *k = if !users.is_empty() {
                Some(format!(
                    "the installed {} require{} it",
                    users.join(", "),
                    if users.len() == 1 { "s" } else { "" }
                ))
            } else if f.removable && f.dependency {
                match kegs
                    .iter()
                    .find(|g| !g.cask && g.name == f.name)
                    .and_then(|g| g.on_request)
                {
                    Some(false) => None,
                    Some(true) => Some("installed on request".into()),
                    None => Some(
                        "its install receipt does not say it was installed as a dependency".into(),
                    ),
                }
            } else {
                None
            };
            changed |= k.is_some();
        }
        if !changed {
            return keep;
        }
    }
}

fn truncated(t: &TrialRecord) -> bool {
    t.unknown.iter().any(|u| u == window::WINDOW_TRUNCATED)
}

/// What another active script trial changed is never removed: the paths its window
/// names (`true`: they match in both directions), or, for a run that did not finish
/// (what it touched is unknown), every path in its `before`. A truncated window may
/// omit a change, so its `before` counts too.
pub(super) fn other_seen(others: &[TrialRecord]) -> Vec<Seen> {
    others
        .iter()
        .flat_map(|o| {
            let truncated = truncated(o);
            o.script.iter().flat_map(move |s| {
                let window = s.window.iter().flatten().map(|e| (&e.path, true));
                let before = (s.window.is_none() || truncated)
                    .then(|| s.before.iter().map(|b| (&b.path, false)))
                    .into_iter()
                    .flatten();
                let paths: Vec<(&String, bool)> = window.chain(before).collect();
                paths
                    .into_iter()
                    .map(move |(p, w)| (o.trial_id.clone(), p.clone(), w))
            })
        })
        .collect()
}

/// Why no candidate of the script trial `t` is removed, when its window cannot be trusted as
/// the run's own effect: no after-observation, a cut window that may have dropped a link to any
/// candidate, a window with no exit (the script never started, so what appeared came from
/// elsewhere), or a link with an inexact name that cannot be read back.
pub(super) fn keep_all_why(t: &TrialRecord, s: &TrialScript) -> Option<&'static str> {
    let entries = s.window.as_deref().unwrap_or_default();
    if s.window.is_none() {
        Some("the after-observation was not recorded; ownership is unknown")
    } else if truncated(t) {
        Some(super::TRUNCATED_WHY)
    } else if s.exit.is_none() {
        Some("the script never started (no exit was recorded); nothing it created is removed")
    } else if entries.iter().any(inexact) {
        Some(
            "a window entry has a name that cannot be shown exactly; nothing the trial created is removed",
        )
    } else {
        None
    }
}

/// Why no candidate of any trial is removed because of another active trial: one whose window
/// holds an inexact name (its link may point at any candidate), or a script trial whose run did
/// not finish or whose window was cut (it may have created any path again after its `before`).
/// The first rule that holds wins, in that order.
pub(super) fn others_keep_all_why(others: &[TrialRecord]) -> Vec<String> {
    let mut why = Vec::new();
    if let Some(o) = others.iter().find(|o| {
        o.script
            .iter()
            .flat_map(|s| s.window.iter().flatten())
            .any(inexact)
    }) {
        why.push(format!(
            "script trial {} has a link name that cannot be read back; nothing the trial created is removed",
            o.trial_id
        ));
    }
    if let Some(o) = others.iter().find(|o| {
        o.script
            .as_ref()
            .is_some_and(|s| s.window.is_none() || truncated(o))
    }) {
        why.push(format!(
            "script trial {} is incomplete; what it changed is not recorded",
            o.trial_id
        ));
    }
    why
}

/// Moves every candidate (`Step::Do`) of `paths` to `retained`, with `why`.
pub(super) fn retain_candidates(
    paths: &mut Vec<PathItem>,
    retained: &mut Vec<(String, String)>,
    why: &str,
) {
    paths.retain(|i| {
        if i.step != Step::Do {
            return true;
        }
        retained.push((i.path.clone(), format!("{} ({why})", visible(&i.path))));
        false
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::purge_cmd::PackageKeep;
    use dfm_model::state::{
        Baseline, BinaryId, OperationRecord, ProfileRef, RunResult, SCHEMA, ScriptExit, Stamp,
        TrialInstall, WindowEntry,
    };
    use std::collections::BTreeMap;

    const DIGEST: &str = "0000000000000000000000000000000000000000000000000000000000000000";

    fn stamp() -> Stamp {
        Stamp {
            profile: "/r/profiles/m.toml".into(),
            machine_id: "m".into(),
            binding_digest: DIGEST.into(),
        }
    }

    fn versions(selector: &str, deps: &[(&str, &str)]) -> TrialVersions {
        TrialVersions {
            selector: selector.into(),
            version: "1.0.0".into(),
            dependencies: deps
                .iter()
                .map(|(d, v)| (d.to_string(), v.to_string()))
                .collect::<BTreeMap<_, _>>(),
        }
    }

    fn record(id: &str, adapter: &str, name: &str, deps: &[&str]) -> TrialRecord {
        TrialRecord {
            schema: 1,
            binding: stamp(),
            trial_id: id.into(),
            tool: name.into(),
            created_unix_ns: 1,
            baseline: Baseline {
                tool_preexisting: false,
                paths: vec![],
                owners: vec![],
                data: vec![],
            },
            owned_outputs: vec![],
            package: Some(TrialPackage {
                adapter: adapter.into(),
                name: name.into(),
                install: Some(TrialInstall {
                    op_id: format!("op-{id}"),
                    dependencies: deps.iter().map(|d| d.to_string()).collect(),
                    verified: None,
                }),
            }),
            unknown: vec![],
            adopted: None,
            script: None,
        }
    }

    fn rule(t: &TrialRecord, others: &[TrialRecord], v: Option<&TrialVersions>) -> PackageRule {
        package_rule(t, t.package.as_ref().unwrap(), others, &[], v).unwrap()
    }

    fn keep(why: &str) -> PackageRule {
        PackageRule::Keep(why.into())
    }

    #[test]
    fn the_trial_package_is_probed_only_with_confirmed_versions_and_no_other_claim() {
        let t = record("a", HOMEBREW, "atuin", &[]);
        let v = versions("homebrew/core/atuin", &[]);
        assert_eq!(
            rule(&t, &[], Some(&v)),
            PackageRule::Probe(FreshInstall {
                selector: "homebrew/core/atuin".into(),
                version: "1.0.0".into(),
            })
        );
        assert_eq!(
            rule(&t, &[], None),
            keep("no verified install versions and successful trial receipt")
        );

        let mut before = t.clone();
        before.baseline.tool_preexisting = true;
        before.baseline.owners = vec!["homebrew/v1 18.0".into()];
        assert_eq!(
            rule(&before, &[], Some(&v)),
            keep("existed before the trial (homebrew/v1 18.0)")
        );

        // Another trial names the same formula by its tap, or installed it as a dependency.
        let tap = record("b", HOMEBREW, "homebrew/core/atuin", &[]);
        assert_eq!(rule(&t, &[tap], Some(&v)), keep("trial b also uses it"));
        let dep = record("c", HOMEBREW, "other", &["atuin"]);
        assert_eq!(rule(&t, &[dep], Some(&v)), keep("trial c also uses it"));
        // A mise trial of another version of the same tool shares its installs.
        let m = record("d", MISE, "node@22", &[]);
        let mv = versions("node@20", &[]);
        let other = record("e", MISE, "node", &[]);
        assert_eq!(rule(&m, &[other], Some(&mv)), keep("trial e also uses it"));
        // The same name under another provider is another package.
        let mise_atuin = record("f", MISE, "atuin", &[]);
        assert!(matches!(
            rule(&t, &[mise_atuin], Some(&v)),
            PackageRule::Probe(_)
        ));
    }

    #[test]
    fn verified_versions_of_another_package_are_refused() {
        let t = record("a", HOMEBREW, "atuin", &[]);
        let v = versions("homebrew/core/duckdb", &[]);
        let e = package_rule(&t, t.package.as_ref().unwrap(), &[], &[], Some(&v)).unwrap_err();
        assert_eq!(e.code, Code::StateInvalid);
    }

    #[test]
    fn a_dependency_goes_only_with_the_trial_package_and_its_verified_version() {
        let v = versions("homebrew/core/atuin", &[("libsodium", "1.0.20")]);
        let kept: Step<PackageKeep> = Step::Keep(PackageKeep::SeveralVersions);
        assert_eq!(
            dependency_rule(&kept, "libsodium", &[], &[], Some(&v)),
            keep("the trial package is retained")
        );
        for step in [Step::Do, Step::Absent] {
            assert_eq!(
                dependency_rule::<PackageKeep>(&step, "libsodium", &[], &[], Some(&v)),
                PackageRule::Probe(FreshInstall {
                    selector: "homebrew/core/libsodium".into(),
                    version: "1.0.20".into(),
                })
            );
        }
        assert_eq!(
            dependency_rule::<PackageKeep>(&Step::Do, "zstd", &[], &[], Some(&v)),
            keep("no verified dependency version")
        );
        let other = record("b", HOMEBREW, "x", &["libsodium"]);
        assert_eq!(
            dependency_rule::<PackageKeep>(&Step::Do, "libsodium", &[other], &[], Some(&v)),
            keep("trial b also uses it")
        );
    }

    #[test]
    fn installed_versions_say_whether_the_package_can_be_uninstalled() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(probe_step(HOMEBREW, "1.0", &[]), Step::Absent);
        assert_eq!(probe_step(HOMEBREW, "1.0", &v(&["HEAD-abc"])), Step::Do);
        assert_eq!(
            probe_step(HOMEBREW, "1.0", &v(&["1.0", "1.1"])),
            Step::Keep(PackageKeep::SeveralVersions)
        );
        assert_eq!(probe_step(MISE, "1.0.0", &v(&["1.0.0", "1.1.0"])), Step::Do);
        assert_eq!(
            probe_step(MISE, "1.0.0", &v(&["nightly"])),
            Step::Keep(PackageKeep::InexactVersion)
        );
        assert_eq!(
            probe_step(MISE, "temurin-21", &v(&["21.0.0"])),
            Step::Keep(PackageKeep::InexactVersion)
        );
    }

    fn receipt(t: &TrialRecord, digest: &str, exit_code: u8) -> Receipt {
        let p = t.package.as_ref().unwrap();
        let op = p.install.as_ref().unwrap().op_id.clone();
        Receipt {
            schema: SCHEMA,
            op_id: op.clone(),
            command: "trial".into(),
            update: false,
            started_at: "2026-01-01T00:00:00Z".into(),
            finished_at: "2026-01-01T00:00:00Z".into(),
            binary: BinaryId {
                version: "0".into(),
                commit: "unknown".into(),
                sha256: DIGEST.into(),
            },
            profile: ProfileRef {
                id: t.binding.profile.clone(),
                binding_digest: t.binding.binding_digest.clone(),
            },
            machine_id: t.binding.machine_id.clone(),
            plan_digest: None,
            approval: None,
            sources: vec![],
            approvals: vec![],
            result: RunResult {
                outcome: "ok".into(),
                exit_code,
                counts: Default::default(),
            },
            operations: vec![OperationRecord {
                id: op,
                resource: t.trial_id.clone(),
                adapter: p.adapter.clone(),
                class: dfm_model::state::Class::Normal,
                status: Status::Updated,
                started_at: None,
                finished_at: None,
                before: None,
                after: Some(dfm_model::state::Fingerprint {
                    fingerprint: digest.into(),
                }),
                owned_outputs: vec![],
                error: None,
                reload: None,
                upgrade: None,
            }],
        }
    }

    #[test]
    fn verified_versions_count_only_with_the_successful_trial_receipt_that_recorded_them() {
        let mut t = record("a", HOMEBREW, "atuin", &[]);
        let v = versions("homebrew/core/atuin", &[]);
        t.package
            .as_mut()
            .unwrap()
            .install
            .as_mut()
            .unwrap()
            .verified = Some(v.clone());
        let digest = v.fingerprint().unwrap().fingerprint;
        let p = t.package.clone().unwrap();
        let good = receipt(&t, &digest, 0);
        assert_eq!(confirmed(&t, &p, &[&good]).unwrap(), Some(&v));
        assert_eq!(confirmed(&t, &p, &[]).unwrap(), None);
        let failed = receipt(&t, &digest, 1);
        assert_eq!(confirmed(&t, &p, &[&failed]).unwrap(), None);
        let other = receipt(&t, DIGEST, 0);
        assert_eq!(confirmed(&t, &p, &[&other]).unwrap(), None);
    }

    fn script(window: Option<Vec<WindowEntry>>, exit: bool) -> TrialScript {
        TrialScript {
            url: "https://x/i.sh".into(),
            effective_url: "https://x/i.sh".into(),
            sha256: DIGEST.into(),
            bytes: 1,
            shell: "/bin/sh".into(),
            args: vec![],
            env: vec![],
            env_from: vec![],
            tty: false,
            before: vec![],
            exit: exit.then_some(ScriptExit {
                code: Some(0),
                signal: None,
            }),
            window,
            binary: None,
            fence: None,
        }
    }

    fn entry(path: &str, kind: &str) -> WindowEntry {
        WindowEntry {
            path: path.into(),
            change: "created".into(),
            kind: kind.into(),
            sha256: None,
            target: None,
            before: None,
        }
    }

    #[test]
    fn a_script_window_that_cannot_be_trusted_keeps_every_candidate() {
        let mut t = record("a", HOMEBREW, "x", &[]);
        t.package = None;
        let ok = script(Some(vec![entry("/h/bin/x", "file")]), true);
        assert_eq!(keep_all_why(&t, &ok), None);
        assert_eq!(
            keep_all_why(&t, &script(None, true)),
            Some("the after-observation was not recorded; ownership is unknown")
        );
        assert_eq!(
            keep_all_why(&t, &script(Some(vec![]), false)),
            Some("the script never started (no exit was recorded); nothing it created is removed")
        );
        let odd = script(Some(vec![entry("/h/bin/x", "other")]), true);
        assert!(
            keep_all_why(&t, &odd)
                .unwrap()
                .contains("cannot be shown exactly")
        );
        t.unknown = vec![window::WINDOW_TRUNCATED.into()];
        assert_eq!(keep_all_why(&t, &ok), Some(super::super::TRUNCATED_WHY));
    }

    #[test]
    fn an_incomplete_or_unreadable_other_script_trial_keeps_every_candidate() {
        let mut other = record("b", HOMEBREW, "y", &[]);
        assert!(others_keep_all_why(std::slice::from_ref(&other)).is_empty());
        other.script = Some(script(None, true));
        assert_eq!(
            others_keep_all_why(std::slice::from_ref(&other)),
            ["script trial b is incomplete; what it changed is not recorded"]
        );
        other.script = Some(script(Some(vec![entry("/h/bin/\u{FFFD}", "file")]), true));
        assert_eq!(
            others_keep_all_why(std::slice::from_ref(&other)),
            [
                "script trial b has a link name that cannot be read back; nothing the trial created is removed"
            ]
        );
    }

    #[test]
    fn what_another_script_trial_saw_is_its_window_or_its_before_when_incomplete() {
        let mut other = record("b", HOMEBREW, "y", &[]);
        let mut s = script(Some(vec![entry("/h/bin/y", "file")]), true);
        s.before = vec![
            serde_json::from_value(serde_json::json!({"path": "/h/old", "kind": "file"})).unwrap(),
        ];
        other.script = Some(s.clone());
        assert_eq!(
            other_seen(std::slice::from_ref(&other)),
            [("b".to_string(), "/h/bin/y".to_string(), true)]
        );
        s.window = None;
        other.script = Some(s);
        assert_eq!(
            other_seen(std::slice::from_ref(&other)),
            [("b".to_string(), "/h/old".to_string(), false)]
        );
    }

    fn keg(name: &str, on_request: Option<bool>, requires: &[&str]) -> BrewKeg {
        BrewKeg {
            name: name.into(),
            cask: false,
            on_request,
            requires: requires.iter().map(|r| r.to_string()).collect(),
        }
    }

    fn dep(name: &str) -> Formula<'_> {
        Formula {
            name,
            removable: true,
            dependency: true,
        }
    }

    #[test]
    fn a_formula_stays_while_an_installed_keg_the_run_keeps_requires_it() {
        let kegs = [
            keg("atuin", Some(true), &["libsodium", "zstd"]),
            keg("libsodium", Some(false), &[]),
            keg("zstd", Some(true), &["lz4"]),
            keg("lz4", Some(false), &[]),
            keg("other", Some(true), &["pcre"]),
            keg("pcre", None, &[]),
        ];
        let keep = brew_keep(
            &[dep("libsodium"), dep("zstd"), dep("lz4"), dep("pcre")],
            &[("atuin", false)],
            &kegs,
        );
        assert_eq!(
            keep,
            [
                // Removed with atuin, which the run also removes.
                None,
                // The user installed zstd by name, so lz4 stays for it.
                Some("installed on request".to_string()),
                Some("the installed zstd requires it".to_string()),
                Some("the installed other requires it".to_string()),
            ]
        );
        // Without atuin in the run, atuin keeps libsodium.
        let keep = brew_keep(&[dep("libsodium")], &[], &kegs);
        assert_eq!(keep, [Some("the installed atuin requires it".to_string())]);
    }

    #[test]
    fn a_removed_cask_keeps_nothing_and_a_formula_of_its_name_is_another_rack() {
        let cask = BrewKeg {
            cask: true,
            ..keg("atuin", Some(true), &["libsodium"])
        };
        let kegs = [cask, keg("libsodium", Some(false), &[])];
        assert_eq!(
            brew_keep(&[dep("libsodium")], &[("atuin", true)], &kegs),
            [None]
        );
        assert_eq!(
            brew_keep(&[dep("libsodium")], &[("atuin", false)], &kegs),
            [Some("the installed atuin requires it".to_string())]
        );
    }

    #[test]
    fn only_a_dependency_receipt_that_says_on_request_false_lets_it_go() {
        for (on_request, why) in [
            (Some(false), None),
            (Some(true), Some("installed on request")),
            (
                None,
                Some("its install receipt does not say it was installed as a dependency"),
            ),
        ] {
            let kegs = [keg("libsodium", on_request, &[])];
            assert_eq!(
                brew_keep(&[dep("libsodium")], &[], &kegs),
                [why.map(str::to_string)]
            );
        }
        // The trial package was installed on request; its receipt decides nothing.
        let package = Formula {
            name: "atuin",
            removable: true,
            dependency: false,
        };
        assert_eq!(
            brew_keep(&[package], &[], &[keg("atuin", Some(true), &[])]),
            [None]
        );
        // A rack with several versions stays anyway; a dependent says why instead of a block.
        let several = Formula {
            name: "atuin",
            removable: false,
            dependency: false,
        };
        let kegs = [
            keg("atuin", Some(true), &[]),
            keg("a", None, &["atuin"]),
            keg("b", None, &["atuin"]),
        ];
        assert_eq!(
            brew_keep(&[several], &[], &kegs),
            [Some("the installed a, b require it".to_string())]
        );
    }

    fn decl(adapter: &str, name: &str) -> Declared {
        Declared {
            id: format!("extra.{name}"),
            module: "extra".into(),
            adapter: adapter.into(),
            name: name.into(),
        }
    }

    #[test]
    fn a_declaration_keeps_the_same_package_by_any_spelling_and_an_overlapping_version() {
        let brew = [decl(HOMEBREW, "atuin")];
        assert!(declared_by(&brew, HOMEBREW, "homebrew/core/atuin").is_some());
        assert!(declared_by(&brew, MISE, "atuin").is_none());
        assert!(declared_by(&brew, HOMEBREW, "duckdb").is_none());
        for (declared, trial, overlaps) in [
            ("node", "node@22", true),
            ("node@22", "node", true),
            ("node@22", "node@22.1", true),
            ("node@22.1", "node@22", true),
            ("node@lts", "node@22", true),
            ("node@20", "node@22", false),
            ("node@2", "node@22", false),
        ] {
            let d = [decl(MISE, declared)];
            assert_eq!(
                declared_by(&d, MISE, trial).is_some(),
                overlaps,
                "{declared} {trial}"
            );
        }
        let t = record("a", HOMEBREW, "atuin", &[]);
        let v = versions("homebrew/core/atuin", &[]);
        assert_eq!(
            package_rule(&t, t.package.as_ref().unwrap(), &[], &brew, Some(&v)).unwrap(),
            keep("module extra declares it (extra.atuin)")
        );
    }
}
