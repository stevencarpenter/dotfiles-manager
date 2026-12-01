//! The `--script` trial: fetch an install script over HTTPS and run it in a recorded window.

use super::window::{self, Watch};
use super::{
    Args, Outcome, ScriptArgs, candidates, conclude, data_candidates, observe, print_observed,
};
use crate::adapters::script::ADAPTER;
use crate::apply_cmd::stale;
use crate::git::{Git, guarded_checkouts, tracked_status};
use crate::read_fs::read_regular_bounded;
use crate::sandbox::{
    Confined, MAX_SCRIPT, account_login_shell, download, ended, io_failed, not_regular, profile,
    protected, ranked, sandbox_exec, script_env, tracked_changes, write_private,
};
use crate::{Ctx, read_existing_binding, state_cmd, usage};
use dfm_engine::fsys::is_apfs;
use dfm_engine::{Runner, Store, now_ns, signal};
use dfm_model::digest::sha256_hex;
use dfm_model::display::{bounded_visible, visible};
use dfm_model::plan::Binary;
use dfm_model::state::{
    Baseline, BaselinePath, Class, InodeFence, JournalEntry, Ledger, Observed, Phase, Recovery,
    SCHEMA, Stamp, Status, TRIAL_SCHEMA_FENCE, TRIAL_SCHEMA_SCRIPT, TrialRecord, TrialScript,
    rfc3339, valid_id,
};
use dfm_model::{Code, Refusal};
use serde_json::json;
use std::ffi::OsStr;
use std::fs;
use std::io::{IsTerminal, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The trial's unknown effects plus the ones a script adds ([`dfm_model::state::SCRIPT_UNKNOWN`]).
pub(super) const UNKNOWN: [&str; 7] = [
    "services",
    "paths-outside-baseline",
    "provider-caches",
    "script-downloads",
    "later-self-updates",
    "keychain",
    "remote-effects",
];

pub(super) const HINT_TTY: &str =
    "note: the script reads /dev/tty; pass --tty to answer its prompts";
pub(super) const HINT_STARTUP: &str = "note: the script edits shell startup files; files in the dotfiles repo are write-protected during the run; pass the script's own opt-out if it has one";

/// A script in the cache, as the preview showed it and the run uses it.
#[derive(Debug)]
pub(crate) struct Fetched {
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
    pub effective_url: String,
    pub body: Vec<u8>,
}

/// `<cache_dir>/scripts/<sha256(url)>` and its sidecar `<...>.json`
/// `{"url","effective_url","sha256","bytes"}`.
pub(crate) fn cache_paths(cache_dir: &Path, url: &str) -> (PathBuf, PathBuf) {
    let file = cache_dir.join("scripts").join(sha256_hex(url.as_bytes()));
    let sidecar = file.with_extension("json");
    (file, sidecar)
}

/// The inode fence of the new file `probe`, or `None` when it cannot be read or is not on an
/// APFS volume: only APFS is known to number a new file above every older one.
fn fence(probe: &Path) -> Option<InodeFence> {
    let m = fs::symlink_metadata(probe).ok()?;
    is_apfs(probe).then(|| InodeFence {
        dev: m.dev(),
        ino: m.ino(),
    })
}

/// Fetches `url` once with curl through the runner and caches the bytes (mode 0600) with a
/// sidecar. Only `https` is accepted, also after redirects.
pub(crate) fn fetch(runner: &Runner, cache_dir: &Path, url: &str) -> Result<Fetched, Refusal> {
    let (file, sidecar) = cache_paths(cache_dir, url);
    let (tmp, body, effective_url) = download(runner, cache_dir, url)?;
    let drop_tmp = || {
        let _ = fs::remove_file(&tmp);
    };
    let bytes = u64::try_from(body.len()).unwrap_or(u64::MAX);
    let sha256 = sha256_hex(&body);
    let private = fs::Permissions::from_mode(0o600);
    fs::set_permissions(&tmp, private.clone())
        .and_then(|()| fs::rename(&tmp, &file))
        .map_err(io_failed(&file))
        .inspect_err(|_| drop_tmp())?;
    let side =
        json!({"url": url, "effective_url": effective_url, "sha256": sha256, "bytes": bytes});
    fs::write(&sidecar, side.to_string())
        .and_then(|()| fs::set_permissions(&sidecar, private))
        .map_err(io_failed(&sidecar))?;
    Ok(Fetched {
        path: file,
        sha256,
        bytes,
        effective_url,
        body,
    })
}

/// The cached script without a fetch. `None` when the file or the sidecar is missing.
pub(crate) fn cached(cache_dir: &Path, url: &str) -> Result<Option<Fetched>, Refusal> {
    let (file, sidecar) = cache_paths(cache_dir, url);
    let missing =
        |p: &Path| fs::symlink_metadata(p).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    if missing(&file) || missing(&sidecar) {
        return Ok(None);
    }
    let read = |p: &Path| read_regular_bounded(p, MAX_SCRIPT, io_failed(p), || not_regular(p));
    let (body, side) = (read(&file)?, read(&sidecar)?);
    let side: serde_json::Value = serde_json::from_slice(&side).unwrap_or_default();
    let sha256 = sha256_hex(&body);
    let changed = || {
        Refusal::new(
            Code::PlanStale,
            format!(
                "the cached script for {} changed since the preview; run the preview again",
                visible(url)
            ),
        )
    };
    if side["sha256"].as_str() != Some(sha256.as_str()) {
        return Err(changed());
    }
    let effective_url = side["effective_url"].as_str().ok_or_else(changed)?.into();
    Ok(Some(Fetched {
        path: file,
        sha256,
        bytes: u64::try_from(body.len()).unwrap_or(u64::MAX),
        effective_url,
        body,
    }))
}

/// The preview notes, from plain text matches. A hint is not a guarantee in either direction.
pub(super) fn hints(body: &[u8]) -> Vec<&'static str> {
    let has = |n: &[u8]| body.windows(n.len()).any(|w| w == n);
    let mut out = Vec::new();
    if has(b"/dev/tty") {
        out.push(HINT_TTY);
    }
    if [".zshrc", ".zshenv", ".bashrc", ".profile"]
        .iter()
        .any(|f| has(f.as_bytes()))
    {
        out.push(HINT_STARTUP);
    }
    out
}

