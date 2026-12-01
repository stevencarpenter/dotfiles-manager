//! Git through the runner and the checkouts it reads: the fixed settings every git call
//! carries, the checkout configuration rule, the sync lock of the bound checkout, and the
//! checkouts the tracked-file guard watches (docs/sync.md).

use crate::read_fs::read_regular_bounded;
use crate::{Ctx, usage};
use dfm_engine::{End, ProcRequest, Runner, Sys};
use dfm_model::display::visible;
use dfm_model::lock::{Lock, MAX_BYTES as LOCK_MAX_BYTES};
use dfm_model::{Code, Refusal};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) const LOCK_FILE: &str = "dotfiles-manager.lock";

/// The default bound of one external process. A fetch gets the whole bound.
const FETCH_TIMEOUT: Duration = Duration::from_secs(600);

/// A git command that touches no network.
const LOCAL_TIMEOUT: Duration = Duration::from_secs(60);

const MAX_STDOUT: usize = 16 << 20;

/// Settings every git call carries (docs/sync.md): no hooks, no fsmonitor, objects checked on
/// fetch, no replacement refs, no line-ending rewrite, and no HTTP redirect: a redirect would
/// send the request to a host the grant never named, so the fetch fails instead. The same pin
/// drops every `objects/info/http-alternates` and `objects/info/alternates` entry of a dumb-HTTP
/// server (git's `is_alternate_allowed`, http-walker.c, admits one only under
/// `followRedirects=true`), so a server without smart HTTP cannot send the fetch elsewhere.
pub(crate) const GIT_SETTINGS: [&str; 14] = [
    "-c",
    "http.followRedirects=false",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "transfer.fsckObjects=true",
    "-c",
    "core.useReplaceRefs=false",
    "-c",
    "core.autocrlf=false",
    "-c",
    "core.eol=lf",
];

pub(crate) const REMOTE_PROTOCOLS: &str = if cfg!(feature = "test-isolation") {
    "https:ssh:file"
} else {
    "https:ssh"
};

pub(crate) fn path_str(p: &Path) -> Result<&str, Refusal> {
    p.to_str().ok_or_else(|| {
        usage(format!(
            "{} is not a UTF-8 path; sync passes paths to git as text",
            p.display()
        ))
    })
}

/// Git through the runner: a fixed search path, a manager-owned empty HOME, and the fetch
/// environment of docs/sync.md. `remote` allows `https` and `ssh` (and `file` in the isolated
/// build, for the tests' local remotes); `local` allows only the `file` transport, which the
/// fetches between the staging checkout and the user's checkout use.
pub(crate) struct Git {
    runner: Runner,
    remote: Vec<(String, String)>,
    local: Vec<(String, String)>,
}

impl Git {
    pub(crate) fn new(ctx: &Ctx, sys: &Sys) -> Git {
        let mut runner = ctx.runner(sys);
        // A manager-owned empty directory as HOME. `ssh` still reads `~/.ssh` through the
        // password database (docs/sync.md, "Known limits").
        runner.home = ctx.platform.cache_dir().join("sync-home");
        let env = |protocols: &str| {
            [
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_SYSTEM", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_TERMINAL_PROMPT", "0"),
                ("GIT_NO_REPLACE_OBJECTS", "1"),
                ("GIT_ALLOW_PROTOCOL", protocols),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
        };
        Git {
            runner,
            remote: env(REMOTE_PROTOCOLS),
            local: env("file"),
        }
    }

    pub(crate) fn output(
        &self,
        local: bool,
        args: &[&str],
    ) -> Result<dfm_engine::ProcOutput, Refusal> {
        let argv: Vec<String> = GIT_SETTINGS
            .iter()
            .chain(args.iter())
            .map(|s| s.to_string())
            .collect();
        let (env, timeout) = if local {
            (&self.local, LOCAL_TIMEOUT)
        } else {
            (&self.remote, FETCH_TIMEOUT)
        };
        // Git gets its checkout through -C or an explicit path. A local query needs no scratch directory.
        self.runner.run_in(
            &ProcRequest {
                program: "git",
                args: &argv,
                env,
                stdin: None,
                timeout,
                max_stdout: MAX_STDOUT,
            },
            Path::new("/"),
        )
    }

