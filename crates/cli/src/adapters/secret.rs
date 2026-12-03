//! The `op-template/v1` secret adapter (docs/secrets.md): a 1Password CLI template rendered
//! with `op inject` on explicit request (`secrets`), never during `plan` or `apply`.
//!
//! Plan time reads the destination (read-only, in memory) and reports a verdict and nothing
//! else. Apply time checks the session with `op whoami` before any mutation, then renders the
//! template through standard input and gets the bytes on standard output. The bytes reach the
//! destination file and nowhere else. The provider's standard error is never printed or
//! persisted: it could repeat a reference or a value.

use dfm_engine::{Dir, End, Live, ProcRequest, Runner, Store, Sys};
use dfm_model::merge::salted;
use dfm_model::plan::{MAX_HASHED_BYTES, Plan, Scope, SecretVerdict, Status};
use dfm_model::resolve::{Resolved, Value};
use dfm_model::{Code, Refusal};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

pub const ADAPTER: &str = dfm_model::plan::SECRET_ADAPTER;
/// `op whoami` answers from the local session; this is generous.
const WHOAMI_TIMEOUT: Duration = Duration::from_secs(30);
/// `op signin` can wait for the owner to approve the 1Password app's prompt.
const SIGNIN_TIMEOUT: Duration = Duration::from_secs(60);
/// The accounts this process already ran `op signin` for. `sync` checks the session in its
/// review, under the writer lock and after publication: only the first check that finds no
/// session asks the app, which can be a check under the lock. A run shows at most one prompt per
/// account, and a review that found no session is not reversed by a later prompt.
static SIGNIN_ASKED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
/// `op inject` resolves each reference against the vault.
const INJECT_TIMEOUT: Duration = Duration::from_secs(120);
/// A rendered secret file is bounded like any published file.
const MAX_RENDERED: usize = 16 << 20;
/// The caller's variables that reach `op`: a session or service-account token that is already
/// available, and the Connect settings. Nothing else of the environment does.
const OP_ENV_PREFIXES: [&str; 3] = ["OP_SESSION_", "OP_SERVICE_ACCOUNT_TOKEN", "OP_CONNECT_"];

/// The account a resource names, checked as a parameter:
/// letters, digits, `.`, `_`, `-` and `@`, not starting with `-`, at most 128 characters.
fn account(value: &Value) -> Result<String, Refusal> {
    let a = value
        .get("account")
        .and_then(Value::as_str)
        .ok_or_else(|| Refusal::new(Code::ManifestInvalid, "op-template/v1 needs account"))?;
    let ok = !a.is_empty()
        && a.len() <= 128
        && !a.starts_with('-')
        && a.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'));
    if !ok {
        return Err(Refusal::new(
            Code::ManifestInvalid,
            "op-template/v1 account must be letters, digits, '.', '_', '-' or '@', not start with '-', and be at most 128 characters",
        ));
    }
    Ok(a.to_string())
}

fn request<'a>(
    args: &'a [String],
    env: &'a [(String, String)],
    stdin: Option<&'a [u8]>,
    timeout: Duration,
) -> ProcRequest<'a> {
    ProcRequest {
        program: "op",
        args,
        env,
        stdin,
        timeout,
        max_stdout: MAX_RENDERED,
    }
}

/// Whether `op` has a session for `account`: `op whoami --account <account>` exits 0. Nothing
/// else is read from it. A failure is `E_CREDENTIAL_UNAVAILABLE` (exit 3, before mutation).
pub fn credential(runner: &Runner, account: &str) -> Result<(), Refusal> {
    match whoami(runner, account)? {
        None => Ok(()),
        Some(why) => Err(no_session(account, &why)),
    }
}

/// Whether `op` has a session for `account`: `None` with a session, `Some(why)` without.
///
/// With the 1Password app integration, the app authorizes each session on its own, and
/// `op whoami` does not ask it: in a new terminal it exits 1 although the app is unlocked. So a
/// failed `op whoami` is followed by one `op signin --account <account>`, which asks the app
/// (the app may show its prompt) and authorizes the later `op` calls of this session, then by
/// `op whoami` again, whose answer decides. A failed or unanswered `op signin` is no session.
/// `op signin` runs at most once per account in one process ([`SIGNIN_ASKED`]). It runs in the
/// manager's session: the app authorizes the session, so a child in a new session would not
/// authorize the later calls.
/// Without the integration, `op signin` may print a session token: its output is dropped
/// unread, and only an `OP_SESSION_` variable the caller already has gives a session.
fn whoami(runner: &Runner, account: &str) -> Result<Option<String>, Refusal> {
    let Some(first) = ask_whoami(runner, account)? else {
        return Ok(None);
    };
    let first_ask = SIGNIN_ASKED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(account.to_string());
    if !first_ask {
        return Ok(Some(first));
    }
    let args = ["signin".to_string(), "--account".into(), account.into()];
    let env = dfm_engine::proc::passthrough(&OP_ENV_PREFIXES);
    let out = runner.probe(&request(&args, &env, None, SIGNIN_TIMEOUT))?;
    let signin = match out.end {
        End::Exited(0) => {
            return Ok(ask_whoami(runner, account)?
                .map(|again| format!("{first}; op signin exited 0; {again}")));
        }
        End::Exited(c) => format!("op signin exited {c}"),
        End::TimedOut => format!("op signin did not answer within {SIGNIN_TIMEOUT:?}"),
        End::Signaled => "op signin was ended by a signal".to_string(),
        End::Stopped(r) => return Err(r),
    };
    Ok(Some(format!("{first}; {signin}")))
}

