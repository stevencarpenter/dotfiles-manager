//! Update the official pi installation, then each user package independently.

use super::{Draft, Env, Row, args, call, call_at, display_arg, native_runner, version};
use dfm_engine::proc::Runner;
use dfm_model::{state::Status, updater::Updater};

/// `pi list` indents sources by two spaces and their installation paths by four.
/// A filtered declaration carries the same source plus the display suffix " (filtered)".
fn sources(list: &str) -> Result<Vec<&str>, (String, bool)> {
    if list.trim() == "No packages installed." {
        return Ok(vec![]);
    }
    let mut lines = list.lines();
    if lines.next() != Some("User packages:") {
        return Err(("pi list: unrecognized user package listing".into(), false));
    }
    let mut packages = Vec::new();
    for line in lines {
        if line.starts_with("    ") || line.is_empty() {
            continue;
        }
        let source = line
            .strip_prefix("  ")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ("pi list: unrecognized user package entry".into(), false))?;
        packages.push(source.strip_suffix(" (filtered)").unwrap_or(source));
    }
    Ok(packages)
}

/// Pi reports the observed npm versions or Git commits in the result of a single
/// extension update. A warning (e.g. stale npm metadata) can exit zero without updating.
fn package(r: &Runner, env: &Env, source: &str) -> Result<Option<String>, (String, bool)> {
    // Pi resolves a relative local source argument from cwd. Its matching user
    // declaration resolves from the agent directory. Use that directory for both.
    let out = call_at(
        r,
        "pi",
        &args(&["update", "--extension", source, "--no-approve"]),
        env.ssh_agent.as_slice(),
        env.timeouts.long,
        &[0],
        Some(&env.home.join(".pi/agent")),
    )?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let result = stdout.lines().last().unwrap_or_default();
    if result.strip_prefix(source) == Some(" is already up to date") {
        return Ok(None);
    }
    let name = display_arg(source);
    if let Some(transition) = result
        .strip_prefix("  ")
        .and_then(|line| line.strip_prefix(source))
        .and_then(|tail| tail.strip_prefix(' '))
        && let Some((from, to)) = transition.split_once(" -> ")
        && [from, to]
            .iter()
            .all(|v| !v.is_empty() && !v.contains(char::is_whitespace))
    {
        return Ok(Some(format!("{name} {from} -> {to} upgraded")));
    }
    Err((
        format!(
            "pi update --extension {name}: pi did not confirm a package version or that it was current"
        ),
        false,
    ))
}

/// The mise shims, relative to HOME. The launcher runs pi's own Node when the installer put one in
/// `~/.local/share/pi-node`; otherwise its shebang finds `node` on PATH, and a Node that only mise
/// provides is a shim. `pi update` also runs `npm` from PATH.
const MISE_SHIMS: &str = ".local/share/mise/shims";

pub(super) fn update(mut d: Draft, env: &Env) -> Row {
    let r = match native_runner(Updater::Pi, env) {
        Ok(mut r) => {
            r.search_path.insert(1, env.home.join(MISE_SHIMS));
            r
        }
        Err(note) => {
            d.notes.push(note);
            return d.end(Status::Blocked);
        }
    };
    match version(&r, Updater::Pi, env) {
        Ok(v) => d.before = Some(v),
        Err(e) if e.1 => return d.stop(e),
        Err((note, _)) => {
            d.notes.push(note);
            return d.end(Status::Blocked);
        }
    }
    let mut failed = false;
    if let Err(e) = call(
        &r,
        "pi",
        &args(&["update", "--self", "--no-approve"]),
        &[],
        env.timeouts.long,
    ) {
        if e.1 {
            return d.stop(e);
        }
        d.notes.push(e.0);
        failed = true;
    }
    let list = match call(
        &r,
        "pi",
        &args(&["list", "--no-approve"]),
        &[],
        env.timeouts.short,
    ) {
        Ok(out) => out,
        Err(e) => return d.stop(e),
    };
    // Pi can exit zero with an empty listing when it cannot load the user settings.
    if String::from_utf8_lossy(&list.stderr)
        .lines()
        .any(|line| line.starts_with("Warning (package command, global settings):"))
    {
        return d.stop(("pi list: could not load user settings".into(), false));
    }
    let list = String::from_utf8_lossy(&list.stdout);
    let packages = match sources(&list) {
        Ok(packages) => packages,
        Err(e) => return d.stop(e),
    };
    let mut changed = false;
    for source in packages {
        match package(&r, env, source) {
            Ok(Some(note)) => {
                changed = true;
                d.notes.push(note);
            }
            Ok(None) => {}
            Err(e) if e.1 => return d.stop(e),
            Err((note, _)) => {
                d.notes.push(note);
                failed = true;
            }
        }
    }
    match version(&r, Updater::Pi, env) {
        Ok(v) => {
            changed |= d.before.as_ref() != Some(&v);
            d.after = Some(v);
        }
        Err(e) if e.1 => return d.stop(e),
        Err((note, _)) => {
            d.notes.push(format!(
                "the update ran, but the new version is unknown: {note}"
            ));
            return d.end(if failed {
                Status::Failed
            } else {
                Status::Pending
            });
        }
    }
    d.end(if failed {
        Status::Failed
    } else if changed {
        Status::Updated
    } else {
        Status::Current
    })
}