    /// Runs git and returns its trimmed standard output, or a refusal with `code` that names
    /// `what` and the first line git wrote to standard error (bounded, made visible).
    pub(crate) fn run(
        &self,
        local: bool,
        code: Code,
        what: &str,
        args: &[&str],
    ) -> Result<String, Refusal> {
        let out = self.output(local, args)?;
        if out.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string());
        }
        let why = match out.end {
            End::Exited(n) => format!("git exit {n}"),
            End::Signaled => "git was killed".into(),
            End::TimedOut => "git timed out".into(),
            End::Stopped(r) => return Err(r),
        };
        // The first lines git wrote (bounded by the runner), without its hint lines when
        // anything else was said: a refused merge names the files on the lines after the first.
        let text = String::from_utf8_lossy(&out.stderr);
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        let said: Vec<&str> = match lines.iter().any(|l| !l.starts_with("hint:")) {
            true => lines
                .into_iter()
                .filter(|l| !l.starts_with("hint:"))
                .collect(),
            false => lines,
        };
        let said: String = said
            .iter()
            .take(4)
            .map(|l| l.chars().take(200).collect::<String>())
            .collect::<Vec<_>>()
            .join(" | ");
        Err(Refusal::new(
            code,
            format!("{what}: {why}: {}", visible(&said)),
        ))
    }
}

/// Reads the lock at `root`. The isolated build accepts `file` origins for the tests' local
/// remotes. A `tree` digest is accepted by the parser and not compared by this build, so a lock
/// that carries one is refused rather than half-checked.
/// Whether `root` has no sync lock: no lock file, or a valid one without `[[sources]]`. Any
/// other lock that [`read_lock`] refuses keeps its refusal.
pub(crate) fn no_sync_sources(root: &Path) -> bool {
    match fs::symlink_metadata(root.join(LOCK_FILE)) {
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        Ok(m) => {
            m.is_file()
                && m.len() <= LOCK_MAX_BYTES as u64
                && fs::read(root.join(LOCK_FILE))
                    .ok()
                    .and_then(|b| Lock::parse(&b, cfg!(feature = "test-isolation")).ok())
                    .is_some_and(|l| l.root().is_none())
        }
    }
}

pub(crate) fn read_lock(root: &Path) -> Result<Lock, Refusal> {
    let bytes = read_regular_bounded(
        &root.join(LOCK_FILE),
        LOCK_MAX_BYTES as u64,
        |e| Refusal::new(Code::ManifestInvalid, format!("{LOCK_FILE}: {}", e.kind())),
        || {
            Refusal::new(
                Code::ManifestInvalid,
                format!("{LOCK_FILE} is not a regular file"),
            )
        },
    )?;
    let lock = Lock::parse(&bytes, cfg!(feature = "test-isolation"))?;
    if lock.root().is_none() {
        return Err(Refusal::new(
            Code::ManifestInvalid,
            format!(
                "{LOCK_FILE} declares no [[sources]]; sync has nothing to fetch. Fix: declare the root checkout (path = \".\") with its origin and ref"
            ),
        ));
    }
    // shortcut: the lock's tree digest is not recomputed from the staged checkout; compare it
    // against a clean export of the pinned commit once update writes locks.
    if let Some(s) = std::iter::once(lock.root())
        .flatten()
        .chain(lock.nested())
        .find(|s| s.tree.is_some())
    {
        return Err(Refusal::new(
            Code::ManifestInvalid,
            format!(
                "{LOCK_FILE}: [[sources]] {} carries a tree digest, which this build does not check; remove the field",
                s.id
            ),
        ));
    }
    Ok(lock)
}