/// `op whoami --account <account>`: `None` with a session, `Some(why)` when `op` answered that
/// it has none (a nonzero exit). A timeout or a signal is `E_CREDENTIAL_UNAVAILABLE` here: it
/// says nothing about the session. A runner refusal (op not found, failed its checks) keeps
/// its own code.
fn ask_whoami(runner: &Runner, account: &str) -> Result<Option<String>, Refusal> {
    let args = ["whoami".to_string(), "--account".into(), account.into()];
    let env = dfm_engine::proc::passthrough(&OP_ENV_PREFIXES);
    let out = runner.probe(&request(&args, &env, None, WHOAMI_TIMEOUT))?;
    if out.success() {
        return Ok(None);
    }
    match out.end {
        End::Exited(c) => Ok(Some(format!("op whoami exited {c}"))),
        End::TimedOut => Err(no_session(account, "op whoami did not answer in time")),
        End::Signaled => Err(no_session(account, "op whoami was ended by a signal")),
        End::Stopped(r) => Err(r),
    }
}

fn no_session(account: &str, why: &str) -> Refusal {
    Refusal::new(
        Code::CredentialUnavailable,
        format!(
            "no 1Password session for account {account} ({why}); nothing was changed. Fix: run `op signin --account {account}` (or unlock the 1Password app), then run secrets again"
        ),
    )
}

/// The credential gate for a secrets plan: every planned secret's account must have a session.
/// Accounts are checked once each, in order. Nothing is rendered here.
pub fn credentials(plan: &Plan, resolved: &Resolved, runner: &Runner) -> Result<(), Refusal> {
    let mut seen = BTreeSet::new();
    for op in plan
        .operations
        .iter()
        .filter(|o| o.status == Status::Planned && o.adapter == ADAPTER)
    {
        let Some(r) = resolved.resources.get(&op.resource) else {
            continue;
        };
        let a = account(&r.value)?;
        if seen.insert(a.clone()) {
            credential(runner, &a)?;
        }
    }
    Ok(())
}

/// The accounts of the planned secrets that `op` says have no session, once each in order,
/// with what `op whoami` answered. `sync` skips its secrets scope for them (docs/sync.md); any
/// other failure of the check is an error, as for `secrets`.
pub fn missing_sessions(
    plan: &Plan,
    resolved: &Resolved,
    runner: &Runner,
) -> Result<Vec<(String, String)>, Refusal> {
    let (mut seen, mut missing) = (BTreeSet::new(), Vec::new());
    for op in plan
        .operations
        .iter()
        .filter(|o| o.status == Status::Planned && o.adapter == ADAPTER)
    {
        let Some(r) = resolved.resources.get(&op.resource) else {
            continue;
        };
        let a = account(&r.value)?;
        if seen.insert(a.clone())
            && let Some(why) = whoami(runner, &a)?
        {
            missing.push((a, why));
        }
    }
    Ok(missing)
}

/// Renders `template` for `account`: `op inject --account <account>` with the template on
/// standard input. The output bytes are returned to the caller and nowhere else. A provider
/// that ran and failed is `E_RENDER_FAILED`; its standard error is not repeated.
pub fn render(runner: &Runner, value: &Value, template: &[u8]) -> Result<Vec<u8>, Refusal> {
    let account = account(value)?;
    let args = ["inject".to_string(), "--account".into(), account.clone()];
    let env = dfm_engine::proc::passthrough(&OP_ENV_PREFIXES);
    let out = runner.run(&request(&args, &env, Some(template), INJECT_TIMEOUT))?;
    match out.end {
        // A render from part of the template is not the template the plan approved.
        End::Exited(0) if !out.stdin_written => Err(Refusal::new(
            Code::RenderFailed,
            "op inject exited before it read the whole template; the previous file is kept",
        )),
        End::Exited(0) => Ok(out.stdout),
        End::Exited(c) => Err(Refusal::new(
            Code::RenderFailed,
            format!(
                "op inject exited {c} for account {account}; its {} bytes of standard error are withheld because they can repeat a reference or a value. Run `op inject --account {account}` on the template yourself to see them",
                out.stderr.len()
            ),
        )),
        End::TimedOut => Err(Refusal::new(
            Code::RenderFailed,
            format!("op inject did not finish within {INJECT_TIMEOUT:?}"),
        )),
        End::Signaled => Err(Refusal::new(
            Code::RenderFailed,
            "op inject was ended by a signal",
        )),
        End::Stopped(r) => Err(r),
    }
}