/// The executables named `tool` in `path_var` and `provider_path(home)`, in search order: a
/// regular file with an execute bit, or a link to one. An unreadable entry counts as absent;
/// the sandbox, not this check, is what protects the machine. Relative and empty PATH entries
/// are skipped, as [`window::binary`] skips them.
pub(super) fn on_path(home: &Path, path_var: &OsStr, tool: &str) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for d in std::env::split_paths(path_var).chain(crate::provider_path(home)) {
        if d.is_absolute() && !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs.into_iter()
        .map(|d| d.join(tool))
        .filter(|p| {
            fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .collect()
}

/// What the script preview shows and the digest covers.
struct Decision {
    trial_id: String,
    tool: String,
    url: String,
    fetched: Fetched,
    shell: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
    tty: bool,
    baseline: Vec<BaselinePath>,
    data: Vec<BaselinePath>,
    skipped: Vec<String>,
    binary: Binary,
    stamp: Stamp,
    /// SHA-256 of the sandbox profile text. The profile follows from the ledger, the layout and
    /// TMPDIR; a ledger change between the preview and the run makes the digest stale.
    profile_sha256: String,
}

impl Decision {
    /// Mirrors the package trial's digest, with the script in place of the provider.
    fn digest(&self, salt: &[u8]) -> Result<String, Refusal> {
        let view = |ps: &[BaselinePath]| -> Vec<serde_json::Value> {
            ps.iter()
                .map(|p| json!({"path": p.path, "existed": p.existed, "sha256": p.sha256}))
                .collect()
        };
        let env = serde_json::to_vec(&self.env)
            .map_err(|e| Refusal::new(Code::IoFailed, e.to_string()))?;
        let doc = json!({
            "trial_id": self.trial_id,
            "tool": self.tool,
            "script": {
                "url": self.url,
                "effective_url": self.fetched.effective_url,
                "sha256": self.fetched.sha256,
                "bytes": self.fetched.bytes,
                "shell": self.shell,
                "args": self.args,
                "env": dfm_model::merge::salted(salt, &env),
                "tty": self.tty,
            },
            "baseline": view(&self.baseline),
            "data": view(&self.data),
            "data_skipped": self.skipped,
            "unknown": UNKNOWN,
            "profile_sha256": self.profile_sha256,
            "binary": {"version": self.binary.version, "sha256": self.binary.sha256},
            "binding": {
                "profile": self.stamp.profile,
                "machine_id": self.stamp.machine_id,
                "binding_digest": self.stamp.binding_digest,
            },
        });
        // `serde_json::Value` keeps object keys sorted, so the bytes are canonical.
        serde_json::to_vec(&doc)
            .map(|b| sha256_hex(&b))
            .map_err(|e| Refusal::new(Code::IoFailed, format!("cannot digest the trial: {e}")))
    }

    /// The record as `create_trial` writes it before the run: no exit, window or binary yet.
    /// The tool is never pre-existing: `run` refuses a tool that is already on PATH.
    fn record(&self, created: u64, before: Vec<Observed>) -> TrialRecord {
        let mut record = TrialRecord {
            schema: TRIAL_SCHEMA_SCRIPT,
            binding: self.stamp.clone(),
            trial_id: self.trial_id.clone(),
            tool: self.tool.clone(),
            created_unix_ns: created,
            baseline: Baseline {
                data: self.data.clone(),
                tool_preexisting: false,
                paths: self.baseline.clone(),
                owners: vec![],
            },
            owned_outputs: vec![],
            package: None,
            unknown: UNKNOWN.iter().map(|u| u.to_string()).collect(),
            adopted: None,
            script: Some(TrialScript {
                url: self.url.clone(),
                effective_url: self.fetched.effective_url.clone(),
                sha256: self.fetched.sha256.clone(),
                bytes: self.fetched.bytes,
                shell: self.shell.clone(),
                args: self.args.clone(),
                env_from: Vec::new(),
                env: self.env.clone(),
                tty: self.tty,
                before,
                exit: None,
                window: None,
                binary: None,
                fence: None,
            }),
        };
        if let Some(script) = &mut record.script {
            script.protect_environment();
        }
        record
    }

    fn print(&self, out: &mut dyn Write, digest: &str) -> std::io::Result<()> {
        let f = &self.fetched;
        let file = visible(&f.path.display().to_string());
        writeln!(out, "trial: {} tool={}", self.trial_id, self.tool)?;
        writeln!(
            out,
            "script: {} -> {} sha256:{} bytes={}",
            visible(&self.url),
            visible(&f.effective_url),
            f.sha256,
            f.bytes
        )?;
        writeln!(out, "script file: {file}")?;
        let mut run = vec![format!("/bin/{}", self.shell), file];
        run.extend(self.args.iter().map(|a| visible(a)));
        writeln!(out, "run: sandbox-exec {} tty={}", run.join(" "), self.tty)?;
        let env: Vec<String> = self
            .env
            .iter()
            .map(|(n, v)| {
                format!(
                    "{n}={}",
                    if super::FIXED_ENV.contains(&n.as_str()) {
                        visible(v)
                    } else {
                        "[redacted]".into()
                    }
                )
            })
            .collect();
        writeln!(out, "env: {}", env.join(" "))?;
        for h in hints(&f.body) {
            writeln!(out, "{h}")?;
        }
        print_observed(out, &self.baseline, &self.data, &self.skipped)?;
        writeln!(
            out,
            "watch: shell startup files, bin directories and top-level listings are observed before and after the run; they are not in the digest"
        )?;
        writeln!(
            out,
            "cleanup scope: dfm purge of a script trial is not available yet (DFM-82); the window in the record lists what changed"
        )?;
        writeln!(
            out,
            "unknown: {} (candidates for review, never owned cleanup scope)",
            UNKNOWN.join(" ")
        )?;
        writeln!(out, "plan digest: {digest}")
    }
}

pub(super) fn run(
    ctx: &Ctx,
    args: &Args,
    s: &ScriptArgs,
    out: &mut dyn Write,
) -> Result<(), Refusal> {
    let w =
        |e: std::io::Error| Refusal::new(Code::IoFailed, format!("output failed: {}", e.kind()));
    let binding = read_existing_binding(ctx)?.ok_or_else(|| {
        Refusal::new(
            Code::BindingInvalid,
            "this machine is not bound; run bind first",
        )
    })?;
    // The tool name passed `valid_id` in `parse_args`.
    let tool = args.package.clone();
    let trial_id = args.id.clone().unwrap_or_else(|| format!("trial-{tool}"));
    if !valid_id(&trial_id) {
        return Err(usage(
            "--id must be lowercase ASCII letters, digits, '.', '_' or '-' (1 to 64 characters)",
        ));
    }
    let binary = crate::plan_cmd::binary_identity()?;
    let stamp = Stamp::of(&binding);
    // The sandbox dry run and the fetch run child processes, so a stop request ends them
    // instead of leaving them running.
    signal::install()?;
    let stop = || signal::requested().map_or(Ok(()), Err);
    let (layout, sys) = (ctx.layout(), ctx.sys()?);
    // A tool that is already on PATH would hide what the script installs; nothing is fetched.
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    // Checked here and again under the lock: another installer may add the tool in between.
    let preexisting = || {
        let found = on_path(&layout.home, &path_var, &tool);
        if found.is_empty() {
            return Ok(());
        }
        let shown: Vec<String> = found
            .iter()
            .map(|p| visible(&p.display().to_string()))
            .collect();
        Err(Refusal::new(
            Code::Conflict,
            format!(
                "an executable named {tool} is already on PATH: {}; remove or purge it first",
                shown.join(", ")
            ),
        ))
    };
    preexisting()?;
    // The checkouts the sandbox protects and the guard watches hang off the bound root.
    let (root, _) = crate::canonical_root(&binding, None)?;
    let runner = ctx.runner(&sys);
    let fail = state_cmd::fail_from_env()?;
    let readable =
        Store::open_read(sys, &layout, fail.clone())?.ok_or_else(crate::state_lost_refusal)?;
    readable.require_identity(&binding)?;
    super::check_new_id(&readable, &trial_id)?;
    let paths = candidates(&layout.home, &tool, &args.configs)?;
    for p in &paths {
        readable.check_claim(p)?;
    }
    let (mut data, mut skipped) = (Vec::new(), Vec::new());
    for d in data_candidates(&layout.home, &tool) {
        if paths.contains(&d) {
            continue;
        }
        match readable.check_claim(&d) {
            Ok(()) => data.push(d),
            Err(e) => skipped.push(format!("{d} not observed ({})", e.detail)),
        }
    }
    let missing = || {
        Refusal::new(
            Code::PlanStale,
            format!(
                "the script cache for {} is missing; run the preview again",
                visible(&s.url)
            ),
        )
    };
    let dfm_env: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect();
    // The script environment and the sandbox profile for `ledger`; neither needs the script.
    let confine = |ledger: &Ledger| -> Result<(Vec<(String, String)>, String), Refusal> {
        let env = script_env(&runner, &dfm_env, s.tty, &s.env, |u| {
            account_login_shell(&runner, u)
        })?;
        let temp = env
            .iter()
            .find_map(|(n, v)| (n == "TMPDIR").then(|| PathBuf::from(v)))
            .unwrap_or_else(std::env::temp_dir);
        Ok((env, profile(&protected(&layout, &root, ledger, &temp)?)?))
    };
    // A system without a working sandbox refuses before anything is fetched or cached.
    let ledger = readable.read_ledger_lenient()?;
    let confined = confine(&ledger)?;
    let sandbox = sandbox_exec(&runner, &confined.1)?;
    stop()?;
    // An approval runs the bytes the preview cached; it never fetches again.
    let fetched = match &args.yes_plan {
        None => fetch(&runner, &layout.cache_dir, &s.url)?,
        Some(_) => cached(&layout.cache_dir, &s.url)?.ok_or_else(missing)?,
    };
    stop()?;
    // The decision and the sandbox profile for it; the digest covers the profile's hash.
    let decide = |fetched: Fetched,
                  (env, profile): (Vec<(String, String)>, String)|
     -> Result<(Decision, String), Refusal> {
        let baseline = paths.iter().map(|p| observe(p)).collect::<Result<_, _>>()?;
        let (mut seen, mut skipped) = (Vec::new(), skipped.clone());
        for p in &data {
            match observe(p) {
                Ok(b) => seen.push(b),
                Err(e) => skipped.push(format!("{p} not observed ({})", e.detail)),
            }
        }
        let decision = Decision {
            trial_id: trial_id.clone(),
            tool: tool.clone(),
            url: s.url.clone(),
            fetched,
            shell: s.shell.clone(),
            args: s.args.clone(),
            env,
            tty: s.tty,
            baseline,
            data: seen,
            skipped,
            binary: binary.clone(),
            stamp: stamp.clone(),
            profile_sha256: sha256_hex(profile.as_bytes()),
        };
        Ok((decision, profile))
    };
    let (first, _) = decide(fetched, confined)?;
    let env_salt = |store: &Store| {
        store.salt()?.ok_or_else(|| {
            Refusal::new(Code::StateInvalid, "state/salt is missing; run dfm bind with the current identity before approving a script trial")
        })
    };
    let digest = first.digest(&env_salt(&readable)?)?;
    if let Some(i) = &ctx.isolated {
        writeln!(out, "isolated: true {i}").map_err(w)?;
    }
    first.print(out, &digest).map_err(w)?;
    let approved = match &args.yes_plan {
        Some(approved) if *approved != digest => return Err(stale(approved, &digest)),
        Some(approved) => approved,
        None if args.preview => return Ok(()),
        None => {
            return Err(Refusal::new(
                Code::ApprovalRequired,
                format!(
                    "nothing was changed. Fix: read the trial above, then run again with --yes-plan {digest}"
                ),
            ));
        }
    };
    if s.tty && !std::io::stdin().is_terminal() {
        return Err(usage("--tty needs a terminal on standard input"));
    }
    drop(readable);
    fail.hit("trial-before-lock")?;

    // Take the lock, then decide again from the cached bytes: the ledger, the baseline or the
    // cache may have changed since the preview.
    let store = Store::open_write_with(sys, &layout, fail.clone(), false)?;
    if !store.is_initialized() {
        return Err(store.stamp(crate::state_lost_refusal()));
    }
    let locked = (|| {
        store.require_identity(&binding)?;
        preexisting()?;
        let ledger = store.read_ledger()?;
        let fetched = cached(&layout.cache_dir, &s.url)?.ok_or_else(missing)?;
        let (locked, profile) = decide(fetched, confine(&ledger)?)?;
        stop()?;
        let locked_digest = locked.digest(&env_salt(&store)?)?;
        if locked_digest != digest {
            return Err(stale(approved, &locked_digest));
        }
        Ok((locked, profile))
    })();
    let (locked, profile_text) = locked.map_err(|r| store.stamp(r))?;
    let started = now_ns().map_err(|r| store.stamp(r))?;
    let op_id = format!("trial-{started}-{}", std::process::id());
    // The guard snapshot and the window baseline come before the record, so the record never
    // claims a window that was not observed.
    let git = Git::new(ctx, &sys);
    let watch: Vec<Watch> = window::watch_set(&layout.home, &locked.env);
    let (checkouts, tracked, before) = (|| {
        let checkouts = guarded_checkouts(&root)?;
        let tracked = tracked_status(&git, &checkouts)?;
        Ok((checkouts, tracked, window::observe(&watch)?))
    })()
    .map_err(|r: Refusal| store.stamp(r))?;
    let mut record = locked.record(started, before);
    // Half the record budget for `before` leaves room for any window `shrink_window` keeps.
    window::check_before_run(&record).map_err(|r| store.stamp(r))?;
    // The run executes a copy of the verified bytes, not the URL-keyed cache file a concurrent
    // preview (no lock) may replace. It is a manager-private temporary file, the only write
    // before the record, and it is removed on every exit path from here on.
    let run_file = layout
        .cache_dir
        .join("scripts")
        .join(format!("run-{trial_id}-{}", std::process::id()));
    write_private(&run_file, &locked.fetched.body).map_err(|r| store.stamp(r))?;
    let drop_run_file = || {
        let _ = fs::remove_file(&run_file);
    };
    // The run file is new (`write_private` refuses an existing entry) and made after `before`,
    // so it is the fence probe: whatever the script creates gets a higher inode number.
    if let Some(sc) = record.script.as_mut() {
        sc.fence = fence(&run_file);
        if sc.fence.is_some() {
            record.schema = TRIAL_SCHEMA_FENCE;
        }
    }
    // The exclusive create makes a record another run wrote since the check above a conflict.
    match store.create_trial(&record) {
        Ok(true) => {}
        Ok(false) => {
            drop_run_file();
            return Err(store.stamp(super::id_taken(&trial_id, false)));
        }
        Err(e) => {
            drop_run_file();
            return Err(e);
        }
    }
    fail.hit("trial-script-after-record")
        .inspect_err(|_| drop_run_file())
        .map_err(|r| store.stamp(r))?;

    // From here on the record exists and every outcome ends in a receipt and a result line; a
    // refusal is after a mutation, so it exits 1 (or the stop request's own exit).
    let journal = |phase, recovery, reason| -> Result<(), Refusal> {
        store.append_journal(&JournalEntry {
            schema: SCHEMA,
            op_id: op_id.clone(),
            op: "trial-script".into(),
            phase,
            at: rfc3339(now_ns()?),
            resource: trial_id.clone(),
            adapter: ADAPTER.into(),
            class: Class::Normal,
            recovery,
            token: None,
            reason,
        })
    };
    // The intent has no path: the window in the record is what the run changed.
    let empty = Recovery {
        outputs: vec![],
        snapshot: None,
    };
    // The script's working directory: a fresh private directory under its TMPDIR, which the
    // sandbox lets it write (the runner's own directory is in the denied cache dir). It is
    // removed after the run; an entry that already exists is not dfm's and is left alone.
    let work = locked
        .env
        .iter()
        .find_map(|(n, v)| (n == "TMPDIR").then(|| PathBuf::from(v)))
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("dfm-trial-{trial_id}-{}", std::process::id()));
    let mut work_made = false;
    let end = journal(Phase::Intent, Some(empty), None).and_then(|()| {
        Confined {
            sandbox: &sandbox,
            profile: profile_text,
            shell: &locked.shell,
            file: &run_file,
            args: &locked.args,
            env: &locked.env,
            tty: locked.tty,
            work: &work,
        }
        .run(&runner, &mut work_made)
    });
    let (exit, failed) = ended(end);
    let mut problems: Vec<Refusal> = failed.into_iter().collect();
    let found = window::binary(&layout.home, &path_var, &tool);
    if let Some(sc) = record.script.as_mut() {
        sc.window = match window::observe(&watch) {
            Ok(after) => Some(window::diff(&sc.before, &after)),
            Err(e) => {
                problems.push(e);
                None
            }
        };
        sc.exit = exit;
        sc.binary = found;
    }
    match tracked_status(&git, &checkouts) {
        Ok(now) => {
            let changed = tracked_changes(&tracked, &now);
            if !changed.is_empty() {
                problems.push(Refusal::new(Code::Conflict, changed.join("; ")));
            }
        }
        Err(e) => problems.push(Refusal::new(
            e.code,
            format!(
                "the tracked files could not be checked after the script: {}",
                e.detail
            ),
        )),
    }
    // The exit and the binary always fit; the window shrinks to what the write cap allows.
    let shrunk = match window::shrink_window(&mut record, window::MAX_RECORD_BYTES) {
        Ok(s) => s,
        Err(e) => {
            problems.push(e);
            window::Shrunk::default()
        }
    };
    let written = match store.write_trial(&record) {
        Ok(()) => true,
        Err(e) => {
            problems.push(e);
            false
        }
    };
    // The record keeps the script's sha256; a later preview fetches it again.
    let (cache_file, sidecar) = cache_paths(&layout.cache_dir, &s.url);
    for p in [cache_file, sidecar, run_file] {
        if let Err(e) = fs::remove_file(&p)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            problems.push(io_failed(&p)(e));
        }
    }
    if work_made
        && let Err(e) = fs::remove_dir_all(&work)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        problems.push(io_failed(&work)(e));
    }
    if problems.is_empty()
        && let Err(n) = journal(Phase::Done, None, None)
    {
        problems.push(Refusal::new(
            n.code,
            format!(
                "the script ran, but the outcome could not be journaled: {}",
                n.detail
            ),
        ));
    }
    let stopped = ranked(problems).map(|mut e| {
        if let Err(n) = journal(Phase::Failed, None, Some(bounded_visible(&e.detail, 1024))) {
            e = Refusal::new(
                e.code,
                format!(
                    "{}; the outcome could not be journaled: {}",
                    e.detail, n.detail
                ),
            );
        }
        e.after_mutation()
    });
    let has_binary = record.script.as_ref().is_some_and(|sc| sc.binary.is_some());
    let notes: Vec<String> = [
        (!has_binary).then(|| format!("the tool {tool} is not on PATH or cannot be hashed")),
        (written && shrunk.any()).then(|| {
            format!(
                "the window was shrunk to fit the record: {} entries dropped{}; {} recorded",
                shrunk.dropped_entries,
                if shrunk.dropped_before {
                    ", before-states removed"
                } else {
                    ""
                },
                if has_binary {
                    "the exit and the binary are"
                } else {
                    "the exit is"
                }
            )
        }),
    ]
    .into_iter()
    .flatten()
    .collect();
    let note = (!notes.is_empty()).then(|| format!("note: {}", notes.join("; ")));
    conclude(
        ctx,
        &store,
        Outcome {
            after: None,
            trial_id: &trial_id,
            op_id: &op_id,
            adapter: ADAPTER,
            status: if stopped.is_none() {
                Status::Updated
            } else {
                Status::Failed
            },
            started,
            stopped,
            binary,
            stamp,
            digest,
            note,
        },
        out,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use dfm_model::state::SCRIPT_UNKNOWN;

    fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(n, v)| ((*n).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn unknown_is_the_trial_list_then_the_script_list() {
        assert_eq!(UNKNOWN[..3], super::super::UNKNOWN);
        assert_eq!(UNKNOWN[3..], SCRIPT_UNKNOWN);
    }

    #[test]
    fn hints_match_plain_text() {
        assert_eq!(hints(b"x\n cat < /dev/tty"), [HINT_TTY]);
        assert_eq!(hints(b"echo >> ~/.zshrc"), [HINT_STARTUP]);
        assert_eq!(
            hints(b"read x </dev/tty; echo >> ~/.profile"),
            [HINT_TTY, HINT_STARTUP]
        );
        assert!(hints(b"nothing").is_empty());
    }

    #[test]
    fn cache_paths_are_keyed_by_the_url_hash() {
        let (f, s) = cache_paths(Path::new("/c"), "https://a/b");
        assert_eq!(f, Path::new("/c/scripts").join(sha256_hex(b"https://a/b")));
        assert_eq!(s.extension().unwrap(), "json");
        assert_eq!(s.with_extension(""), f);
    }

    #[test]
    fn the_digest_covers_the_script_bytes_the_environment_tty_and_the_profile() {
        let d = |sha: &str, env: &[(&str, &str)], tty: bool, profile: &str| {
            Decision {
                trial_id: "trial-boat".into(),
                tool: "boat".into(),
                url: "https://boat.dev/install".into(),
                fetched: Fetched {
                    path: "/c/scripts/x".into(),
                    sha256: sha.into(),
                    bytes: 1,
                    effective_url: "https://boat.dev/install".into(),
                    body: vec![],
                },
                shell: "sh".into(),
                args: vec![],
                env: pairs(env),
                tty,
                baseline: vec![],
                data: vec![],
                skipped: vec![],
                binary: Binary {
                    version: "0".into(),
                    sha256: "b".into(),
                },
                stamp: Stamp {
                    profile: "p".into(),
                    machine_id: "m".into(),
                    binding_digest: "d".into(),
                },
                profile_sha256: profile.into(),
            }
            .digest(b"test salt")
            .unwrap()
        };
        let home = [("HOME", "/h")];
        let base = d("s1", &home, false, "p1");
        assert_eq!(base, d("s1", &home, false, "p1"));
        assert_ne!(base, d("s2", &home, false, "p1"));
        assert_ne!(base, d("s1", &[("HOME", "/g")], false, "p1"));
        assert_ne!(base, d("s1", &home, true, "p1"));
        assert_ne!(base, d("s1", &home, false, "p2"));
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dfm-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn on_path_finds_executables_and_ignores_the_rest() {
        let dir = scratch("on-path");
        let mode =
            |p: &Path, m: u32| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
        for (d, m) in [("bin", 0o755), ("bin2", 0o644)] {
            fs::create_dir(dir.join(d)).unwrap();
            fs::write(dir.join(d).join("t"), b"#!/bin/sh\n").unwrap();
            mode(&dir.join(d).join("t"), m);
        }
        fs::create_dir(dir.join("bin3")).unwrap();
        std::os::unix::fs::symlink(dir.join("bin/t"), dir.join("bin3/t")).unwrap();
        fs::create_dir(dir.join("bin4")).unwrap();
        std::os::unix::fs::symlink(dir.join("bin2/t"), dir.join("bin4/t")).unwrap();
        let path = std::env::join_paths(
            ["bin", "bin2", "bin3", "bin4", "bin", "absent"].map(|d| dir.join(d)),
        )
        .unwrap();
        let home = dir.join("home");
        assert_eq!(
            on_path(&home, &path, "t"),
            [dir.join("bin/t"), dir.join("bin3/t")]
        );
        // A relative entry resolves against the working directory and is skipped, also when
        // it reaches the executable `bin/t`; so is an empty entry.
        let cwd = std::env::current_dir().unwrap();
        let up: PathBuf = cwd.components().skip(1).map(|_| "..").collect();
        let rel_bin = up.join(dir.join("bin").strip_prefix("/").unwrap());
        assert!(fs::metadata(rel_bin.join("t")).is_ok());
        let rel = std::env::join_paths([PathBuf::new(), rel_bin]).unwrap();
        assert!(on_path(&home, &rel, "t").is_empty());
        assert!(on_path(&home, &path, "dfm-no-such-tool").is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_cached_script_must_match_its_sidecar() {
        let dir = std::env::temp_dir().join(format!("dfm-script-cache-{}", std::process::id()));
        let url = "https://a/b";
        let (file, side) = cache_paths(&dir, url);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        assert!(cached(&dir, url).unwrap().is_none());
        fs::write(&file, b"echo hi\n").unwrap();
        assert!(cached(&dir, url).unwrap().is_none());
        let sidecar = |sha: &str| {
            json!({"url": url, "effective_url": url, "sha256": sha, "bytes": 8}).to_string()
        };
        fs::write(&side, sidecar(&sha256_hex(b"echo hi\n"))).unwrap();
        let got = cached(&dir, url).unwrap().unwrap();
        assert_eq!((got.bytes, got.body.as_slice()), (8, &b"echo hi\n"[..]));
        fs::write(&file, b"echo HI\n").unwrap();
        assert_eq!(cached(&dir, url).unwrap_err().code, Code::PlanStale);
        fs::remove_dir_all(&dir).unwrap();
    }
}