/// A configuration key a checkout may carry (docs/sync.md, "Checkout configuration"): what
/// `git init` and `git clone` write, plus the identity keys. Every fetch names its URL on the
/// command line, and git matches that argument against the configured remote nicknames before
/// it treats it as a URL (`[remote "https://host/x"] url = elsewhere` redirects a fetch of
/// `https://host/x`; a nickname beginning with `/` is the one shape git refuses). So a remote
/// section is allowed only under a plain nickname, with no `/` and no `:`, which no canonical
/// origin (`scheme://`) and no staging path (`/...`) can equal. `branch.*` reaches no fetch,
/// fast-forward or detached checkout.
fn config_key_allowed(key: &str) -> bool {
    const PLAIN: [&str; 13] = [
        "core.repositoryformatversion",
        "core.filemode",
        "core.bare",
        "core.logallrefupdates",
        "core.ignorecase",
        "core.precomposeunicode",
        // `git init` writes it on some file systems; it only picks a link or a plain file.
        "core.symlinks",
        "user.name",
        "user.email",
        // Notes rewriting runs on `commit --amend` and `rebase` only, never on a fetch or a pull.
        "notes.rewritemode",
        "notes.rewriteref",
        "notes.rewrite.amend",
        "notes.rewrite.rebase",
    ];
    if PLAIN.contains(&key) {
        return true;
    }
    let Some((section, rest)) = key.split_once('.') else {
        return false;
    };
    // The namespace of a tool that writes into .git/config; git itself reads no key there.
    if section == "worktrunk" {
        return true;
    }
    let Some((nick, name)) = rest.rsplit_once('.') else {
        return false;
    };
    let plain_nick = !nick.contains('/') && !nick.contains(':');
    // Not branch.<name>.mergeOptions or .rebase: mergeOptions reaches `merge`.
    match (section, name) {
        ("remote", "url" | "fetch" | "pushurl") => plain_nick,
        ("branch", "remote" | "merge" | "vscode-merge-base") => true,
        _ => false,
    }
}

/// The first key of a `git config --list --show-origin -z` listing outside
/// [`config_key_allowed`], with its subsection elided, or `None`. The command-line pins are
/// skipped. A value is never returned: it may hold a credential.
pub(crate) fn refused_config_key(listing: &str) -> Option<String> {
    // `-z`: `<origin>\0<key>\n<value>\0` per entry; a `-c` pin's origin is `command line:`.
    let mut fields = listing.split('\0');
    while let (Some(origin), Some(entry)) = (fields.next(), fields.next()) {
        let key = entry.split('\n').next().unwrap_or(entry);
        if origin == "command line:" || config_key_allowed(key) {
            continue;
        }
        // A subsection can hold a credential too (`url.https://user:token@host/.insteadOf`).
        return Some(match (key.split_once('.'), key.rsplit_once('.')) {
            (Some((section, rest)), Some((_, name))) if rest.contains('.') => {
                format!("{section}.*.{name}")
            }
            _ => key.to_string(),
        });
    }
    None
}

/// Whether the git of the source checkout at `root` ignores `rel`
/// (`git check-ignore -q -- <rel>`, exit 0). Any other answer is not ignored.
pub(crate) fn git_ignores(git: &Git, root: &Path, rel: &Path) -> bool {
    let (Some(root), Some(rel)) = (root.to_str(), rel.to_str()) else {
        return false;
    };
    git.output(true, &["-C", root, "check-ignore", "-q", "--", rel])
        .is_ok_and(|o| o.success())
}

/// Whether a checkout at `path` would overlap a source checkout in `sources`: at or above one,
/// or inside one whose git does not ignore it (`ignored(root, rel)`, with the canonical root).
/// Paths are compared through links ([`real_path`]). The `checkouts` step and the
/// `git-checkout/v1` plan share this rule (docs/upgrade.md).
pub(crate) fn overlaps_source(
    path: &Path,
    sources: &[PathBuf],
    ignored: &dyn Fn(&Path, &Path) -> bool,
) -> bool {
    let real = real_path(path);
    sources.iter().any(|s| {
        let root = real_path(s);
        root.starts_with(&real)
            || real
                .strip_prefix(&root)
                .is_ok_and(|rel| !ignored(&root, rel))
    })
}

/// `p` through links: the nearest ancestor that exists, canonicalized, joined with the
/// components below it that do not exist yet. A link above a path not yet cloned still counts.
fn real_path(p: &Path) -> PathBuf {
    p.ancestors()
        .find_map(|a| {
            let rest = p.strip_prefix(a).ok()?;
            fs::canonicalize(a).ok().map(|c| c.join(rest))
        })
        .unwrap_or_else(|| p.to_path_buf())
}

/// The nested source paths of the lock at `root`, relative to it, for
/// [`dfm_model::resolve::owner_declared`]. A checkout without a sync lock has none. `None` is a
/// lock that cannot be read: then no declaration counts as the owner's.
pub(crate) fn nested_paths(root: &Path) -> Option<Vec<String>> {
    if no_sync_sources(root) {
        return Some(Vec::new());
    }
    let lock = read_lock(root).ok()?;
    Some(lock.nested().iter().map(|s| s.path.clone()).collect())
}