fn blocked(code: Code, detail: &str, correction: &str) -> SecretVerdict {
    SecretVerdict::Blocked {
        code,
        detail: detail.into(),
        correction: correction.into(),
    }
}

/// The verdict on each selected secret resource's destination, by resource id: the destination
/// is read (in memory, never hashed unsalted) and compared with the salted hash the ledger
/// records for this resource. Absent, or equal: `Owned`. Present with no entry of this resource
/// or a different hash: `Unowned` (a takeover that needs `--allow-adopt`). Another resource's
/// entry is the planner's conflict, decided before this verdict is read.
pub fn secret_facts(
    resolved: &Resolved,
    store: &Store,
    sys: &Sys,
    home: &Dir,
    home_path: &Path,
) -> BTreeMap<String, SecretVerdict> {
    let mut out = BTreeMap::new();
    for r in resolved
        .resources
        .values()
        .filter(|r| Scope::Secrets.covers(r) && r.adapter == ADAPTER)
    {
        let [claim] = r.claims.as_slice() else {
            continue;
        };
        if let Err(e) = account(&r.value) {
            out.insert(
                r.id.clone(),
                blocked(
                    e.code,
                    &e.detail,
                    &format!("correct the resource value in {}", r.declared_in),
                ),
            );
            continue;
        }
        out.insert(
            r.id.clone(),
            verdict(&r.id, claim, store, sys, home, home_path),
        );
    }
    out
}

fn verdict(
    resource: &str,
    claim: &str,
    store: &Store,
    sys: &Sys,
    home: &Dir,
    home_path: &Path,
) -> SecretVerdict {
    let comps: Vec<&str> = claim.split('/').collect();
    let Some((name, parents)) = comps.split_last() else {
        return blocked(Code::TargetInvalid, "the target is empty", "name a file");
    };
    let live = match home.open_below_opt(sys, parents) {
        Ok(None) => Live::Missing,
        Ok(Some(dir)) => match dir.read_live(sys, name, MAX_HASHED_BYTES) {
            Ok(l) => l,
            Err(e) => return blocked(e.code, &e.detail, "make the path readable, then plan again"),
        },
        Err(e) => {
            return blocked(
                e.code,
                &e.detail,
                "make the parent a real directory of yours",
            );
        }
    };
    let bytes = match live {
        Live::Missing => return SecretVerdict::Owned,
        Live::Unusable(why) => {
            return blocked(
                Code::Conflict,
                &format!("{claim} {why}"),
                "replace it with a plain regular file of yours, or remove it",
            );
        }
        Live::TooBig => {
            return blocked(
                Code::LimitExceeded,
                &format!("{claim} exceeds 16 MiB"),
                "move the file aside",
            );
        }
        Live::File { mode, .. } if mode & 0o077 != 0 => {
            return blocked(
                Code::Conflict,
                &format!("{claim} is mode {mode:o}, open to group or others, and holds a secret"),
                "run chmod 600 on the file, then plan again",
            );
        }
        Live::File { bytes, .. } => bytes,
    };
    // The ledger entry of this resource for this path, compared as the planner and apply do:
    // case-folded (`Owned.path` is HOME-relative; the ledger spells the absolute path).
    let abs = home_path.join(claim).to_string_lossy().into_owned();
    let hash = match store.read_ledger_lenient() {
        Ok(l) => l
            .resources
            .iter()
            .filter(|x| x.resource == resource)
            .flat_map(|x| &x.owned_outputs)
            .find(|o| dfm_model::fold::eq(&o.path, &abs))
            .and_then(|o| o.coowned.as_ref().map(|c| c.managed_hash.clone())),
        Err(e) => return blocked(e.code, &e.detail, "repair the state store first"),
    };
    let Some(hash) = hash else {
        return SecretVerdict::Unowned;
    };
    match store.salt() {
        Ok(Some(salt)) if salted(&salt, &bytes) == hash => SecretVerdict::Owned,
        Ok(Some(_)) => SecretVerdict::Unowned,
        // A recorded hash with no salt cannot be checked: the store's own fix text applies.
        Ok(None) => blocked(
            Code::StateInvalid,
            "state/salt does not exist but the ledger records a salted hash for this secret",
            "restore state/salt from a copy, or delete the coowned object of this output in state/ledger.json and approve the takeover with --allow-adopt",
        ),
        Err(e) => blocked(e.code, &e.detail, "repair state/salt, then plan again"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_account_is_a_checked_parameter() {
        let v = |a: &str| {
            let mut t = dfm_model::resolve::Table::new();
            t.insert("account".into(), Value::String(a.into()));
            Value::Table(t)
        };
        assert_eq!(account(&v("my.1password.com")).unwrap(), "my.1password.com");
        assert!(account(&v("me@example.com")).is_ok());
        for bad in ["", "-x", "a b", "a;b", &"a".repeat(129)] {
            assert_eq!(
                account(&v(bad)).unwrap_err().code,
                Code::ManifestInvalid,
                "{bad:?}"
            );
        }
        assert!(account(&Value::Table(dfm_model::resolve::Table::new())).is_err());
    }
}
