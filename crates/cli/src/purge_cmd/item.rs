//! One package that purge may uninstall: the trial package or a dependency its install added.

use super::rules::{self, FreshInstall};
use super::{PackageKeep, Step, line, step_json};
use crate::adapters::package;
use dfm_engine::Runner;
use dfm_model::display::visible;
use dfm_model::{Code, Refusal};
use serde_json::json;
use std::io::Write;

pub(super) struct VersionEvidence {
    pub(super) selector: String,
    pub(super) version: String,
    pub(super) installed: Vec<String>,
}

/// The trial package or one of its dependencies, with what purge does with it. Only [`PackageItem::probe`]
/// gives the step `Do`, and only with a [`FreshInstall`].
pub(super) struct PackageItem {
    name: String,
    step: Step<PackageKeep>,
    evidence: Option<VersionEvidence>,
}

impl PackageItem {
    pub(super) fn keep(name: &str, why: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            step: Step::Keep(PackageKeep::Retained(why.into())),
            evidence: None,
        }
    }

    pub(super) fn probe(
        runner: &Runner,
        adapter: &str,
        name: &str,
        fresh: FreshInstall,
    ) -> Result<Self, Refusal> {
        let (selector, version) = (fresh.selector(), fresh.version());
        let installed = package::trial_versions(runner, adapter, selector)?;
        let step = rules::probe_step(adapter, version, &installed);
        Ok(Self {
            name: name.into(),
            step,
            evidence: Some(VersionEvidence {
                selector: selector.into(),
                version: version.into(),
                installed,
            }),
        })
    }

    /// Keeps the package for `why`; the listing stays in the preview and the digest.
    pub(super) fn retain(&mut self, why: String) {
        self.step = Step::Keep(PackageKeep::Retained(why));
    }

    /// The rack name of an installed Homebrew formula that purge would uninstall now, or that
    /// several versions keep: the receipts decide whether it stays.
    pub(super) fn formula(&self) -> Option<&str> {
        let e = self.evidence.as_ref()?;
        let installed = matches!(
            self.step,
            Step::Do | Step::Keep(PackageKeep::SeveralVersions)
        );
        e.selector
            .strip_prefix("homebrew/core/")
            .filter(|_| installed)
    }

    /// The rack this item uninstalls, as (name, cask), when its step is `Do`.
    pub(super) fn rack(&self) -> Option<(&str, bool)> {
        let e = self.evidence.as_ref().filter(|_| self.step == Step::Do)?;
        [("homebrew/core/", false), ("homebrew/cask/", true)]
            .into_iter()
            .find_map(|(prefix, cask)| Some((e.selector.strip_prefix(prefix)?, cask)))
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    pub(super) fn step(&self) -> &Step<PackageKeep> {
        &self.step
    }

    pub(super) fn evidence(&self) -> Option<&VersionEvidence> {
        self.evidence.as_ref()
    }

    pub(super) fn json(&self) -> serde_json::Value {
        json!({"name": self.name, "step": step_json(&self.step), "versions": self.evidence.as_ref().map(|v| json!({"selector": v.selector, "trial_version": v.version, "installed": v.installed}))})
    }

    pub(super) fn print(&self, out: &mut dyn Write, action: &str) -> std::io::Result<()> {
        let mut what = format!("{action} {}", visible(&self.name));
        if let Some(e) = &self.evidence {
            what.push_str(&format!(
                " (trial version {}; installed: {})",
                visible(&e.version),
                visible(&e.installed.join(", "))
            ));
        }
        line(out, &what, &self.step)
    }

    pub(super) fn check_before(
        &self,
        runner: &Runner,
        adapter: &str,
    ) -> Result<(&str, &[String]), Refusal> {
        let e = self
            .evidence
            .as_ref()
            .filter(|_| self.step == Step::Do)
            .ok_or_else(|| Refusal::new(Code::StateInvalid, "uninstall lacks verified versions"))?;
        if package::trial_versions(runner, adapter, &e.selector)? != e.installed {
            return Err(Refusal::new(
                Code::PlanStale,
                format!(
                    "the installed versions of {} changed after approval",
                    self.name
                ),
            ));
        }
        Ok((&e.selector, &e.installed))
    }

    pub(super) fn check_after(&self, runner: &Runner, adapter: &str) -> Result<(), Refusal> {
        let e = self
            .evidence
            .as_ref()
            .ok_or_else(|| Refusal::new(Code::StateInvalid, "uninstall lacks verified versions"))?;
        if !package::trial_versions(runner, adapter, &e.selector)?.is_empty() {
            return Err(Refusal::new(
                Code::IoFailed,
                format!(
                    "postcondition failed: {} has unexpected versions after uninstall",
                    self.name
                ),
            ));
        }
        Ok(())
    }
}