/// The checkouts the tracked-file guard watches (DFM-25, G5): the bound checkout and each nested
/// source checkout that the published lock declares and that exists.
pub(crate) fn guarded_checkouts(root: &Path) -> Result<Vec<PathBuf>, Refusal> {
    let lock = read_lock(root)?;
    let nested = lock.nested().iter().map(|s| root.join(&s.path));
    Ok(std::iter::once(root.to_path_buf())
        .chain(nested.filter(|d| d.join(".git").exists()))
        .collect())
}

/// The tracked changes of each checkout: for each path that `git status --porcelain=v1 -z`
/// lists (untracked files left out), its `XY` code and what it holds now: `file <hash>` (`git
/// hash-object --no-filters`), `link <target>`, `missing` or `other`. The content is part of
/// the snapshot because an updater that rewrites an already modified file leaves its status
/// line as it was. `--no-optional-locks` keeps the index as it is.
pub(crate) fn tracked_status(
    git: &Git,
    dirs: &[PathBuf],
) -> Result<BTreeMap<String, (String, String)>, Refusal> {
    let mut seen = BTreeMap::new();
    for dir in dirs {
        let d = path_str(dir)?;
        let a = [
            "-C",
            d,
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=no",
        ];
        let out = git.run(true, Code::IoFailed, "git status", &a)?;
        let mut entries = Vec::new();
        let mut fields = out.split('\0');
        while let Some(entry) = fields.next() {
            let Some((xy, path)) = entry.split_at_checked(3) else {
                continue;
            };
            // A rename or a copy carries its old path in the next field.
            if xy.starts_with(['R', 'C']) {
                fields.next();
            }
            entries.push((path.to_string(), xy[..2].to_string()));
        }
        let mut kinds: Vec<String> = Vec::with_capacity(entries.len());
        let mut files = Vec::new();
        for (path, _) in &entries {
            kinds.push(match fs::symlink_metadata(dir.join(path)) {
                Ok(m) if m.file_type().is_symlink() => match fs::read_link(dir.join(path)) {
                    Ok(t) => format!("link {}", t.display()),
                    Err(e) => format!("link unreadable ({})", e.kind()),
                },
                Ok(m) if m.is_file() => {
                    files.push(path.as_str());
                    String::new()
                }
                Ok(_) => "other".into(),
                Err(_) => "missing".into(),
            });
        }
        if !files.is_empty() {
            let mut a = vec!["-C", d, "hash-object", "--no-filters", "--"];
            a.extend(&files);
            let out = git.run(true, Code::IoFailed, "git hash-object", &a)?;
            let mut hashes = out.lines();
            for k in kinds.iter_mut().filter(|k| k.is_empty()) {
                *k = format!("file {}", hashes.next().unwrap_or_default());
            }
        }
        for ((path, xy), kind) in entries.into_iter().zip(kinds) {
            seen.insert(dir.join(path).display().to_string(), (xy, kind));
        }
    }
    Ok(seen)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No lock has no nested source; a lock that cannot be read gives `None`, so nothing counts
    /// as the bound checkout's; a valid lock gives its nested paths.
    #[test]
    fn nested_paths_fail_closed_on_an_unreadable_lock() {
        let root = std::env::temp_dir().join(format!("dfm-sync-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let none = nested_paths(&root);
        fs::write(root.join(LOCK_FILE), "schema = [").unwrap();
        let bad = nested_paths(&root);
        fs::write(
            root.join(LOCK_FILE),
            format!(
                "[[sources]]\nid = \"r\"\nkind = \"git\"\norigin = \"https://github.com/o/d\"\nref = \"refs/heads/main\"\n\n[[sources]]\nid = \"e\"\nkind = \"git\"\norigin = \"https://github.com/o/e\"\nref = \"refs/heads/main\"\ncommit = \"{}\"\npath = \"base/ext\"\n",
                "a".repeat(40)
            ),
        )
        .unwrap();
        let good = nested_paths(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(none, Some(Vec::new()));
        assert_eq!(bad, None);
        assert_eq!(good, Some(vec!["base/ext".to_string()]));
    }

    #[test]
    fn redirects_and_http_alternates_stay_disabled() {
        // Any value but `true` also disables the dumb-HTTP alternates (is_alternate_allowed).
        let follow: Vec<&&str> = GIT_SETTINGS
            .iter()
            .filter(|s| s.starts_with("http.followRedirects="))
            .collect();
        assert_eq!(follow, [&"http.followRedirects=false"]);
    }
}
