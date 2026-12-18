//! `sync` through the isolated binary with temporary local git remotes (DFM-30, docs/sync.md).
//!
//! Every run passes `--home <temp dir>` and an empty environment. The remotes are bare
//! repositories in a temporary directory, reached as `file://` origins (the isolated build
//! accepts them). The user's checkout is a clone of the root remote. No network, no real
//! upstream.

mod common;

use common::providers::{FAKE_OP, native_tool};
use common::remote::{Remote, git, lock_for, put};
use common::{TempDir, code, text};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_dfm");

/// The module a nested source supplies, selected by the profile beside `extra`.
const WORK: &str = r#"schema = 1
id = "work"
platforms = ["macos", "linux"]
requires = []

[[resources]]
id = "profile"
kind = "link"
adapter = "fs-link/v1"
target = ".config/work/profile"
[resources.value]
source = "files/profile"
"#;

/// The bundle of a root that holds a nested checkout at `base/ext`: its `.git` is excluded.
const BUNDLE_WITH_EXT: &str = r#"schema = 1
id = "t-base"
core = "modules/core/module.toml"

[sources]
roots = ["base", "profiles"]
exclude = ["base/ext/.git"]

[modules]
extra = "modules/extra/module.toml"
work = "ext/modules/work/module.toml"
"#;

fn stderr(o: &Output) -> String {
    text(&o.stderr)
}

fn stdout(o: &Output) -> String {
    text(&o.stdout)
}

fn digest_of(o: &Output) -> String {
    stdout(o)
        .lines()
        .find_map(|l| l.strip_prefix("plan digest: ").map(str::to_string))
        .unwrap_or_else(|| panic!("no digest in\n{}\n{}", stdout(o), stderr(o)))
}

struct Fx {
    home: TempDir,
    work: TempDir,
    upstream: Remote,
    /// The user's checkout: a clone of `upstream`, the `--root` of every command.
    root: PathBuf,
}

impl Fx {
    /// A root remote with the link-only fixture, cloned, bound and with its origin granted.
    fn new() -> Fx {
        let fx = Fx::ungranted();
        let o = fx.run(&[
            "sync",
            "--root",
            fx.root_arg(),
            "--trust-origin",
            &fx.origin(),
        ]);
        assert_eq!(code(&o), 3, "{}", stderr(&o));
        assert!(stderr(&o).contains("E_APPROVAL_REQUIRED"), "{}", stderr(&o));
        fx
    }

    /// As [`Fx::new`] without the grant.
    fn ungranted() -> Fx {
        let home = TempDir::new("sync-home");
        let work = TempDir::new("sync-work");
        let upstream = Remote::new(work.path(), "upstream");
        let seed = &upstream.seed;
        put(seed, "base/bundle.toml", common::BUNDLE);
        put(seed, "base/modules/core/module.toml", common::CORE);
        put(seed, "base/modules/extra/module.toml", common::EXTRA);
        for (m, f, c) in [
            ("core", "gitconfig", "[user]\n"),
            ("core", "ssh_config", "Host *\n"),
            ("extra", "tmux.conf", "set -g mouse on\n"),
            ("extra", "zshrc", "export A=1\n"),
        ] {
            put(seed, &format!("base/modules/{m}/files/{f}"), c);
        }
        put(seed, "profiles/t-01.toml", common::PROFILE);
        put(
            seed,
            "dotfiles-manager.lock",
            &lock_for(&[(&upstream.origin(), None, ".")]),
        );
        upstream.push("initial");
        let root = work.path().join("root");
        git(
            work.path(),
            &["clone", "-q", upstream.bare.to_str().unwrap(), "root"],
        );
        let fx = Fx {
            home,
            work,
            upstream,
            root,
        };
        let p = fx.root.join("profiles/t-01.toml");
        let o = fx.run(&[
            "bind",
            "--profile",
            p.to_str().unwrap(),
            "--machine-id",
            "m5-test",
        ]);
        assert_eq!(code(&o), 0, "{}", stderr(&o));
        fx
    }

    fn origin(&self) -> String {
        self.upstream.origin()
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .env_clear()
            .env("DFM_PROVIDER_PATH", "/usr/bin:/bin")
            .arg("--home")
            .arg(self.home.path())
            .args(args)
            .output()
            .unwrap()
    }

    fn root_arg(&self) -> &str {
        self.root.to_str().unwrap()
    }

    fn h(&self, rel: &str) -> PathBuf {
        self.home.path().join(rel)
    }

    fn preview(&self) -> Output {
        self.run(&["sync", "--root", self.root_arg(), "--preview", "--all"])
    }

    fn sync(&self, digest: &str) -> Output {
        self.run(&["sync", "--root", self.root_arg(), "--yes-plan", digest])
    }

    /// `sync` without a digest: the daily run (DFM-76).
    fn plain(&self, flags: &[&str]) -> Output {
        let mut a = vec!["sync", "--root", self.root_arg()];
        a.extend_from_slice(flags);
        self.run(&a)
    }

    /// Preview, then sync with the previewed digest. Returns the sync output.
    fn sync_approved(&self) -> Output {
        let p = self.preview();
        assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
        self.sync(&digest_of(&p))
    }

    fn head(&self) -> String {
        git(&self.root, &["rev-parse", "HEAD"])
    }

    fn staging(&self) -> PathBuf {
        self.h(".cache/dotfiles-manager/staging")
    }

    /// Staging directories left behind by a run. Every run removes its own.
    fn staging_leftovers(&self) -> Vec<String> {
        match fs::read_dir(self.staging()) {
            Ok(d) => d
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    fn receipts(&self) -> usize {
        fs::read_dir(self.h(".local/state/dotfiles-manager/state/receipts"))
            .map(|d| d.count())
            .unwrap_or(0)
    }

    /// Every receipt, oldest first.
    fn receipt_docs(&self) -> Vec<serde_json::Value> {
        let Ok(dir) = fs::read_dir(self.h(".local/state/dotfiles-manager/state/receipts")) else {
            return Vec::new();
        };
        let mut v: Vec<serde_json::Value> = dir
            .map(|e| e.unwrap())
            .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
            .filter_map(|e| match fs::read(e.path()) {
                Ok(b) => Some(serde_json::from_slice(&b).unwrap()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => panic!("{e}"),
            })
            .collect();
        v.sort_by_key(|r| r["started_at"].as_str().unwrap().to_string());
        v
    }

    fn grants(&self) -> String {
        fs::read_to_string(self.h(".local/state/dotfiles-manager/state/grants.json"))
            .unwrap_or_default()
    }

    fn journal(&self) -> String {
        fs::read_to_string(self.h(".local/state/dotfiles-manager/state/journal.jsonl"))
            .unwrap_or_default()
    }

    /// Adds a nested remote `ext` with the `work` module, pins it in the lock at its head, and
    /// makes the bundle exclude its `.git`. Returns the remote and the pinned commit.
    fn add_ext(&self) -> (Remote, String) {
        self.add_ext_with(true)
    }

    /// As `add_ext`, with a lock entry that carries the pin only when `pinned`. Without it the
    /// nested source tracks its ref. Returns the remote and its head.
    fn add_ext_with(&self, pinned: bool) -> (Remote, String) {
        let ext = Remote::new(self.work.path(), "ext");
        put(&ext.seed, "modules/work/module.toml", WORK);
        put(&ext.seed, "modules/work/files/profile", "work=1\n");
        let pin = ext.push("ext initial");
        let seed = &self.upstream.seed;
        put(seed, "base/bundle.toml", BUNDLE_WITH_EXT);
        put(
            seed,
            "profiles/t-01.toml",
            &common::PROFILE.replace("modules = [\"extra\"]", "modules = [\"extra\", \"work\"]"),
        );
        put(
            seed,
            "dotfiles-manager.lock",
            &lock_for(&[
                (&self.origin(), None, "."),
                (&ext.origin(), pinned.then_some(pin.as_str()), "base/ext"),
            ]),
        );
        self.upstream.push("add the ext source");
        (ext, pin)
    }

    fn trust(&self, origin: &str) {
        let o = self.run(&["sync", "--root", self.root_arg(), "--trust-origin", origin]);
        assert!(
            stdout(&o).contains(&format!("granted: {origin} grant-")),
            "{}\n{}",
            stdout(&o),
            stderr(&o)
        );
    }
}

#[test]
fn an_untrusted_origin_is_refused_before_any_fetch_and_a_grant_is_explicit() {
    let fx = Fx::ungranted();
    // The daily run without a digest refuses the same way and names the command to run.
    for o in [fx.preview(), fx.plain(&[])] {
        assert_eq!(code(&o), 3, "{}", stderr(&o));
        assert!(stderr(&o).contains("E_SOURCE_UNTRUSTED"), "{}", stderr(&o));
        assert!(stderr(&o).contains("nothing was fetched"), "{}", stderr(&o));
        assert!(
            stderr(&o).contains(&format!("run dfm sync --trust-origin '{}'", fx.origin())),
            "{}",
            stderr(&o)
        );
    }
    assert!(!fx.staging().exists(), "a staging directory was created");
    assert!(fx.grants().is_empty());
    // --preview cannot grant, and --yes-plan cannot grant.
    let o = fx.run(&[
        "sync",
        "--root",
        fx.root_arg(),
        "--preview",
        "--trust-origin",
        &fx.origin(),
    ]);
    assert_eq!(code(&o), 2, "{}", stderr(&o));
    let o = fx.run(&[
        "sync",
        "--root",
        fx.root_arg(),
        "--yes-plan",
        &"0".repeat(64),
    ]);
    assert_eq!(code(&o), 3, "{}", stderr(&o));
    assert!(stderr(&o).contains("E_SOURCE_UNTRUSTED"), "{}", stderr(&o));
    let o = fx.run(&[
        "sync",
        "--root",
        fx.root_arg(),
        "--yes-plan",
        &"0".repeat(64),
        "--trust-origin",
        &fx.origin(),
    ]);
    assert_eq!(code(&o), 2, "{}", stderr(&o));
    assert!(fx.grants().is_empty());
    // An origin that is not canonical cannot be granted.
    let o = fx.run(&[
        "sync",
        "--root",
        fx.root_arg(),
        "--trust-origin",
        "https://Example.invalid/other/repo.git",
    ]);
    assert_eq!(code(&o), 3, "{}", stderr(&o));
    assert!(stderr(&o).contains("not canonical"), "{}", stderr(&o));
    assert!(fx.grants().is_empty());
    // The explicit grant is written under the lock and journaled (intent, then done), then the
    // fetch and the plan happen.
    fx.trust(&fx.origin());
    assert!(fx.grants().contains(&fx.origin()), "{}", fx.grants());
    let j = fx.journal();
    assert_eq!(j.matches("\"op\":\"grant-origin\"").count(), 2, "{j}");
    assert!(
        j.contains("\"phase\":\"intent\"") && j.contains("\"phase\":\"done\""),
        "{j}"
    );
    assert!(j.contains(&fx.origin()), "{j}");
    // Granting again writes nothing more.
    let o = fx.run(&[
        "sync",
        "--root",
        fx.root_arg(),
        "--trust-origin",
        &fx.origin(),
    ]);
    assert!(stdout(&o).contains("(already)"), "{}", stdout(&o));
    assert_eq!(fx.journal(), j);
    let o = fx.preview();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(
        stdout(&o).contains(&format!(
            "source: src0 {} refs/heads/main current at",
            fx.origin()
        )),
        "{}",
        stdout(&o)
    );
    assert!(
        fx.staging_leftovers().is_empty(),
        "{:?}",
        fx.staging_leftovers()
    );
}

/// DFM-25 (C04): `--trust-origin` takes an `npm:` identity with the rules of an origin grant.
#[test]
fn trust_origin_grants_an_npm_package_and_stops_for_review() {
    let fx = Fx::new();
    let o = fx.plain(&["--trust-origin", "npm:skills"]);
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_APPROVAL_REQUIRED"), "{}", stderr(&o));
    assert!(
        stdout(&o).contains("granted: npm:skills grant-"),
        "{}",
        stdout(&o)
    );
    let g: serde_json::Value = serde_json::from_str(&fx.grants()).unwrap();
    assert_eq!(g["packages"][0]["package"], "npm:skills", "{g}");
    assert_eq!(g["origins"][0]["origin"], fx.origin().as_str(), "{g}");
    let j = fx.journal();
    assert!(
        j.contains(r#""op":"grant-origin""#) && j.contains(r#""resource":"npm:skills""#),
        "{j}"
    );
    // A name that is not an npm package on the default registry is refused and not written.
    for bad in ["npm:Skills", "npm:skills@1.2.0", "npm:"] {
        let o = fx.plain(&["--trust-origin", bad]);
        assert_eq!(code(&o), 3, "{bad}: {}", stderr(&o));
        assert!(stderr(&o).contains("E_SOURCE_UNTRUSTED"), "{}", stderr(&o));
    }
    assert_eq!(fx.grants().matches("npm:").count(), 1, "{}", fx.grants());
}

#[test]
fn sync_without_root_uses_the_checkout_bind_recorded() {
    // Fx binds without --root, so the binding records the clone, which holds .git.
    let fx = Fx::new();
    let p = fx.run(&["sync", "--preview"]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    assert_eq!(digest_of(&p), digest_of(&fx.preview()));
    let o = fx.run(&["sync", "--yes-plan", &digest_of(&p)]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stdout(&o).contains("result: ok"), "{}", stdout(&o));
    assert!(fx.h(".zshrc").is_symlink());
}

#[test]
fn already_linked_sources_apply_once_and_a_repeat_sync_is_a_no_op() {
    let fx = Fx::new();
    let head = fx.upstream.head();
    assert_eq!(fx.head(), head);
    let o = fx.sync_approved();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("published: src0 current at"), "{s}");
    assert!(s.contains("result: ok"), "{s}");
    assert!(fx.h(".zshrc").is_symlink());
    assert!(fx.h(".config/git/config").is_symlink());
    assert_eq!(fx.head(), head, "the checkout moved");
    assert_eq!(fx.receipts(), 1);
    // Nothing new upstream, nothing new in HOME: the second run changes nothing.
    let o = fx.sync_approved();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(
        stdout(&o).contains("published: src0 current at"),
        "{}",
        stdout(&o)
    );
    assert_eq!(fx.receipts(), 1, "a no-op sync wrote a receipt");
    assert_eq!(fx.head(), head);
    assert!(
        fx.staging_leftovers().is_empty(),
        "{:?}",
        fx.staging_leftovers()
    );
}

#[test]
fn a_sync_that_changes_nothing_needs_no_approval() {
    let fx = Fx::new();
    let o = fx.sync_approved();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    // Sources current and every operation current: no digest is asked for.
    let o = fx.run(&["sync", "--root", fx.root_arg()]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("summary: current=4; nothing to change"), "{s}");
    // The default view counts the current rows instead of listing them (DFM-88).
    assert!(!s.lines().any(|l| l.starts_with("  current ")), "{s}");
    assert!(
        s.contains("hidden: 4 current or out-of-scope operation(s); --all lists them"),
        "{s}"
    );
    assert!(s.contains("nothing to change: no approval needed"), "{s}");
    assert!(s.ends_with("result: ok\n"), "{s}");
    assert_eq!(fx.receipts(), 1, "a no-op sync wrote a receipt");
    // A source-only change records the same unattended approval as a run that changes HOME.
    let seed = &fx.upstream.seed;
    put(seed, "README.md", "notes\n");
    let head = fx.upstream.push("docs only");
    let o = fx.plain(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(!s.contains("no approval needed"), "{s}");
    in_order(&s, &["published: src0 ", "  config: current", "result: ok"]);
    assert_eq!(fx.head(), head);
    let records = fx.receipt_docs();
    assert_eq!(records.len(), 2);
    assert_eq!(records[1]["approval"]["kind"], "unattended");
    assert_eq!(records[1]["plan_digest"], digest_of(&o));
}

#[test]
fn an_advanced_upstream_branch_fast_forwards_the_checkout_and_applies_it() {
    let fx = Fx::new();
    let old = fx.head();
    let o = fx.sync_approved();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    // Local work that the update does not touch: a dirty tracked file and an untracked file.
    fs::write(
        fx.root.join("base/modules/core/files/ssh_config"),
        "Host me\n",
    )
    .unwrap();
    fs::write(fx.root.join("notes.txt"), "mine\n").unwrap();
    // Upstream adds a resource and changes a file.
    let seed = &fx.upstream.seed;
    put(
        seed,
        "base/modules/extra/module.toml",
        &format!(
            "{}\n[[resources]]\nid = \"alacritty\"\nkind = \"link\"\nadapter = \"fs-link/v1\"\ntarget = \".config/alacritty/alacritty.toml\"\n[resources.value]\nsource = \"files/alacritty.toml\"\n",
            common::EXTRA
        ),
    );
    put(seed, "base/modules/extra/files/alacritty.toml", "[font]\n");
    put(seed, "base/modules/extra/files/zshrc", "export A=2\n");
    let new = fx.upstream.push("add alacritty");
    let p = fx.preview();
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let s = stdout(&p);
    assert!(
        s.contains(&format!(
            "source: src0 {} refs/heads/main {old}..{new} (tracking)",
            fx.origin()
        )),
        "{s}"
    );
    assert!(
        s.contains("planned extra.alacritty@.config/alacritty/alacritty.toml"),
        "{s}"
    );
    assert_eq!(fx.head(), old, "a preview moved the checkout");
    let o = fx.sync(&digest_of(&p));
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains(&format!("published: src0 {old}..{new}")), "{s}");
    assert!(s.contains("result: ok"), "{s}");
    assert_eq!(fx.head(), new);
    assert_eq!(
        git(&fx.root, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "main"
    );
    assert!(fx.h(".config/alacritty/alacritty.toml").is_symlink());
    assert_eq!(fs::read_to_string(fx.h(".zshrc")).unwrap(), "export A=2\n");
    // The local work survived.
    assert_eq!(
        fs::read_to_string(fx.root.join("base/modules/core/files/ssh_config")).unwrap(),
        "Host me\n"
    );
    assert_eq!(
        fs::read_to_string(fx.root.join("notes.txt")).unwrap(),
        "mine\n"
    );
    assert_eq!(fx.receipts(), 2);
}

#[test]
fn local_commits_that_upstream_lacks_are_refused_and_kept() {
    let fx = Fx::new();
    fs::write(fx.root.join("local.txt"), "local\n").unwrap();
    git(&fx.root, &["add", "local.txt"]);
    git(&fx.root, &["commit", "-q", "-m", "local work"]);
    let mine = fx.head();
    put(
        &fx.upstream.seed,
        "base/modules/extra/files/zshrc",
        "export A=3\n",
    );
    fx.upstream.push("upstream work");
    let o = fx.preview();
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_CONFLICT"), "{}", stderr(&o));
    assert!(
        stderr(&o).contains("never resets, rebases"),
        "{}",
        stderr(&o)
    );
    assert!(
        stderr(&o).contains("Not possible to fast-forward"),
        "{}",
        stderr(&o)
    );
    assert_eq!(fx.head(), mine);
    assert!(fx.root.join("local.txt").exists());
    assert!(
        !fx.h(".zshrc").exists(),
        "a refused sync applied configuration"
    );
}

#[test]
fn a_checkout_ahead_of_its_ref_is_current_and_applies_as_it_is() {
    let fx = Fx::new();
    let upstream = fx.upstream.head();
    // Local work on a branch, one commit on top of the ref, and nothing new upstream.
    git(&fx.root, &["checkout", "-q", "-b", "topic"]);
    put(
        &fx.root,
        "base/modules/extra/files/zshrc",
        "export A=local\n",
    );
    git(&fx.root, &["commit", "-q", "-am", "local work"]);
    let mine = fx.head();
    let p = fx.preview();
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let current = format!("current at {mine} (ahead of {upstream})");
    assert!(
        stdout(&p).contains(&format!(
            "source: src0 {} refs/heads/main {current} (tracking; checkout on refs/heads/topic)",
            fx.origin()
        )),
        "{}",
        stdout(&p)
    );
    let o = fx.sync(&digest_of(&p));
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains(&format!("published: src0 {current}")), "{s}");
    assert!(s.contains("result: ok"), "{s}");
    assert_eq!(fx.head(), mine);
    assert_eq!(
        git(&fx.root, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "topic"
    );
    assert!(fx.h(".zshrc").is_symlink());
    assert_eq!(
        fs::read_to_string(fx.h(".zshrc")).unwrap(),
        "export A=local\n"
    );
    git(&fx.root, &["checkout", "-q", "--detach"]);
    let p = fx.preview();
    assert!(
        stdout(&p).contains(&format!("{current} (tracking; detached)")),
        "{}",
        stdout(&p)
    );
}

#[test]
fn a_local_edit_the_update_would_overwrite_is_refused_and_kept() {
    let fx = Fx::new();
    let old = fx.head();
    fs::write(
        fx.root.join("base/modules/extra/files/zshrc"),
        "export MINE=1\n",
    )
    .unwrap();
    put(
        &fx.upstream.seed,
        "base/modules/extra/files/zshrc",
        "export A=3\n",
    );
    fx.upstream.push("upstream zshrc");
    let o = fx.preview();
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_CONFLICT"), "{}", stderr(&o));
    assert!(
        stderr(&o).contains("base/modules/extra/files/zshrc"),
        "{}",
        stderr(&o)
    );
    assert_eq!(fx.head(), old);
    assert_eq!(
        fs::read_to_string(fx.root.join("base/modules/extra/files/zshrc")).unwrap(),
        "export MINE=1\n"
    );
    // An untracked file the update would create is refused too; nothing is cleaned.
    fs::write(
        fx.root.join("base/modules/extra/files/zshrc"),
        "export A=1\n",
    )
    .unwrap();
    fs::write(fx.root.join("base/modules/extra/files/new.conf"), "mine\n").unwrap();
    put(
        &fx.upstream.seed,
        "base/modules/extra/files/new.conf",
        "theirs\n",
    );
    fx.upstream.push("upstream new.conf");
    let o = fx.preview();
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_CONFLICT"), "{}", stderr(&o));
    assert_eq!(
        fs::read_to_string(fx.root.join("base/modules/extra/files/new.conf")).unwrap(),
        "mine\n"
    );
    assert_eq!(fx.head(), old);
}

#[test]
fn the_sync_digest_binds_the_checkout_branch_and_upgrade_mode() {
    let fx = Fx::new();
    let preview = fx.plain(&["--preview", "--no-upgrade"]);
    assert_eq!(code(&preview), 0, "{}", stderr(&preview));
    let digest = digest_of(&preview);
    let changed = fx.sync(&digest);
    assert_eq!(code(&changed), 3, "{}", stdout(&changed));
    assert!(stderr(&changed).contains("E_PLAN_STALE"));
    git(&fx.root, &["checkout", "-q", "-b", "topic"]);
    let changed = fx.plain(&["--no-upgrade", "-y", &digest]);
    assert_eq!(code(&changed), 3, "{}", stdout(&changed));
    assert!(stderr(&changed).contains("E_PLAN_STALE"));
    assert_eq!(fx.receipts(), 0);
}

#[test]
fn sync_preserves_an_ignored_file_the_fetched_commit_tracks() {
    let fx = Fx::new();
    let old = fx.head();
    put(&fx.root, ".git/info/exclude", "local.conf\n");
    put(&fx.root, "local.conf", "local\n");
    put(&fx.upstream.seed, "local.conf", "upstream\n");
    fx.upstream.push("add configuration");

    let o = fx.plain(&[]);
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_CONFLICT"), "{}", stderr(&o));
    assert_eq!(fx.head(), old);
    assert_eq!(
        fs::read_to_string(fx.root.join("local.conf")).unwrap(),
        "local\n"
    );
}

#[test]
fn a_plain_sync_publishes_and_applies_without_a_digest() {
    let fx = Fx::new();
    put(
        &fx.upstream.seed,
        "base/modules/extra/files/zshrc",
        "export A=3\n",
    );
    let head = fx.upstream.push("upstream zshrc");
    let o = fx.plain(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    in_order(
        &s,
        &[
            "plan digest: ",
            "published: src0 ",
            "  config: ok",
            "result: ok\n",
        ],
    );
    assert!(!s.contains("warning:"), "{s}");
    assert_eq!(fx.head(), head);
    assert!(fx.h(".zshrc").is_symlink());
    let r = fx.receipt_docs();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0]["approval"]["kind"], "unattended", "{}", r[0]);
    assert!(
        fx.staging_leftovers().is_empty(),
        "{:?}",
        fx.staging_leftovers()
    );
}

#[test]
fn a_deselected_module_s_owned_outputs_are_removed_without_a_flag() {
    let fx = Fx::new();
    let o = fx.plain(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(fx.h(".zshrc").is_symlink());
    put(
        &fx.upstream.seed,
        "profiles/t-01.toml",
        &common::PROFILE.replace("modules = [\"extra\"]", "modules = []"),
    );
    fx.upstream.push("drop extra");
    let o = fx.plain(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  config: ok"), "{s}");
    for gone in [".zshrc", ".config/tmux/tmux.conf"] {
        assert!(fs::symlink_metadata(fx.h(gone)).is_err(), "{gone} stayed");
    }
    assert!(fx.h(".config/git/config").is_symlink());
    // The removal ran under the run's own approval: no per-operation flag is recorded.
    let r = fx.receipt_docs();
    let last = r.last().unwrap();
    assert_eq!(last["approval"]["kind"], "unattended", "{last}");
    assert!(
        last["approvals"].as_array().is_none_or(Vec::is_empty),
        "{last}"
    );
}

#[test]
fn an_unowned_link_in_the_way_is_not_adopted_and_the_warning_names_its_flag() {
    let fx = Fx::new();
    std::os::unix::fs::symlink(
        fx.root.join("base/modules/extra/files/zshrc"),
        fx.h(".zshrc"),
    )
    .unwrap();
    let warning = "warning: config withheld: extra.zsh@.zshrc. Fix: review each, then run dfm sync --allow-adopt 'extra.zsh@.zshrc'";
    let o = fx.plain(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    in_order(
        &s,
        &[
            "planned extra.zsh@.zshrc",
            "withheld: extra.zsh@.zshrc (needs --allow-adopt)",
            "plan digest: ",
            "  config: ok",
            "result: ok\n",
        ],
    );
    assert!(s.ends_with(&format!("result: ok\n{warning}\n")), "{s}");
    // The rest ran; the adoption did not, so the ledger still does not own the link.
    assert!(fx.h(".config/tmux/tmux.conf").is_symlink());
    let r = fx.receipt_docs();
    assert_eq!(r.len(), 1);
    let ops = r[0]["operations"].as_array().unwrap();
    assert!(
        ops.iter().all(|op| op["id"] != "extra.zsh@.zshrc"),
        "{}",
        r[0]
    );
    // The next plain run has only the withheld adoption: it changes nothing and warns again.
    let o = fx.plain(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("nothing to change: no approval needed"), "{s}");
    assert!(s.contains("  config: withheld (extra.zsh@.zshrc)"), "{s}");
    assert!(s.ends_with(&format!("result: ok\n{warning}\n")), "{s}");
    assert_eq!(fx.receipts(), 1);
    // The flag the warning names adopts it.
    let o = fx.plain(&["--allow-adopt", "extra.zsh@.zshrc"]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(!stdout(&o).contains("warning:"), "{}", stdout(&o));
    let r = fx.receipt_docs();
    let last = r.last().unwrap();
    assert_eq!(last["approvals"][0]["how"], "allow_adopt", "{last}");
    let o = fx.plain(&[]);
    assert!(stdout(&o).contains("  config: current"), "{}", stdout(&o));
    assert!(!stdout(&o).contains("warning:"), "{}", stdout(&o));
}

#[test]
fn a_change_between_the_printed_plan_and_the_locked_plan_is_stale() {
    let fx = Fx::new();
    let old = fx.head();
    put(
        &fx.upstream.seed,
        "base/modules/extra/files/zshrc",
        "export A=3\n",
    );
    fx.upstream.push("first");
    let release = fx.work.path().join("release-lock");
    // The run prints its plan, then parks before it takes the writer lock.
    let parked = Command::new(BIN)
        .env_clear()
        .env("DFM_PROVIDER_PATH", "/usr/bin:/bin")
        .env(
            "DFM_FAILPOINT",
            format!("sync-before-lock:wait-{}", release.display()),
        )
        .args([
            "--home",
            fx.home.path().to_str().unwrap(),
            "sync",
            "--root",
            fx.root_arg(),
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let reached = release.with_extension("reached");
    let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !reached.exists() {
        assert!(
            std::time::Instant::now() < end,
            "the failpoint was not reached"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    put(
        &fx.upstream.seed,
        "base/modules/extra/files/zshrc",
        "export A=4\n",
    );
    fx.upstream.push("second");
    fs::write(&release, "go").unwrap();
    let o = parked.wait_with_output().unwrap();
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_PLAN_STALE"), "{}", stderr(&o));
    assert!(
        stderr(&o).contains("the plan changed after it was printed"),
        "{}",
        stderr(&o)
    );
    assert!(stderr(&o).contains("run dfm sync again"), "{}", stderr(&o));
    assert_eq!(fx.head(), old);
    assert!(!fx.h(".zshrc").exists());
    assert_eq!(fx.receipts(), 0);
}

#[test]
fn a_source_only_publication_records_the_approved_digest_and_both_commits() {
    let fx = Fx::new();
    assert_eq!(code(&fx.sync_approved()), 0);
    let old = fx.head();
    put(&fx.upstream.seed, "notes.txt", "source-only change\n");
    let new = fx.upstream.push("update notes");
    let digest = digest_of(&fx.preview());
    let o = fx.sync(&digest);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let records = fx.receipt_docs();
    assert_eq!(records.len(), 2);
    let r = records.last().unwrap();
    assert_eq!(r["plan_digest"], digest);
    assert_eq!(r["approval"]["plan_digest"], digest);
    assert_eq!(r["approval"]["kind"], "yes_plan");
    assert_eq!(r["result"]["exit_code"], 0);
    assert!(
        r["sources"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!({
                "id":"src0", "previous_commit":old, "commit":new
            }))
    );
    assert_eq!(code(&fx.sync_approved()), 0);
    assert_eq!(fx.receipts(), 2);
}

#[test]
fn a_change_between_preview_and_approval_is_stale_and_publishes_nothing() {
    let fx = Fx::new();
    let old = fx.head();
    put(
        &fx.upstream.seed,
        "base/modules/extra/files/zshrc",
        "export A=3\n",
    );
    fx.upstream.push("first");
    let p = fx.preview();
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    put(
        &fx.upstream.seed,
        "base/modules/extra/files/zshrc",
        "export A=4\n",
    );
    fx.upstream.push("second");
    let o = fx.sync(&digest_of(&p));
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_PLAN_STALE"), "{}", stderr(&o));
    assert_eq!(fx.head(), old);
    assert!(!fx.h(".zshrc").exists());
    assert_eq!(fx.receipts(), 0);
    // The checkout moving under the plan is stale too.
    let p = fx.preview();
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    fs::write(fx.root.join("local.txt"), "local\n").unwrap();
    git(&fx.root, &["add", "local.txt"]);
    git(&fx.root, &["commit", "-q", "-m", "local work"]);
    let o = fx.sync(&digest_of(&p));
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_CONFLICT"), "{}", stderr(&o));
    assert!(fx.root.join("local.txt").exists());
}

#[test]
fn a_tracking_nested_ref_that_moves_after_the_preview_is_stale() {
    let fx = Fx::new();
    let (ext, first) = fx.add_ext_with(false);
    fx.trust(&ext.origin());
    let o = fx.sync_approved();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let nested = fx.root.join("base/ext");
    put(&ext.seed, "modules/work/files/profile", "work=2\n");
    ext.push("second");
    let p = fx.preview();
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    put(&ext.seed, "modules/work/files/profile", "work=3\n");
    ext.push("third");
    let o = fx.sync(&digest_of(&p));
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_PLAN_STALE"), "{}", stderr(&o));
    assert_eq!(git(&nested, &["rev-parse", "HEAD"]), first);
    assert_eq!(
        fs::read_to_string(fx.h(".config/work/profile")).unwrap(),
        "work=1\n"
    );
}

#[test]
fn a_fetch_that_cannot_read_its_remote_blocks_before_anything_is_published() {
    if common::is_root() {
        common::skip("root can read an unreadable remote");
        return;
    }
    let fx = Fx::new();
    let old = fx.head();
    let o = fx.sync_approved();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    fs::set_permissions(&fx.upstream.bare, fs::Permissions::from_mode(0o000)).unwrap();
    let o = fx.preview();
    fs::set_permissions(&fx.upstream.bare, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_SOURCE_MISSING"), "{}", stderr(&o));
    // No fallback to the checkout's own content: no plan, no digest.
    assert!(!stdout(&o).contains("plan digest"), "{}", stdout(&o));
    assert_eq!(fx.head(), old);
    assert!(
        fx.staging_leftovers().is_empty(),
        "{:?}",
        fx.staging_leftovers()
    );
}

#[test]
fn an_exact_nested_pin_stays_exact_while_the_root_tracks() {
    let fx = Fx::new();
    let (ext, pin) = fx.add_ext();
    let root_new = fx.upstream.head();
    // The nested origin needs its own grant; the root's grant does not cover it.
    let o = fx.preview();
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_SOURCE_UNTRUSTED"), "{}", stderr(&o));
    assert!(stderr(&o).contains(&ext.origin()), "{}", stderr(&o));
    fx.trust(&ext.origin());
    // ext advances upstream after the pin was taken.
    put(&ext.seed, "modules/work/files/profile", "work=2\n");
    let ext_new = ext.push("ext advances");
    assert_ne!(ext_new, pin);
    let lock_before = fs::read(fx.upstream.seed.join("dotfiles-manager.lock")).unwrap();
    let o = fx.sync_approved();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(
        s.contains(&format!("published: src1 new checkout at {pin}")),
        "{s}"
    );
    assert_eq!(fx.head(), root_new);
    let nested = fx.root.join("base/ext");
    assert_eq!(
        git(&nested, &["rev-parse", "HEAD"]),
        pin,
        "the pin was not kept"
    );
    assert_eq!(
        fs::read_to_string(fx.h(".config/work/profile")).unwrap(),
        "work=1\n"
    );
    assert_eq!(
        fs::read(fx.root.join("dotfiles-manager.lock")).unwrap(),
        lock_before
    );
    // A repeat sync keeps the pin and changes nothing.
    let o = fx.sync_approved();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(
        stdout(&o).contains(&format!("published: src1 current at {pin}")),
        "{}",
        stdout(&o)
    );
    assert_eq!(git(&nested, &["rev-parse", "HEAD"]), pin);
    assert_eq!(fx.receipts(), 1);
    // A local commit on top of the pin is kept: the source is current at it, not moved back.
    put(&nested, "modules/work/files/profile", "work=local\n");
    git(&nested, &["commit", "-q", "-am", "local work"]);
    let mine = git(&nested, &["rev-parse", "HEAD"]);
    let o = fx.sync_approved();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(
        stdout(&o).contains(&format!(
            "published: src1 current at {mine} (ahead of {pin})"
        )),
        "{}",
        stdout(&o)
    );
    assert_eq!(git(&nested, &["rev-parse", "HEAD"]), mine);
    assert_eq!(
        fs::read_to_string(fx.h(".config/work/profile")).unwrap(),
        "work=local\n"
    );
}

#[test]
fn a_nested_source_without_a_commit_follows_the_head_of_its_ref() {
    let fx = Fx::new();
    let (ext, first) = fx.add_ext_with(false);
    fx.trust(&ext.origin());
    let lock_before = fs::read(fx.upstream.seed.join("dotfiles-manager.lock")).unwrap();
    let o = fx.sync_approved();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(
        s.contains(&format!("new checkout at {first} (tracking)")),
        "{s}"
    );
    assert!(
        s.contains(&format!("published: src1 new checkout at {first}")),
        "{s}"
    );
    let nested = fx.root.join("base/ext");
    assert_eq!(git(&nested, &["rev-parse", "HEAD"]), first);
    assert_eq!(
        fs::read_to_string(fx.h(".config/work/profile")).unwrap(),
        "work=1\n"
    );
    // The nested source advances upstream; the next sync moves the checkout to the new head
    // without a change to the lock.
    put(&ext.seed, "modules/work/files/profile", "work=2\n");
    let second = ext.push("ext advances");
    let o = fx.sync_approved();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains(&format!("{first}..{second} (tracking)")), "{s}");
    assert!(
        s.contains(&format!("published: src1 {first}..{second}")),
        "{s}"
    );
    assert_eq!(git(&nested, &["rev-parse", "HEAD"]), second);
    assert_eq!(
        fs::read_to_string(fx.h(".config/work/profile")).unwrap(),
        "work=2\n"
    );
    assert_eq!(
        fs::read(fx.root.join("dotfiles-manager.lock")).unwrap(),
        lock_before
    );
    // At the head, a repeat sync keeps it.
    let o = fx.sync_approved();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(
        stdout(&o).contains(&format!("published: src1 current at {second}")),
        "{}",
        stdout(&o)
    );
    // A local commit on top of the head is kept: the source is current at it, not moved back.
    put(&nested, "modules/work/files/profile", "work=local\n");
    git(&nested, &["commit", "-q", "-am", "local work"]);
    let mine = git(&nested, &["rev-parse", "HEAD"]);
    let o = fx.sync_approved();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(
        stdout(&o).contains(&format!(
            "published: src1 current at {mine} (ahead of {second})"
        )),
        "{}",
        stdout(&o)
    );
    assert_eq!(git(&nested, &["rev-parse", "HEAD"]), mine);
    // An upstream commit then diverges from it: sync refuses and leaves the checkout alone.
    put(&ext.seed, "modules/work/files/other", "x\n");
    ext.push("ext advances again");
    let o = fx.preview();
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_CONFLICT"), "{}", stderr(&o));
    assert_eq!(git(&nested, &["rev-parse", "HEAD"]), mine);
}

#[test]
fn an_interrupted_first_nested_publication_can_be_retried() {
    let fx = Fx::new();
    let (ext, pin) = fx.add_ext();
    fx.trust(&ext.origin());
    let aborted = Command::new(BIN)
        .env_clear()
        .env("DFM_PROVIDER_PATH", "/usr/bin:/bin")
        .env("DFM_FAILPOINT", "sync-before-publish-src1:abort")
        .arg("--home")
        .arg(fx.home.path())
        .args(["sync", "--root", fx.root_arg()])
        .output()
        .unwrap();
    assert!(!aborted.status.success());
    assert!(!fx.root.join("base/ext").exists());
    let retry = fx.plain(&[]);
    assert_eq!(code(&retry), 0, "{}\n{}", stdout(&retry), stderr(&retry));
    assert_eq!(git(&fx.root.join("base/ext"), &["rev-parse", "HEAD"]), pin);
}

#[test]
fn preview_and_retry_recover_a_registered_cross_volume_copy() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let fx = Fx::new();
    let (ext, pin) = fx.add_ext();
    fx.trust(&ext.origin());
    let digest = digest_of(&fx.preview());
    let root = fs::canonicalize(&fx.root).unwrap();
    let rel = Path::new("base/.ext.dfm-clone-test");
    let stage = root.join(rel);
    let checkout = stage.join("checkout");
    let token = "owner-123";
    fs::create_dir(&stage).unwrap();
    fs::set_permissions(&stage, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(stage.join(token)).unwrap();
    fs::create_dir(&checkout).unwrap();
    put(&checkout, ".git/HEAD", "ref: refs/heads/main");
    let id = |p| {
        let meta = fs::metadata(p).unwrap();
        (meta.dev(), meta.ino())
    };
    let key = dfm_model::digest::sha256_hex(root.as_os_str().as_encoded_bytes());
    let record = fx.h(&format!(".cache/dotfiles-manager/sync-copy-{key}.json"));
    fs::write(
        &record,
        serde_json::to_vec(&(rel, id(&stage), id(&checkout), token)).unwrap(),
    )
    .unwrap();
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(digest_of(&fx.preview()), digest);
    assert!(checkout.join(".git/HEAD").exists());
    let retry = fx.plain(&["--yes-plan", &digest]);
    assert_eq!(code(&retry), 0, "{}\n{}", stdout(&retry), stderr(&retry));
    assert_eq!(git(&root.join("base/ext"), &["rev-parse", "HEAD"]), pin);
    assert!(!stage.exists());
    assert!(!record.exists());
}

#[test]
fn a_failed_second_publication_names_the_first_and_runs_no_scope() {
    let fx = Fx::new();
    let old = fx.head();
    let (ext, pin) = fx.add_ext();
    let root_new = fx.upstream.head();
    fx.trust(&ext.origin());
    let p = fx.preview();
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let o = Command::new(BIN)
        .env_clear()
        .env("DFM_PROVIDER_PATH", "/usr/bin:/bin")
        .env("DFM_FAILPOINT", "sync-before-publish-src1:error")
        .arg("--home")
        .arg(fx.home.path())
        .args([
            "sync",
            "--root",
            fx.root_arg(),
            "--yes-plan",
            &digest_of(&p),
        ])
        .output()
        .unwrap();
    assert_eq!(code(&o), 1, "{}\n{}", stdout(&o), stderr(&o));
    assert!(
        stdout(&o).contains("sync: published src0; src1 was not published; no scope was run"),
        "{}",
        stdout(&o)
    );
    assert_eq!(fx.head(), root_new);
    assert!(!fx.root.join("base/ext").exists());
    assert!(!fx.h(".config/work/profile").exists());
    let records = fx.receipt_docs();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["result"]["exit_code"], 1);
    assert_eq!(records[0]["approval"]["plan_digest"], digest_of(&p));
    assert_eq!(
        records[0]["sources"],
        serde_json::json!([{"id":"src0", "previous_commit":old, "commit":root_new}])
    );

    // The next run publishes only the missing source, once, and then runs the scopes.
    let o = fx.sync_approved();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(
        s.contains(&format!("published: src0 current at {root_new}")),
        "{s}"
    );
    assert_eq!(s.matches("published: src1 new checkout").count(), 1, "{s}");
    assert_eq!(git(&fx.root.join("base/ext"), &["rev-parse", "HEAD"]), pin);
    assert_eq!(
        fs::read_to_string(fx.h(".config/work/profile")).unwrap(),
        "work=1\n"
    );
    assert_eq!(fx.receipts(), 2);
}

#[test]
fn a_pin_the_fetched_ref_does_not_hold_is_refused_without_substitution() {
    let fx = Fx::new();
    let (ext, _pin) = fx.add_ext();
    fx.trust(&ext.origin());
    let old = fx.head();
    // Point the pin at a commit that is not on ext's main.
    let orphan = "0123456789abcdef0123456789abcdef01234567";
    put(
        &fx.upstream.seed,
        "dotfiles-manager.lock",
        &lock_for(&[
            (&fx.origin(), None, "."),
            (&ext.origin(), Some(orphan), "base/ext"),
        ]),
    );
    fx.upstream.push("pin a missing commit");
    let o = fx.preview();
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_SOURCE_MISSING"), "{}", stderr(&o));
    assert!(stderr(&o).contains(orphan), "{}", stderr(&o));
    assert!(
        stderr(&o).contains("the head is not used in its place"),
        "{}",
        stderr(&o)
    );
    assert!(!stdout(&o).contains("plan digest"), "{}", stdout(&o));
    assert_eq!(
        fx.head(),
        old,
        "the root was published without its nested source"
    );
    assert!(!fx.root.join("base/ext").exists());
    assert!(!fx.h(".config/work/profile").exists());
}

#[test]
fn an_invalid_nested_module_blocks_publication_of_every_source() {
    let fx = Fx::new();
    let (ext, _pin) = fx.add_ext();
    fx.trust(&ext.origin());
    let old = fx.head();
    put(
        &ext.seed,
        "modules/work/module.toml",
        "schema = 1\nid = \"work\"\n",
    );
    let broken = ext.push("break the module");
    put(
        &fx.upstream.seed,
        "dotfiles-manager.lock",
        &lock_for(&[
            (&fx.origin(), None, "."),
            (&ext.origin(), Some(&broken), "base/ext"),
        ]),
    );
    fx.upstream.push("pin the broken module");
    let o = fx.preview();
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_MANIFEST_INVALID"), "{}", stderr(&o));
    assert_eq!(fx.head(), old);
    assert!(!fx.root.join("base/ext").exists());
    // The same with --yes-plan: nothing is published either.
    let o = fx.sync(&"0".repeat(64));
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert_eq!(fx.head(), old);
    assert_eq!(fx.receipts(), 0);
}

#[test]
fn read_only_commands_never_fetch_and_never_move_the_checkout() {
    let fx = Fx::new();
    let old = fx.head();
    put(
        &fx.upstream.seed,
        "base/modules/extra/files/zshrc",
        "export A=3\n",
    );
    fx.upstream.push("upstream zshrc");
    for args in [
        vec!["plan", "--root", fx.root_arg()],
        vec!["doctor", "--root", fx.root_arg()],
        vec!["status", "--root", fx.root_arg()],
        vec!["explain", "extra.zsh", "--root", fx.root_arg()],
        vec!["state", "check"],
    ] {
        let o = fx.run(&args);
        assert_ne!(code(&o), 2, "{args:?}: {}", stderr(&o));
        assert!(!stdout(&o).contains("source: src0"), "{args:?} fetched");
    }
    assert_eq!(fx.head(), old);
    assert!(
        fx.staging_leftovers().is_empty(),
        "{:?}",
        fx.staging_leftovers()
    );
    assert_eq!(
        fs::read_to_string(fx.root.join("base/modules/extra/files/zshrc")).unwrap(),
        "export A=1\n"
    );
}

#[test]
fn a_lock_without_sources_or_a_root_that_is_no_checkout_is_refused() {
    let fx = Fx::new();
    fs::write(
        fx.root.join("dotfiles-manager.lock"),
        "[manager]\ntoolchain = \"1.98.1\"\n",
    )
    .unwrap();
    let o = fx.preview();
    assert_eq!(code(&o), 3, "{}", stderr(&o));
    assert!(
        stderr(&o).contains("declares no [[sources]]"),
        "{}",
        stderr(&o)
    );
    git(&fx.root, &["checkout", "-q", "--", "dotfiles-manager.lock"]);
    // A nested source path cannot be a pin of the root, and the origin must be canonical.
    fs::write(
        fx.root.join("dotfiles-manager.lock"),
        lock_for(&[(&fx.origin(), Some(&"a".repeat(40)), ".")]),
    )
    .unwrap();
    let o = fx.preview();
    assert_eq!(code(&o), 3, "{}", stderr(&o));
    assert!(stderr(&o).contains("E_MANIFEST_INVALID"), "{}", stderr(&o));
    fs::write(
        fx.root.join("dotfiles-manager.lock"),
        lock_for(&[("https://Example.invalid/org/repo.git", None, ".")]),
    )
    .unwrap();
    let o = fx.preview();
    assert_eq!(code(&o), 3, "{}", stderr(&o));
    assert!(stderr(&o).contains("E_SOURCE_UNTRUSTED"), "{}", stderr(&o));
    assert!(stderr(&o).contains("not canonical"), "{}", stderr(&o));
}

#[test]
fn a_nested_path_through_a_symlink_is_refused_before_any_checkout_is_created() {
    let fx = Fx::new();
    let (ext, _pin) = fx.add_ext();
    fx.trust(&ext.origin());
    let old = fx.head();
    // `base/ext` would land through a link that leaves the checkout.
    let outside = TempDir::new("sync-outside");
    std::os::unix::fs::symlink(outside.path(), fx.root.join("base/ext")).unwrap();
    let o = fx.preview();
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_SOURCE_ESCAPE"), "{}", stderr(&o));
    assert!(stderr(&o).contains("symlink"), "{}", stderr(&o));
    assert_eq!(fx.head(), old);
    assert!(
        fs::read_dir(outside.path()).unwrap().next().is_none(),
        "something was written outside the checkout"
    );
    assert!(
        fx.root.join("base/ext").is_symlink(),
        "the link was replaced"
    );
}

#[test]
fn a_worktree_checkout_or_a_redirected_work_tree_is_refused() {
    let fx = Fx::new();
    let old = fx.head();
    // core.worktree pointing elsewhere would send the fast-forward there.
    let elsewhere = TempDir::new("sync-elsewhere");
    git(
        &fx.root,
        &[
            "config",
            "core.worktree",
            elsewhere.path().to_str().unwrap(),
        ],
    );
    let o = fx.preview();
    git(&fx.root, &["config", "--unset", "core.worktree"]);
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_SOURCE_UNTRUSTED"), "{}", stderr(&o));
    assert!(stderr(&o).contains("plain checkout"), "{}", stderr(&o));
    assert!(fs::read_dir(elsewhere.path()).unwrap().next().is_none());
    assert_eq!(fx.head(), old);
    // A linked worktree keeps a gitfile whose git directory lies in the main checkout. Bind a
    // fresh machine to its profile so the refusal is the checkout's, not the binding's.
    let wt = fx.work.path().join("wt");
    git(
        &fx.root,
        &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
    );
    let other = TempDir::new("sync-home2");
    let p = wt.join("profiles/t-01.toml");
    let o = Command::new(BIN)
        .env_clear()
        .env("DFM_PROVIDER_PATH", "/usr/bin:/bin")
        .args([
            "--home",
            other.path().to_str().unwrap(),
            "bind",
            "--profile",
            p.to_str().unwrap(),
            "--machine-id",
            "m5-test",
        ])
        .output()
        .unwrap();
    assert_eq!(code(&o), 0, "{}", stderr(&o));
    let o = Command::new(BIN)
        .env_clear()
        .env("DFM_PROVIDER_PATH", "/usr/bin:/bin")
        .args([
            "--home",
            other.path().to_str().unwrap(),
            "sync",
            "--root",
            wt.to_str().unwrap(),
            "--trust-origin",
            &fx.origin(),
        ])
        .output()
        .unwrap();
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_SOURCE_UNTRUSTED"), "{}", stderr(&o));
    assert!(stderr(&o).contains("plain checkout"), "{}", stderr(&o));
}

#[test]
fn a_new_commit_over_the_same_tree_between_preview_and_approval_is_stale() {
    let fx = Fx::new();
    let old = fx.head();
    put(
        &fx.upstream.seed,
        "base/modules/extra/files/zshrc",
        "export A=3\n",
    );
    fx.upstream.push("first");
    let p = fx.preview();
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    // Same tree, new commit: the plan is unchanged and the approval still does not cover it.
    let shown = stdout(&p)
        .lines()
        .find(|l| l.starts_with("source: src0 "))
        .and_then(|l| l.split("..").nth(1))
        .map(|s| s.split(' ').next().unwrap().to_string())
        .unwrap();
    let amended = fx.upstream.amend();
    assert_ne!(amended, shown, "the amend reproduced the commit");
    let o = fx.sync(&digest_of(&p));
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_PLAN_STALE"), "{}", stderr(&o));
    assert_eq!(fx.head(), old);
    assert_ne!(fx.head(), amended);
    assert!(!fx.h(".zshrc").exists());
    // A fresh preview carries the new commit and syncs.
    let o = fx.sync_approved();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert_eq!(fx.head(), amended);
}

/// Runs `f` while the bare remote is moved away, so any fetch that reaches it fails with
/// `E_SOURCE_MISSING` instead of the refusal under test.
fn without_remote(fx: &Fx, f: impl FnOnce() -> Output) -> Output {
    let away = fx.work.path().join("upstream-away");
    fs::rename(&fx.upstream.bare, &away).unwrap();
    let o = f();
    fs::rename(&away, &fx.upstream.bare).unwrap();
    o
}

#[test]
fn a_graft_or_shallow_file_in_the_checkout_is_refused_before_any_fetch() {
    let fx = Fx::new();
    let old = fx.head();
    for file in ["info/grafts", "shallow"] {
        let path = fx.root.join(".git").join(file);
        fs::write(&path, format!("{old} {old}\n")).unwrap();
        let o = without_remote(&fx, || fx.preview());
        fs::remove_file(&path).unwrap();
        assert_eq!(code(&o), 3, "{file}: {}\n{}", stdout(&o), stderr(&o));
        let e = stderr(&o);
        assert!(e.contains("E_SOURCE_UNTRUSTED"), "{file}: {e}");
        assert!(e.contains(&format!(".git/{file}")), "{file}: {e}");
        assert!(!e.contains("E_SOURCE_MISSING"), "{file}: a fetch ran: {e}");
        assert!(!stdout(&o).contains("source: src0"), "{file}: a fetch ran");
        assert_eq!(fx.head(), old, "{file}");
        assert!(fx.staging_leftovers().is_empty(), "{file}");
    }
}

#[test]
fn a_checkout_configuration_outside_the_allowlist_is_refused_before_any_fetch() {
    let fx = Fx::new();
    let old = fx.head();
    let included = fx.work.path().join("included.gitconfig");
    fs::write(&included, "[core]\n\tfsmonitor = /bin/true\n").unwrap();
    for (key, value, printed) in [
        (
            "url.https://u:s3cret@evil.invalid/.insteadOf",
            fx.origin(),
            "url.*.insteadof",
        ),
        (
            "credential.helper",
            "!echo s3cret".to_string(),
            "credential.helper",
        ),
        (
            "core.sshCommand",
            "/bin/echo s3cret".to_string(),
            "core.sshcommand",
        ),
        (
            "include.path",
            included.to_str().unwrap().to_string(),
            "include.path",
        ),
        (
            "branch.main.mergeOptions",
            "--no-ff".to_string(),
            "branch.*.mergeoptions",
        ),
        // A tool namespace that is not on the allowlist: its presence means an unlisted tool
        // wrote into the checkout.
        (
            "sometool.defaultBranch",
            "main".to_string(),
            "sometool.defaultbranch",
        ),
        // A remote section named after the origin URL: git matches the fetch argument against
        // it and would fetch from its url instead.
        (
            &format!("remote.{}.url", fx.origin()),
            "https://u:s3cret@evil.invalid/decoy".to_string(),
            "remote.*.url",
        ),
    ] {
        git(&fx.root, &["config", key, &value]);
        let o = without_remote(&fx, || fx.preview());
        git(&fx.root, &["config", "--unset", key]);
        assert_eq!(code(&o), 3, "{key}: {}\n{}", stdout(&o), stderr(&o));
        let e = stderr(&o);
        assert!(e.contains("E_SOURCE_UNTRUSTED"), "{key}: {e}");
        assert!(e.contains(printed), "{key}: {e}");
        assert!(!e.contains("s3cret"), "{key}: a value was printed: {e}");
        assert!(!e.contains("E_SOURCE_MISSING"), "{key}: a fetch ran: {e}");
        assert!(!stdout(&o).contains("source: src0"), "{key}: a fetch ran");
        assert_eq!(fx.head(), old, "{key}");
        assert!(
            fx.staging_leftovers().is_empty(),
            "{key}: {:?}",
            fx.staging_leftovers()
        );
    }
    // The configuration a clone writes (core.*, remote.origin.*, branch.main.*) passes, with a
    // second remote and the keys editor and tool integrations leave in a checkout.
    for (key, value) in [
        ("remote.second.url", "/nowhere"),
        ("remote.second.fetch", "+refs/heads/*:refs/remotes/second/*"),
        ("branch.main.vscode-merge-base", "origin/main"),
        ("worktrunk.default-branch", "main"),
        ("worktrunk.hints.shell-integration", "false"),
        ("worktrunk.history", "1"),
        ("core.symlinks", "true"),
        ("notes.rewriteMode", "concatenate"),
        ("notes.rewriteRef", "refs/notes/commits"),
        ("notes.rewrite.amend", "true"),
        ("notes.rewrite.rebase", "true"),
    ] {
        git(&fx.root, &["config", key, value]);
    }
    let o = fx.preview();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
}

#[test]
fn two_grants_that_race_for_the_writer_lock_both_survive() {
    let fx = Fx::ungranted();
    let release = fx.work.path().join("release-grant");
    // The first run reads grants.json (empty), then parks before it takes the writer lock.
    let parked = Command::new(BIN)
        .env_clear()
        .env("DFM_PROVIDER_PATH", "/usr/bin:/bin")
        .env(
            "DFM_FAILPOINT",
            format!("sync-before-grant-lock:wait-{}", release.display()),
        )
        .args([
            "--home",
            fx.home.path().to_str().unwrap(),
            "sync",
            "--root",
            fx.root_arg(),
            "--trust-origin",
            &fx.origin(),
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let reached = release.with_extension("reached");
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !reached.exists() {
        assert!(
            std::time::Instant::now() < end,
            "the failpoint was not reached"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // A second run grants another origin meanwhile and writes grants.json.
    let other = "https://example.invalid/other/repo";
    let o = fx.run(&["sync", "--root", fx.root_arg(), "--trust-origin", other]);
    assert!(
        stdout(&o).contains(&format!("granted: {other} grant-")),
        "{}\n{}",
        stdout(&o),
        stderr(&o)
    );
    fs::write(&release, "go").unwrap();
    let o = parked.wait_with_output().unwrap();
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_APPROVAL_REQUIRED"), "{}", stderr(&o));
    let g = fx.grants();
    assert!(g.contains(other), "the first grant was dropped: {g}");
    assert!(g.contains(&fx.origin()), "the second grant is missing: {g}");
    assert_eq!(
        fx.journal().matches("\"op\":\"grant-origin\"").count(),
        4,
        "{}",
        fx.journal()
    );
}

#[test]
fn a_dead_run_s_staging_directory_is_removed_by_the_next_writer() {
    let fx = Fx::new();
    let dead = fx.staging().join("4000000-1");
    fs::create_dir_all(dead.join("tree")).unwrap();
    fs::write(dead.join("tree/secret.txt"), "left behind\n").unwrap();
    let foreign = fx.staging().join("notes");
    fs::create_dir_all(&foreign).unwrap();
    // A review pass holds only the shared lock and removes nothing.
    let o = fx.preview();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(dead.exists(), "a preview removed a staging directory");
    // The approved run holds the writer lock and sweeps.
    let o = fx.sync(&digest_of(&o));
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(!dead.exists(), "the dead run's staging directory stayed");
    assert!(
        foreign.exists(),
        "an entry that is not a staging directory was removed"
    );
    assert_eq!(fx.staging_leftovers(), ["notes"]);
}

// ---- the composed run (DFM-63): configuration, packages, secrets, services -----------------

/// A module with one resource of each scope: a launch agent and the link that publishes its
/// definition, a Homebrew package and a 1Password secret.
const LIFE: &str = r#"schema = 1
id = "life"
platforms = ["macos", "linux"]
requires = []

[[resources]]
id = "agent-plist"
kind = "link"
adapter = "fs-link/v1"
target = "Library/LaunchAgents/org.example.agent.plist"
[resources.value]
source = "files/org.example.agent.plist"

[[resources]]
id = "agent"
kind = "service"
adapter = "launchd-agent/v1"
[resources.value]
label = "org.example.agent"
plist = "Library/LaunchAgents/org.example.agent.plist"

[[resources]]
id = "atuin"
kind = "package"
adapter = "homebrew/v1"
[resources.value]
name = "atuin"
update_policy = "rolling"
downgrade = "forbid"

[[resources]]
id = "token"
kind = "secret"
adapter = "op-template/v1"
target = ".config/example/personal.env"
[resources.value]
template = "files/personal.env.tpl"
account = "example-account"
mode = 0o600
"#;

const BUNDLE_LIFE: &str = r#"schema = 1
id = "t-base"
core = "modules/core/module.toml"

[modules]
extra = "modules/extra/module.toml"
life = "modules/life/module.toml"
"#;

const AGENT_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>org.example.agent</string>
	<key>ProgramArguments</key>
	<array>
		<string>/usr/bin/true</string>
	</array>
</dict>
</plist>
"#;

const AGENT_OP: &str = "life.agent@service";

/// `launchctl print` answers from `loaded` in launchd's report shape or exits 113;
/// `bootstrap` adds the plist's label with the resolved path of the plist, as launchd reports it,
/// `bootout` removes it (crates/cli/tests/services.rs keeps
/// the full look-alike).
const FAKE_LAUNCHCTL: &str = r#"#!/bin/sh
PATH=/usr/bin:/bin:$PATH
here=$(dirname "$0")
printf 'launchctl %s\n' "$*" >> "$here/../log"
db="$here/../loaded"
case "$1" in
  print)
    # `slow-print`: answer late, as an unloaded probe would under CPU load (DFM-87).
    [ -e "$here/../slow-print" ] && sleep 2
    label=${2##*/}
    line=$(grep "^$label " "$db" 2>/dev/null | head -1)
    if [ -z "$line" ]; then
      echo "Could not find service \"$label\" in domain for user gui: 501" >&2
      exit 113
    fi
    set -- $line
    printf 'gui/501/%s = {\n\tactive count = 0\n\tpath = %s\n\ttype = LaunchAgent\n\tstate = not running\n\n\tprogram = /usr/bin/true\n}\n' "$1" "$2"
    exit 0 ;;
  bootstrap)
    label=$(tr -d '\n\t' < "$3" | sed -n 's/.*<key>Label<\/key> *<string>\([^<]*\)<\/string>.*/\1/p')
    echo "$label $(readlink -f "$3")" >> "$db"; exit 0 ;;
  bootout)
    label=${2##*/}
    grep -v "^$label " "$db" > "$db.tmp" 2>/dev/null; mv "$db.tmp" "$db"; exit 0 ;;
  *) exit 64 ;;
esac
"#;

/// `brew services info|start|restart <name>` answers from `brew-<name>` (`started`: loaded and
/// running; anything else: installed, not loaded; no file: not installed), as
/// crates/cli/tests/services.rs keeps it. Every other command goes to the package look-alike.
const FAKE_BREW_WRAPPER: &str = r#"#!/bin/sh
PATH=/usr/bin:/bin:$PATH
here=$(dirname "$0")
[ "$1" = services ] || exec "$here/brew-packages" "$@"
printf 'brew %s\n' "$*" >> "$here/../log"
name=$3
st="$here/../brew-$name"
case "$2" in
  info)
    [ -e "$st" ] || { echo "Error: No available formula with the name \"$name\"." >&2; exit 1; }
    s=$(cat "$st")
    if [ "$s" = started ]; then b=true; else b=false; fi
    printf '[{"name":"%s","service_name":"sh.brew.%s","running":%s,"loaded":%s,"pid":null,"status":"%s"}]\n' "$name" "$name" "$b" "$b" "$s"
    exit 0 ;;
  start|restart) echo started > "$st"; exit 0 ;;
  *) exit 64 ;;
esac
"#;

/// A synced checkout whose profile also selects `life`, with `brew`, `op` and `launchctl`
/// look-alikes first on the provider path (git still comes from `/usr/bin`).
struct Life {
    fx: Fx,
    fake: TempDir,
}

impl Life {
    /// The `life` module is in the checkout and its configuration is published, so the agent's
    /// definition exists: every scope has work and none is blocked.
    fn new() -> Life {
        let l = Life::unpublished();
        let p = l.run(&["apply", "--root", l.fx.root_arg(), "--preview"]);
        assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
        let o = l.run(&["apply", "--root", l.fx.root_arg(), "-y", &digest_of(&p)]);
        assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
        assert!(
            l.fx.h("Library/LaunchAgents/org.example.agent.plist")
                .is_symlink()
        );
        l
    }

    /// The `life` module pushed upstream and pulled into the checkout, nothing published.
    fn unpublished() -> Life {
        let fx = Fx::new();
        let fake = TempDir::new("sync-providers");
        let bin = fake.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        for (name, body) in [
            ("brew", FAKE_BREW_WRAPPER),
            ("brew-packages", common::providers::FAKE_BREW),
            ("op", FAKE_OP),
            ("launchctl", FAKE_LAUNCHCTL),
        ] {
            let p = bin.join(name);
            fs::write(&p, body).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let l = Life { fx, fake };
        l.sign_in(true);
        let seed = &l.fx.upstream.seed;
        put(seed, "base/bundle.toml", BUNDLE_LIFE);
        put(seed, "base/modules/life/module.toml", LIFE);
        put(
            seed,
            "base/modules/life/files/org.example.agent.plist",
            AGENT_PLIST,
        );
        put(
            seed,
            "base/modules/life/files/personal.env.tpl",
            "TOKEN={{ op://vault/item/field }}\n",
        );
        put(
            seed,
            "profiles/t-01.toml",
            &common::PROFILE.replace("modules = [\"extra\"]", "modules = [\"extra\", \"life\"]"),
        );
        l.fx.upstream.push("add the life module");
        git(&l.fx.root, &["pull", "-q", "--ff-only", "origin", "main"]);
        l
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_env(&[], args)
    }

    fn run_env(&self, env: &[(&str, &str)], args: &[&str]) -> Output {
        self.command(env, args).output().unwrap()
    }

    fn command(&self, env: &[(&str, &str)], args: &[&str]) -> Command {
        let path = format!("{}:/usr/bin:/bin", self.fake.path().join("bin").display());
        let mut c = Command::new(BIN);
        c.env_clear()
            .envs(env.iter().copied())
            .env("DFM_PROVIDER_PATH", path)
            // No short DFM_SERVICE_TIMEOUT_SECS: a probe that outlives it under load blocks the
            // agent in one plan only, and the approved digest goes stale (DFM-87).
            .arg("--home")
            .arg(self.fx.home.path())
            .args(args);
        c
    }

    /// Adds a running brew service `bar` whose configuration file links to `files/barrc`, and
    /// syncs it, so every scope is current except the agent the caller unloads.
    fn with_bar(&self) {
        fs::write(self.fake.path().join("brew-bar"), "started").unwrap();
        self.push_module(
            &bar_module("barrc"),
            &[("barrc", "height=1\n"), ("barrc2", "height=2\n")],
            "add bar",
        );
        let o = self.approved(&[]);
        assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
        assert!(self.fx.h(".config/bar/barrc").is_symlink());
    }

    fn preview(&self, flags: &[&str]) -> Output {
        let mut a = vec!["sync", "--root", self.fx.root_arg(), "--preview", "--all"];
        a.extend_from_slice(flags);
        self.run(&a)
    }

    fn sync(&self, digest: &str, flags: &[&str]) -> Output {
        let mut a = vec!["sync", "--root", self.fx.root_arg(), "-y", digest];
        a.extend_from_slice(flags);
        self.run(&a)
    }

    /// `sync` without a digest, with the look-alikes.
    fn plain(&self, flags: &[&str]) -> Output {
        let mut a = vec!["sync", "--root", self.fx.root_arg()];
        a.extend_from_slice(flags);
        self.run(&a)
    }

    /// Preview, then sync with the previewed digest.
    fn approved(&self, flags: &[&str]) -> Output {
        let p = self.preview(flags);
        assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
        self.sync(&digest_of(&p), flags)
    }

    /// Sync with `digest`, and run `between` right before the operation `before` (the
    /// `apply-before-op-<id>` failpoint waits for it), after the operations it runs after.
    fn sync_pausing(
        &self,
        digest: &str,
        flags: &[&str],
        before: &str,
        between: impl FnOnce(),
    ) -> Output {
        let release = self.fake.path().join("release");
        let fp = format!("apply-before-op-{before}:wait-{}", release.display());
        let mut a = vec!["sync", "--root", self.fx.root_arg(), "-y", digest];
        a.extend_from_slice(flags);
        let run = self
            .command(&[("DFM_FAILPOINT", fp.as_str())], &a)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let reached = release.with_extension("reached");
        let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !reached.exists() {
            assert!(
                std::time::Instant::now() < end,
                "the failpoint was not reached"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        between();
        fs::write(&release, "").unwrap();
        run.wait_with_output().unwrap()
    }

    fn sign_in(&self, on: bool) {
        let m = self.fake.path().join("signed-in");
        if on {
            fs::write(m, "").unwrap();
        } else {
            let _ = fs::remove_file(m);
        }
    }

    fn mark(&self, name: &str) {
        fs::write(self.fake.path().join(name), "").unwrap();
    }

    fn log(&self) -> String {
        fs::read_to_string(self.fake.path().join("log")).unwrap_or_default()
    }

    /// Replaces `life`'s module upstream with `LIFE` plus `extra` resources, and adds `files`.
    fn push_module(&self, extra: &str, files: &[(&str, &str)], message: &str) {
        let seed = &self.fx.upstream.seed;
        put(
            seed,
            "base/modules/life/module.toml",
            &format!("{LIFE}{extra}"),
        );
        for (f, c) in files {
            put(seed, &format!("base/modules/life/files/{f}"), c);
        }
        self.fx.upstream.push(message);
    }

    /// A configuration change upstream: one more link.
    fn push_link(&self) {
        let seed = &self.fx.upstream.seed;
        put(
            seed,
            "base/modules/life/module.toml",
            &format!(
                "{LIFE}\n[[resources]]\nid = \"notes\"\nkind = \"link\"\nadapter = \"fs-link/v1\"\ntarget = \".config/life/notes\"\n[resources.value]\nsource = \"files/notes\"\n"
            ),
        );
        put(seed, "base/modules/life/files/notes", "notes\n");
        self.fx.upstream.push("add a link");
    }

    /// Points the HOME link `rel` at `name`, next to its current target, as another program
    /// would.
    fn relink(&self, rel: &str, name: &str) {
        let link = self.fx.h(rel);
        let target = fs::read_link(&link).unwrap();
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(target.with_file_name(name), &link).unwrap();
    }

    /// The `command` of each receipt, oldest first.
    fn receipt_commands(&self) -> Vec<String> {
        self.fx
            .receipt_docs()
            .iter()
            .map(|r| r["command"].as_str().unwrap().to_string())
            .collect()
    }
}

/// The byte offset of each needle in `hay`, which must hold all of them in this order.
fn in_order(hay: &str, needles: &[&str]) {
    let mut at = 0;
    for n in needles {
        match hay[at..].find(n) {
            Some(i) => at += i + n.len(),
            None => panic!("{n:?} is missing or out of order in\n{hay}"),
        }
    }
}

#[test]
fn sync_runs_configuration_packages_secrets_and_services_in_order_under_one_approval() {
    let l = Life::new();
    l.push_link();
    let before = l.receipt_commands();
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let s = stdout(&p);
    in_order(
        &s,
        &[
            "scope: config",
            "planned life.notes@.config/life/notes",
            "scope: packages",
            "planned life.atuin@package",
            "scope: secrets",
            "planned life.token@.config/example/personal.env",
            "scope: services",
            "planned life.agent@service",
            "plan digest: ",
        ],
    );
    // The preview lists each scope's own operations only, and writes nothing.
    assert!(!s.contains("not_in_scope"), "{s}");
    for effect in ["brew install", "op inject", "launchctl bootstrap"] {
        assert!(!l.log().contains(effect), "the preview ran {effect}");
    }
    assert!(!l.fx.h(".config/life/notes").exists());
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    in_order(
        &s,
        &[
            "published: src0 ",
            "  config: ok",
            "  packages: ok",
            "  secrets: ok",
            "  services: ok",
        ],
    );
    assert!(s.ends_with("result: ok\n"), "{s}");
    in_order(
        &l.log(),
        &["brew install", "op inject", "launchctl bootstrap"],
    );
    assert!(l.fx.h(".config/life/notes").is_symlink());
    assert_eq!(
        fs::read_to_string(l.fx.h(".config/example/personal.env")).unwrap(),
        "TOKEN=planted-value\n"
    );
    // One combined plan ran: one `sync` receipt, approved by the digest.
    let after = l.receipt_commands();
    assert_eq!(after[before.len()..], ["sync"]);
    for r in &l.fx.receipt_docs()[before.len()..] {
        assert_eq!(r["approval"]["kind"], "yes_plan", "{r}");
    }
}

#[test]
fn a_plain_sync_runs_every_scope_without_a_digest() {
    let l = Life::new();
    l.push_link();
    let before = l.receipt_commands();
    let o = l.plain(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    in_order(
        &s,
        &[
            "plan digest: ",
            "published: src0 ",
            "  config: ok",
            "  packages: ok",
            "  secrets: ok",
            "  services: ok",
        ],
    );
    assert!(s.ends_with("result: ok\n"), "{s}");
    in_order(
        &l.log(),
        &["brew install", "op inject", "launchctl bootstrap"],
    );
    assert!(l.fx.h(".config/life/notes").is_symlink());
    assert_eq!(l.receipt_commands()[before.len()..], ["sync"]);
    for r in &l.fx.receipt_docs()[before.len()..] {
        assert_eq!(r["approval"]["kind"], "unattended", "{r}");
    }
}

#[test]
fn a_packages_scope_after_the_configuration_scope_probes_once_per_plan() {
    let l = Life::new();
    l.push_link();
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let log = l.log();
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    // One package probe runs `brew ruby` once. The review, the plan under the sync lock and the
    // plan of the published tree each probe, and the engine probes once before the install.
    let probes = l.log()[log.len()..].matches("\nbrew ruby ").count();
    assert_eq!(probes, 4, "{}", l.log());
}

#[test]
fn sync_withholds_a_uv_source_switch_until_the_named_takeover_is_approved() {
    let l = Life::new();
    let receipt = l.fx.h(".local/share/uv/tools/sample-cli/uv-receipt.toml");
    fs::create_dir_all(receipt.parent().unwrap()).unwrap();
    let index = "[tool]\nrequirements = [{ name = 'sample-cli' }]\n";
    fs::write(&receipt, index).unwrap();
    let body = r#"#!/bin/sh
case "$*" in
    'tool list') echo 'sample-cli v1.0.0' ;;
    'tool install sample-cli @ git+https://example.org/sample@2.0.0')
        printf "[tool]\nrequirements = [{name='sample-cli', git='https://example.org/sample?rev=2.0.0'}]\n" > "$HOME/.local/share/uv/tools/sample-cli/uv-receipt.toml" ;;
    *) exit 64 ;;
esac
"#;
    let uv = l.fake.path().join("bin/uv");
    fs::write(&uv, body).unwrap();
    fs::set_permissions(&uv, fs::Permissions::from_mode(0o755)).unwrap();
    l.push_module(
        "\n[[resources]]\nid='sample'\nkind='package'\nadapter='uv-tool/v1'\n[resources.value]\nname='sample-cli'\nsource='git+https://example.org/sample@2.0.0'\n",
        &[],
        "add the sample tool",
    );
    let id = "life.sample@package";
    let withheld = l.plain(&["--no-upgrade"]);
    assert_eq!(
        code(&withheld),
        0,
        "{}\n{}",
        stdout(&withheld),
        stderr(&withheld)
    );
    assert!(stdout(&withheld).contains(&format!("withheld: {id} (needs --allow-adopt)")));
    assert_eq!(fs::read_to_string(&receipt).unwrap(), index);
    let approved = l.plain(&["--no-upgrade", "--allow-adopt", id]);
    assert_eq!(
        code(&approved),
        0,
        "{}\n{}",
        stdout(&approved),
        stderr(&approved)
    );
    assert!(fs::read_to_string(receipt).unwrap().contains("?rev=2.0.0"));
    assert!(l.fx.receipt_docs().iter().any(|r| {
        r["command"] == "sync"
            && r["approvals"]
                .as_array()
                .is_some_and(|v| v.iter().any(|a| a["how"] == "allow_adopt"))
    }));
}

#[test]
fn a_secret_takeover_is_withheld_while_the_rest_of_the_run_continues() {
    let l = Life::new();
    // A second secret, new, for another account.
    l.push_module(
        "\n[[resources]]\nid = \"other\"\nkind = \"secret\"\nadapter = \"op-template/v1\"\ntarget = \".config/example/other.env\"\n[resources.value]\ntemplate = \"files/personal.env.tpl\"\naccount = \"other-account\"\nmode = 0o600\n",
        &[],
        "add a second secret",
    );
    // The first secret's destination exists and the ledger does not record it: a takeover.
    let env = l.fx.h(".config/example/personal.env");
    fs::create_dir_all(env.parent().unwrap()).unwrap();
    fs::write(&env, "TOKEN=mine\n").unwrap();
    fs::set_permissions(&env, fs::Permissions::from_mode(0o600)).unwrap();
    // The takeover's account has no session; the new secret's account has one. The withheld
    // takeover is not rendered, so its account does not make the run skip the other secret.
    l.mark("signed-out-example-account");
    let id = "life.token@.config/example/personal.env";
    let warning = format!(
        "warning: secrets withheld: {id}. Fix: review each, then run dfm sync --allow-adopt '{id}'"
    );
    let o = l.plain(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    in_order(
        &s,
        &[
            &format!("withheld: {id} (needs --allow-adopt)"),
            "plan digest: ",
            "  packages: ok",
            "  secrets: ok",
            "  services: ok",
        ],
    );
    assert!(s.ends_with(&format!("result: ok\n{warning}\n")), "{s}");
    assert!(!s.contains("skipped"), "{s}");
    assert!(
        !l.log().contains("whoami --account example-account"),
        "{}",
        l.log()
    );
    assert_eq!(fs::read_to_string(&env).unwrap(), "TOKEN=mine\n");
    assert_eq!(
        fs::read_to_string(l.fx.h(".config/example/other.env")).unwrap(),
        "TOKEN=planted-value\n"
    );
    assert!(l.log().contains("launchctl bootstrap"), "{}", l.log());
    // With the flag and a session the takeover renders.
    fs::remove_file(l.fake.path().join("signed-out-example-account")).unwrap();
    let o = l.plain(&["--allow-adopt", id]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stdout(&o).contains("  secrets: ok"), "{}", stdout(&o));
    assert!(!stdout(&o).contains("warning:"), "{}", stdout(&o));
    assert_eq!(fs::read_to_string(&env).unwrap(), "TOKEN=planted-value\n");
}

#[test]
fn a_change_inside_a_withheld_operation_alone_is_stale() {
    let l = Life::new();
    // A secret takeover: withheld, and the only operation the change below touches.
    let env = l.fx.h(".config/example/personal.env");
    fs::create_dir_all(env.parent().unwrap()).unwrap();
    fs::write(&env, "TOKEN=mine\n").unwrap();
    fs::set_permissions(&env, fs::Permissions::from_mode(0o600)).unwrap();
    let release = l.fake.path().join("release-withheld");
    let point = format!("sync-before-lock:wait-{}", release.display());
    let parked = l
        .command(
            &[("DFM_FAILPOINT", &point)],
            &["sync", "--root", l.fx.root_arg()],
        )
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let reached = release.with_extension("reached");
    let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !reached.exists() {
        assert!(
            std::time::Instant::now() < end,
            "the failpoint was not reached"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // The takeover's `path:` precondition records the mode; it stays a withheld takeover, and
    // no operation that would run changes.
    fs::set_permissions(&env, fs::Permissions::from_mode(0o640)).unwrap();
    fs::write(&release, "go").unwrap();
    let o = parked.wait_with_output().unwrap();
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(
        stdout(&o).contains("withheld: life.token@.config/example/personal.env"),
        "{}",
        stdout(&o)
    );
    assert!(stderr(&o).contains("E_PLAN_STALE"), "{}", stderr(&o));
    for effect in ["brew install", "launchctl bootstrap", "op inject"] {
        assert!(!l.log().contains(effect), "the stale run ran {effect}");
    }
    assert_eq!(fs::read_to_string(&env).unwrap(), "TOKEN=mine\n");
}

#[test]
fn a_package_failure_leaves_the_later_scopes_not_started() {
    let l = Life::new();
    l.mark("fail");
    let o = l.approved(&[]);
    assert_eq!(code(&o), 1, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    in_order(
        &s,
        &[
            "  config: current",
            "  packages: failed",
            "  secrets: not_started",
            "  services: not_started",
            "result: failed",
        ],
    );
    assert!(l.log().contains("brew install"), "{}", l.log());
    for effect in ["op inject", "launchctl bootstrap"] {
        assert!(!l.log().contains(effect), "a later scope ran {effect}");
    }
    assert!(!l.fx.h(".config/example/personal.env").exists());
}

#[test]
fn a_slow_service_probe_on_the_approved_run_keeps_the_digest() {
    let l = Life::new();
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    // The approved run probes the agent late, within the bound: the plan and digest hold.
    l.mark("slow-print");
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stdout(&o).contains("  services: ok"), "{}", stdout(&o));
}

#[test]
fn secrets_without_a_session_are_skipped_and_the_warning_ends_stdout() {
    let l = Life::new();
    l.sign_in(false);
    let warning = "warning: secrets skipped, no 1Password session for example-account (op whoami exited 1; op signin exited 1): life.token. Fix: unlock 1Password, then run dfm sync or dfm secrets again";
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let s = stdout(&p);
    in_order(
        &s,
        &[
            "scope: secrets",
            "skipped: no session life.token",
            "scope: services",
        ],
    );
    assert!(s.ends_with(&format!("{warning}\n")), "{s}");
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    // One `op signin` per process: the preview's, then the run's review. The checks under the
    // lock and after publication only ask `op whoami` (DFM-90).
    let signins = l
        .log()
        .lines()
        .filter(|x| x.starts_with("op signin"))
        .count();
    assert_eq!(signins, 2, "{}", l.log());
    let s = stdout(&o);
    in_order(
        &s,
        &[
            "  packages: ok",
            "  secrets: skipped: no session (life.token)",
            "  services: ok",
            "result: ok\n",
        ],
    );
    assert!(s.ends_with(&format!("result: ok\n{warning}\n")), "{s}");
    assert!(!l.log().contains("op inject"), "{}", l.log());
    assert!(l.log().contains("launchctl bootstrap"), "{}", l.log());
    assert!(!l.fx.h(".config/example/personal.env").exists());
    // With a session the skipped secret renders. Afterwards its destination matches the
    // ledger: a run with nothing else new needs no approval and does not contact the vault.
    l.sign_in(true);
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stdout(&o).contains("  secrets: ok"), "{}", stdout(&o));
    l.sign_in(false);
    let log = l.log();
    let o = l.run(&["sync", "--root", l.fx.root_arg()]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  secrets: current, not rendered again"), "{s}");
    assert!(s.ends_with("result: ok\n"), "{s}");
    assert!(!l.log()[log.len()..].contains("op "), "{}", l.log());
}

#[test]
fn the_sync_digest_changes_when_only_the_package_plan_changes() {
    let l = Life::new();
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let first = digest_of(&p);
    // Install the package behind the manager's back: the sources, the configuration, the
    // secrets and the services are as they were.
    let keg = l.fake.path().join("Cellar/atuin/1.0.0");
    fs::create_dir_all(&keg).unwrap();
    fs::write(
        keg.join("INSTALL_RECEIPT.json"),
        r#"{"source":{"tap":"homebrew/core"}}"#,
    )
    .unwrap();
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    assert!(
        stdout(&p).contains("current life.atuin@package"),
        "{}",
        stdout(&p)
    );
    assert_ne!(digest_of(&p), first);
    let o = l.sync(&first, &[]);
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_PLAN_STALE"), "{}", stderr(&o));
    assert!(!l.log().contains("op inject"), "{}", l.log());
}

#[test]
fn a_repeat_sync_with_nothing_new_in_any_scope_is_a_no_op() {
    let l = Life::new();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let (receipts, log) = (l.receipt_commands(), l.log());
    let o = l.run(&["sync", "--root", l.fx.root_arg()]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("nothing to change: no approval needed"), "{s}");
    assert!(s.contains("  secrets: current, not rendered again"), "{s}");
    // Nothing was skipped, so no warning.
    assert!(
        s.ends_with("result: ok\n") && !s.contains("warning:"),
        "{s}"
    );
    let new = &l.log()[log.len()..];
    for effect in ["brew install", "op ", "launchctl bootstrap"] {
        assert!(!new.contains(effect), "a no-op sync ran {effect}:\n{new}");
    }
    // An approved repeat publishes nothing and writes nothing. Only the secret is rendered
    // again, because the plan cannot tell its result before the render; the result is equal.
    let log = l.log();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("published: src0 current at"), "{s}");
    in_order(
        &s,
        &[
            "  config: current",
            "  packages: current",
            "  secrets: ok",
            "  services: current",
        ],
    );
    assert!(
        s.contains("current life.token@.config/example/personal.env"),
        "{s}"
    );
    assert_eq!(
        l.receipt_commands(),
        receipts,
        "a no-op sync wrote a receipt"
    );
    let new = &l.log()[log.len()..];
    for effect in ["brew install", "launchctl bootstrap"] {
        assert!(!new.contains(effect), "a no-op sync ran {effect}:\n{new}");
    }
}

#[test]
fn a_changed_secret_mode_is_not_a_no_op() {
    let l = Life::new();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    // A local commit declares a stricter mode; the sources stay current (ahead of the ref).
    git(&l.fx.root, &["checkout", "-q", "-b", "topic"]);
    put(
        &l.fx.root,
        "base/modules/life/module.toml",
        &LIFE.replace("mode = 0o600", "mode = 0o400"),
    );
    git(&l.fx.root, &["commit", "-q", "-am", "stricter secret mode"]);
    // The observed mode (0600) is not the declared one (0400): the plan can see the change,
    // so a plain sync renders the secret instead of ending as a no-op.
    let o = l.plain(&[]);
    let s = stdout(&o);
    assert_eq!(code(&o), 0, "{s}\n{}", stderr(&o));
    assert!(!s.contains("nothing to change: no approval needed"), "{s}");
    assert!(s.contains("  secrets: ok"), "{s}");
    let mode = fs::metadata(l.fx.h(".config/example/personal.env"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o400);
}

#[test]
fn restart_is_forwarded_to_the_services_scope_and_runs_only_when_named() {
    let l = Life::new();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let o = l.preview(&["--restart", "nope"]);
    assert_eq!(code(&o), 2, "{}\n{}", stdout(&o), stderr(&o));
    // A plain run never restarts a running service on its own.
    let o = l.plain(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(!l.log().contains("launchctl bootout"), "{}", l.log());
    // --restart is the approval: no --allow-disruptive flag is needed.
    let flags = ["--restart", "life.agent"];
    let p = l.preview(&flags);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    // The digest covers the restart: without it the approval is stale.
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_PLAN_STALE"), "{}", stderr(&o));
    assert!(!l.log().contains("launchctl bootout"), "{}", l.log());
    let o = l.plain(&flags);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    in_order(&l.log(), &["launchctl bootout", "launchctl bootstrap"]);
    assert!(stdout(&o).contains("  services: ok"), "{}", stdout(&o));
}

#[test]
fn a_service_whose_definition_the_same_run_publishes_is_planned_not_blocked() {
    // The agent's definition is not published yet: the configuration scope publishes it, and
    // the services scope starts the agent in the same run.
    let l = Life::unpublished();
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let s = stdout(&p);
    in_order(
        &s,
        &[
            "scope: config",
            "planned life.agent-plist@Library/LaunchAgents/org.example.agent.plist",
            "scope: services",
            "planned life.agent@service [life] start life.agent after the configuration scope publishes Library/LaunchAgents/org.example.agent.plist (life.agent-plist@Library/LaunchAgents/org.example.agent.plist)",
        ],
    );
    assert!(!s.contains("blocked"), "{s}");
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    in_order(
        &stdout(&o),
        &[
            "  config: ok",
            "  packages: ok",
            "  secrets: ok",
            "  services: ok",
            "result: ok",
        ],
    );
    assert!(l.log().contains("launchctl bootstrap"), "{}", l.log());
    assert_eq!(l.receipt_commands(), ["sync"]);
}

#[test]
fn a_deferred_definition_another_program_retargets_after_the_configuration_scope_is_stale() {
    let l = Life::unpublished();
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    // Another program points the published definition link at a plist that runs another
    // program, before the services scope plans again.
    let other = l.fake.path().join("other.plist");
    fs::write(
        &other,
        AGENT_PLIST.replace("/usr/bin/true", "/usr/bin/false"),
    )
    .unwrap();
    let rel = "Library/LaunchAgents/org.example.agent.plist";
    let o = l.sync_pausing(&digest_of(&p), &[], AGENT_OP, || {
        fs::remove_file(l.fx.h(rel)).unwrap();
        std::os::unix::fs::symlink(&other, l.fx.h(rel)).unwrap();
    });
    assert_eq!(code(&o), 1, "{}\n{}", stdout(&o), stderr(&o));
    in_order(
        &stdout(&o),
        &[
            "  config: ok",
            "  services: failed (E_PLAN_STALE)",
            "result: failed",
        ],
    );
    assert!(!l.log().contains("launchctl bootstrap"), "{}", l.log());
}

#[test]
fn a_blocked_services_plan_does_not_stop_the_other_scopes_and_is_warned_last() {
    let l = Life::new();
    // launchd holds the label from another definition: a blocker the run cannot clear.
    fs::write(
        l.fake.path().join("loaded"),
        "org.example.agent /tmp/elsewhere.plist\n",
    )
    .unwrap();
    l.push_link();
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    in_order(
        &stdout(&p),
        &[
            "scope: services",
            "blocked life.agent@service",
            "blocked: this scope does not run: life.agent@service E_CONFLICT",
            "plan digest: ",
            "warning: services blocked: life.agent@service E_CONFLICT. Fix: ",
        ],
    );
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    in_order(
        &s,
        &[
            "  config: ok",
            "  packages: ok",
            "  secrets: ok",
            "  services: blocked (life.agent@service E_CONFLICT)",
            "result: ok\nwarning: services blocked: life.agent@service E_CONFLICT. Fix: unload it by hand",
        ],
    );
    assert_eq!(
        s.lines().last().unwrap(),
        s.lines()
            .find(|l| l.starts_with("warning: services"))
            .unwrap(),
        "{s}"
    );
    assert!(l.fx.h(".config/life/notes").is_symlink());
    assert!(!l.log().contains("launchctl bootstrap"), "{}", l.log());
}

#[test]
fn an_edited_definition_is_reviewed_from_staging_and_its_restart_runs() {
    let l = Life::new();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    // Upstream changes the program of the loaded agent; the owner asks for the restart that
    // loads it.
    put(
        &l.fx.upstream.seed,
        "base/modules/life/files/org.example.agent.plist",
        &AGENT_PLIST.replace("/usr/bin/true", "/usr/bin/false"),
    );
    l.fx.upstream.push("the agent runs another program");
    let flags = ["--restart", "life.agent", "--allow-disruptive", AGENT_OP];
    let p = l.preview(&flags);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let s = stdout(&p);
    assert!(s.contains("the definition runs /usr/bin/false"), "{s}");
    assert!(!s.contains("the definition runs /usr/bin/true"), "{s}");
    let o = l.sync(&digest_of(&p), &flags);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stdout(&o).contains("  services: ok"), "{}", stdout(&o));
    in_order(&l.log(), &["launchctl bootout", "launchctl bootstrap"]);
}

#[test]
fn a_generated_definition_the_configuration_changes_is_reviewed_from_its_new_bytes() {
    // The agent's definition is a generated file (`text-fragments/v1`), not a link: the review
    // reads the bytes the configuration scope will write, not the old HOME file.
    let l = Life::unpublished();
    let generated = LIFE.replace(
        "kind = \"link\"\nadapter = \"fs-link/v1\"\ntarget = \"Library/LaunchAgents/org.example.agent.plist\"\n[resources.value]\nsource = \"files/org.example.agent.plist\"",
        "kind = \"assemble\"\nadapter = \"text-fragments/v1\"\ntarget = \"Library/LaunchAgents/org.example.agent.plist\"\n[resources.value]\nbody = \"files/org.example.agent.plist\"\nfragments_dir = \".config/agent\"\npattern = \"*.frag\"\nseparator = \"\\n\"",
    );
    assert_ne!(generated, LIFE);
    let seed = &l.fx.upstream.seed;
    put(seed, "base/modules/life/module.toml", &generated);
    l.fx.upstream.push("generate the agent definition");
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let plist = l.fx.h("Library/LaunchAgents/org.example.agent.plist");
    assert!(plist.is_file() && !plist.is_symlink());
    assert!(l.log().contains("launchctl bootstrap"), "{}", l.log());
    // Upstream changes the program; the owner asks for the restart that loads it.
    put(
        seed,
        "base/modules/life/files/org.example.agent.plist",
        &AGENT_PLIST.replace("/usr/bin/true", "/usr/bin/false"),
    );
    l.fx.upstream.push("the agent runs another program");
    let flags = ["--restart", "life.agent", "--allow-disruptive", AGENT_OP];
    let p = l.preview(&flags);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let s = stdout(&p);
    assert!(s.contains("the definition runs /usr/bin/false"), "{s}");
    assert!(!s.contains("the definition runs /usr/bin/true"), "{s}");
    let log = l.log();
    let o = l.sync(&digest_of(&p), &flags);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(!s.contains("E_PLAN_STALE"), "{s}");
    in_order(&s, &["  config: ok", "  services: ok", "result: ok"]);
    assert!(
        fs::read_to_string(&plist)
            .unwrap()
            .contains("/usr/bin/false")
    );
    in_order(
        &l.log()[log.len()..],
        &["launchctl bootout", "launchctl bootstrap"],
    );
}

/// A brew service `bar` and the link of its configuration file to `files/<source>`.
/// A file the configuration part writes and a service reads is checked by what that operation
/// left there, not by an observed state (a hash or a size): the bytes it published. Another
/// hand that rewrites the file in between stops the service before it loads it.
#[test]
fn a_generated_definition_another_hand_rewrites_after_the_configuration_part_is_stale() {
    let l = Life::unpublished();
    let seed = &l.fx.upstream.seed;
    put(seed, "base/modules/life/module.toml", &generated_life());
    l.fx.upstream.push("generate the agent definition");
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    put(
        seed,
        "base/modules/life/files/org.example.agent.plist",
        &AGENT_PLIST.replace("/usr/bin/true", "/usr/bin/false"),
    );
    l.fx.upstream.push("the agent runs another program");
    let flags = ["--restart", "life.agent"];
    let p = l.preview(&flags);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let plist = l.fx.h("Library/LaunchAgents/org.example.agent.plist");
    let log = l.log();
    // Same size, other bytes: only the content tells them apart.
    let o = l.sync_pausing(&digest_of(&p), &flags, AGENT_OP, || {
        let now = fs::read_to_string(&plist).unwrap();
        fs::write(&plist, now.replace("/usr/bin/false", "/usr/bin/fals_")).unwrap();
    });
    assert_eq!(code(&o), 1, "{}\n{}", stdout(&o), stderr(&o));
    in_order(
        &stdout(&o),
        &[
            "  config: ok",
            "  services: failed (E_PLAN_STALE)",
            "result: failed",
        ],
    );
    assert!(
        stdout(&o).contains(
            "is not what life.agent-plist@Library/LaunchAgents/org.example.agent.plist published"
        ),
        "{}",
        stdout(&o)
    );
    assert!(
        !l.log()[log.len()..].contains("launchctl boot"),
        "{}",
        l.log()
    );
}

fn bar_module(source: &str) -> String {
    format!(
        "\n[[resources]]\nid = \"barrc\"\nkind = \"link\"\nadapter = \"fs-link/v1\"\ntarget = \".config/bar/barrc\"\n[resources.value]\nsource = \"files/{source}\"\n\n[[resources]]\nid = \"bar\"\nkind = \"service\"\nadapter = \"brew-service/v1\"\n[resources.value]\nname = \"bar\"\nconfig = [\".config/bar/barrc\"]\n"
    )
}

#[test]
fn a_service_with_a_second_missing_config_file_the_configuration_does_not_publish_is_blocked() {
    let l = Life::new();
    fs::write(l.fake.path().join("brew-bar"), "stopped").unwrap();
    // bar reads two config files; the configuration scope publishes only the first, and
    // nothing publishes the second.
    let module = bar_module("barrc").replace(
        "config = [\".config/bar/barrc\"]",
        "config = [\".config/bar/barrc\", \".config/bar/barrc2\"]",
    );
    l.push_module(&module, &[("barrc", "height=1\n")], "bar reads two files");
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    in_order(
        &stdout(&p),
        &[
            "planned life.barrc@.config/bar/barrc",
            "scope: services",
            "blocked: this scope does not run: ",
            "warning: services blocked: ",
        ],
    );
    let s = stdout(&p);
    assert!(
        s.contains(".config/bar/barrc2, which is not published"),
        "{s}"
    );
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    in_order(
        &s,
        &[
            "  config: ok",
            "  services: blocked (",
            "result: ok\nwarning: services blocked: ",
        ],
    );
    assert!(!s.contains("E_PLAN_STALE"), "{s}");
    assert!(l.fx.h(".config/bar/barrc").is_symlink());
    assert!(!l.log().contains("brew services start"), "{}", l.log());
}

/// A new agent whose staged definition `plist` the review must refuse: the preview blocks the
/// services scope with `why`, and the sync publishes the configuration and ends with a warning,
/// not with a stale services plan after publication.
fn a_new_agent_with_a_bad_staged_definition_is_blocked_in_the_review(plist: &str, why: &str) {
    let l = Life::unpublished();
    put(
        &l.fx.upstream.seed,
        "base/modules/life/files/org.example.agent.plist",
        plist,
    );
    l.fx.upstream.push("a bad agent definition");
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let s = stdout(&p);
    in_order(
        &s,
        &[
            "planned life.agent-plist@Library/LaunchAgents/org.example.agent.plist",
            "scope: services",
            "blocked life.agent@service",
            "blocked: this scope does not run: life.agent@service E_CONFLICT, life.agent@service E_MANIFEST_INVALID",
            "warning: services blocked: ",
        ],
    );
    assert!(s.contains(why), "{s}");
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    in_order(
        &s,
        &[
            "  config: ok",
            "  services: blocked (",
            "result: ok\nwarning: services blocked: ",
        ],
    );
    assert!(!s.contains("E_PLAN_STALE"), "{s}");
    assert!(
        l.fx.h("Library/LaunchAgents/org.example.agent.plist")
            .is_symlink()
    );
    assert!(!l.log().contains("launchctl bootstrap"), "{}", l.log());
}

#[test]
fn a_new_agent_whose_staged_definition_declares_another_label_is_blocked_in_the_review() {
    a_new_agent_with_a_bad_staged_definition_is_blocked_in_the_review(
        &AGENT_PLIST.replace(
            "<string>org.example.agent</string>",
            "<string>org.example.other</string>",
        ),
        "declares another label than org.example.agent",
    );
}

#[test]
fn a_new_agent_whose_staged_definition_is_not_xml_is_blocked_in_the_review() {
    a_new_agent_with_a_bad_staged_definition_is_blocked_in_the_review(
        &AGENT_PLIST.replace("</dict>", "</dct>"),
        "is not an XML property list the adapter reads",
    );
}

#[test]
fn a_brew_service_without_its_formula_is_blocked_even_when_the_configuration_publishes_its_file() {
    // The formula bar is not installed and no package operation installs it; the configuration
    // scope publishes bar's config file. Publishing the file does not unblock bar.
    let l = Life::new();
    l.push_module(&bar_module("barrc"), &[("barrc", "height=1\n")], "add bar");
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let s = stdout(&p);
    in_order(
        &s,
        &[
            "planned life.barrc@.config/bar/barrc",
            "scope: services",
            "blocked life.bar@service",
            "blocked: this scope does not run: ",
            "warning: services blocked: ",
        ],
    );
    assert!(
        s.contains(".config/bar/barrc, which is not published"),
        "{s}"
    );
    assert!(s.contains("the formula bar is not installed"), "{s}");
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    in_order(
        &s,
        &[
            "  config: ok",
            "  services: blocked (",
            "result: ok\nwarning: services blocked: ",
        ],
    );
    assert!(!s.contains("E_PLAN_STALE"), "{s}");
    assert!(l.fx.h(".config/bar/barrc").is_symlink());
    assert!(!l.log().contains("brew services start"), "{}", l.log());
}

#[test]
fn a_service_config_file_the_configuration_scope_rewrites_does_not_make_services_stale() {
    let l = Life::new();
    l.with_bar();
    // The configuration scope now points bar's config file elsewhere, and the agent is not
    // loaded: the services scope runs with a changed `path:` precondition of another service.
    l.push_module(&bar_module("barrc2"), &[], "bar reads barrc2");
    fs::write(l.fake.path().join("loaded"), "").unwrap();
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    in_order(
        &stdout(&p),
        &[
            "planned life.barrc@.config/bar/barrc",
            "planned life.agent@service",
        ],
    );
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    in_order(
        &stdout(&o),
        &["  config: ok", "  services: ok", "result: ok"],
    );
    assert!(
        fs::read_link(l.fx.h(".config/bar/barrc"))
            .unwrap()
            .ends_with("barrc2")
    );
    assert!(l.log().contains("launchctl bootstrap"), "{}", l.log());
}

#[test]
fn a_service_precondition_on_a_path_the_configuration_did_not_write_stays_stale() {
    let l = Life::new();
    l.with_bar();
    // The configuration scope writes another file; bar's config file is not in its plan.
    l.push_module(
        &format!(
            "{}\n[[resources]]\nid = \"notes\"\nkind = \"link\"\nadapter = \"fs-link/v1\"\ntarget = \".config/life/notes\"\n[resources.value]\nsource = \"files/notes\"\n",
            bar_module("barrc")
        ),
        &[("notes", "notes\n")],
        "add a link",
    );
    // The owner asks for bar's restart: the services part acts on bar.
    let flags = ["--restart", "life.bar"];
    let p = l.preview(&flags);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    assert!(
        stdout(&p).contains("current life.barrc@.config/bar/barrc"),
        "{}",
        stdout(&p)
    );
    let log = l.log();
    // After the configuration part, bar's config file changes by another hand.
    let o = l.sync_pausing(&digest_of(&p), &flags, "life.bar@service", || {
        l.relink(".config/bar/barrc", "barrc2")
    });
    assert_eq!(code(&o), 1, "{}\n{}", stdout(&o), stderr(&o));
    in_order(
        &stdout(&o),
        &[
            "  config: ok",
            "  services: failed (E_PLAN_STALE)",
            "result: failed",
        ],
    );
    let new = &l.log()[log.len()..];
    assert!(!new.contains("brew services restart"), "{new}");
}

#[test]
fn a_service_config_link_another_program_retargets_after_the_configuration_scope_is_stale() {
    let l = Life::new();
    l.with_bar();
    // The configuration scope points bar's config file at barrc2; then another program points
    // it at barrc3, before the services scope plans again.
    l.push_module(
        &bar_module("barrc2"),
        &[("barrc3", "height=3\n")],
        "bar reads barrc2",
    );
    // The owner asks for the restart that makes bar read barrc2.
    let flags = ["--restart", "life.bar"];
    let p = l.preview(&flags);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let log = l.log();
    let o = l.sync_pausing(&digest_of(&p), &flags, "life.bar@service", || {
        l.relink(".config/bar/barrc", "barrc3")
    });
    assert_eq!(code(&o), 1, "{}\n{}", stdout(&o), stderr(&o));
    in_order(
        &stdout(&o),
        &[
            "  config: ok",
            "  services: failed (E_PLAN_STALE)",
            "result: failed",
        ],
    );
    let new = &l.log()[log.len()..];
    assert!(!new.contains("brew services restart"), "{new}");
    assert!(!new.contains("brew services start"), "{new}");
    assert!(!new.contains("launchctl bootstrap"), "{new}");
}

#[test]
fn a_directory_the_configuration_scope_creates_for_a_new_secret_does_not_make_secrets_stale() {
    let l = Life::new();
    assert!(!l.fx.h(".config/example").exists());
    // A new link in the directory of the secret that was never rendered: the configuration and
    // the secret both need .config/example, and the one plan creates it once, in the
    // configuration part, before both.
    l.push_module(
        "\n[[resources]]\nid = \"exconf\"\nkind = \"link\"\nadapter = \"fs-link/v1\"\ntarget = \".config/example/config\"\n[resources.value]\nsource = \"files/exconf\"\n",
        &[("exconf", "conf\n")],
        "add a link next to the secret",
    );
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    in_order(
        &stdout(&p),
        &[
            "scope: config",
            "planned mkdir@.config/example",
            "scope: secrets",
            "    after: mkdir@.config/example",
            "scope: services",
        ],
    );
    let s = stdout(&p);
    let secrets = &s[s.find("scope: secrets").unwrap()..s.find("scope: services").unwrap()];
    assert!(!secrets.contains("planned mkdir@"), "{s}");
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    in_order(
        &stdout(&o),
        &[
            "  config: ok",
            "  packages: ok",
            "  secrets: ok",
            "  services: ok",
            "result: ok",
        ],
    );
    assert_eq!(
        fs::read_to_string(l.fx.h(".config/example/personal.env")).unwrap(),
        "TOKEN=planted-value\n"
    );
}

#[test]
fn a_deferred_service_named_by_restart_is_reviewed_and_run_as_a_restart() {
    let l = Life::new();
    l.with_bar();
    // The running bar now also reads a file that only this run publishes: its operation is
    // deferred, and the owner asks for the restart that makes bar read it.
    let module = format!(
        "{}\n[[resources]]\nid = \"barextra\"\nkind = \"link\"\nadapter = \"fs-link/v1\"\ntarget = \".config/bar/extra\"\n[resources.value]\nsource = \"files/barextra\"\n",
        bar_module("barrc").replace(
            "config = [\".config/bar/barrc\"]",
            "config = [\".config/bar/barrc\", \".config/bar/extra\"]"
        )
    );
    l.push_module(&module, &[("barextra", "width=1\n")], "bar reads extra");
    const BAR_OP: &str = "life.bar@service";
    // The `--restart` id approves the deferred restart: the preview asks for no other flag.
    let p = l.preview(&["--restart", "life.bar"]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    assert!(!stdout(&p).contains("--allow-disruptive"), "{}", stdout(&p));
    in_order(
        &stdout(&p),
        &[
            "planned life.barextra@.config/bar/extra",
            "planned life.bar@service [life] restart life.bar on request (--restart) after the configuration scope publishes .config/bar/extra",
        ],
    );
    // An explicit approval of the deferred restart is still accepted.
    let flags = ["--restart", "life.bar", "--allow-disruptive", BAR_OP];
    let e = l.preview(&flags);
    assert_eq!(code(&e), 0, "{}\n{}", stdout(&e), stderr(&e));
    assert_eq!(digest_of(&e), digest_of(&p));
    assert!(!l.fx.h(".config/bar/extra").exists());
    let log = l.log();
    let o = l.plain(&["--restart", "life.bar"]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    in_order(
        &stdout(&o),
        &["  config: ok", "  services: ok", "result: ok"],
    );
    assert!(l.fx.h(".config/bar/extra").is_symlink());
    assert!(
        l.log()[log.len()..].contains("brew services restart bar"),
        "{}",
        l.log()
    );
}

#[test]
fn a_deferred_start_preview_does_not_approve_a_restart_of_that_service() {
    let l = Life::new();
    l.with_bar();
    let module = format!(
        "{}\n[[resources]]\nid = \"barextra\"\nkind = \"link\"\nadapter = \"fs-link/v1\"\ntarget = \".config/bar/extra\"\n[resources.value]\nsource = \"files/barextra\"\n",
        bar_module("barrc").replace(
            "config = [\".config/bar/barrc\"]",
            "config = [\".config/bar/barrc\", \".config/bar/extra\"]"
        )
    );
    l.push_module(&module, &[("barextra", "width=1\n")], "bar reads extra");
    // The preview reviews bar's deferred operation as a start: its digest does not approve
    // the restart that the same flags plus `--restart` would review.
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let log = l.log();
    let flags = [
        "--restart",
        "life.bar",
        "--allow-disruptive",
        "life.bar@service",
    ];
    let o = l.sync(&digest_of(&p), &flags);
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_PLAN_STALE"), "{}", stderr(&o));
    assert!(!l.fx.h(".config/bar/extra").exists());
    assert!(
        !l.log()[log.len()..].contains("brew services restart bar"),
        "{}",
        l.log()
    );
}

#[test]
fn a_new_agent_declared_in_another_case_than_its_link_starts_in_the_same_sync() {
    // The agent declares its definition in another case than the link that publishes it,
    // which the case-insensitive file system resolves to the same file.
    let l = Life::unpublished();
    let seed = &l.fx.upstream.seed;
    put(
        seed,
        "base/modules/life/module.toml",
        &LIFE.replace(
            "plist = \"Library/LaunchAgents/org.example.agent.plist\"",
            "plist = \"Library/LaunchAgents/Org.Example.Agent.plist\"",
        ),
    );
    l.fx.upstream.push("declare the definition in another case");
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    assert!(!stdout(&p).contains("blocked"), "{}", stdout(&p));
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    in_order(
        &stdout(&o),
        &["  config: ok", "  services: ok", "result: ok"],
    );
    assert!(l.log().contains("launchctl bootstrap"), "{}", l.log());
}

#[test]
fn a_definition_link_the_configuration_retargets_is_reviewed_from_its_new_target() {
    let l = Life::new();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    // Upstream points the loaded agent's definition link at another source file, which runs
    // another program. Both source files stay present.
    let seed = &l.fx.upstream.seed;
    put(
        seed,
        "base/modules/life/module.toml",
        &LIFE.replace(
            "source = \"files/org.example.agent.plist\"",
            "source = \"files/agent2.plist\"",
        ),
    );
    put(
        seed,
        "base/modules/life/files/agent2.plist",
        &AGENT_PLIST.replace("/usr/bin/true", "/usr/bin/false"),
    );
    l.fx.upstream
        .push("the agent link points at another definition");
    let flags = ["--restart", "life.agent", "--allow-disruptive", AGENT_OP];
    let p = l.preview(&flags);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let s = stdout(&p);
    assert!(s.contains("the definition runs /usr/bin/false"), "{s}");
    assert!(!s.contains("the definition runs /usr/bin/true"), "{s}");
    let o = l.sync(&digest_of(&p), &flags);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    in_order(
        &stdout(&o),
        &["  config: ok", "  services: ok", "result: ok"],
    );
    in_order(&l.log(), &["launchctl bootout", "launchctl bootstrap"]);
    // The launcher now holds the new definition, so the next sync has nothing to do.
    let loaded = fs::read_to_string(l.fake.path().join("loaded")).unwrap();
    assert!(loaded.ends_with("/agent2.plist\n"), "{loaded}");
    let o = l.run(&["sync", "--root", l.fx.root_arg(), "--preview"]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(!stdout(&o).contains("blocked"), "{}", stdout(&o));
}

#[test]
fn a_retargeted_definition_declared_in_another_case_is_reviewed_from_its_new_target() {
    let l = Life::new();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    // The service declares its definition in another case than the link's target, which the
    // case-insensitive file system resolves to the same file.
    let seed = &l.fx.upstream.seed;
    put(
        seed,
        "base/modules/life/module.toml",
        &LIFE
            .replace(
                "source = \"files/org.example.agent.plist\"",
                "source = \"files/agent2.plist\"",
            )
            .replace(
                "plist = \"Library/LaunchAgents/org.example.agent.plist\"",
                "plist = \"Library/LaunchAgents/Org.Example.Agent.plist\"",
            ),
    );
    put(
        seed,
        "base/modules/life/files/agent2.plist",
        &AGENT_PLIST.replace("/usr/bin/true", "/usr/bin/false"),
    );
    l.fx.upstream
        .push("the agent link points at another definition");
    let flags = ["--restart", "life.agent", "--allow-disruptive", AGENT_OP];
    let p = l.preview(&flags);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let s = stdout(&p);
    assert!(s.contains("the definition runs /usr/bin/false"), "{s}");
    assert!(!s.contains("the definition runs /usr/bin/true"), "{s}");
    let o = l.sync(&digest_of(&p), &flags);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    in_order(
        &stdout(&o),
        &["  config: ok", "  services: ok", "result: ok"],
    );
    in_order(&l.log(), &["launchctl bootout", "launchctl bootstrap"]);
    let loaded = fs::read_to_string(l.fake.path().join("loaded")).unwrap();
    assert!(loaded.ends_with("/agent2.plist\n"), "{loaded}");
}

#[test]
fn an_agent_loaded_from_the_definition_before_a_retarget_stays_the_managers() {
    let l = Life::new();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let db = l.fake.path().join("loaded");
    let old = fs::read_to_string(&db).unwrap();
    // Upstream points the definition link at another source file; the owner does not restart.
    let seed = &l.fx.upstream.seed;
    put(
        seed,
        "base/modules/life/module.toml",
        &LIFE.replace(
            "source = \"files/org.example.agent.plist\"",
            "source = \"files/agent2.plist\"",
        ),
    );
    put(
        seed,
        "base/modules/life/files/agent2.plist",
        &AGENT_PLIST.replace("/usr/bin/true", "/usr/bin/false"),
    );
    l.fx.upstream
        .push("the agent link points at another definition");
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    // launchd still reports the file the link resolved to before.
    assert_eq!(fs::read_to_string(&db).unwrap(), old);
    // The next sync and a standalone services run are not blocked by that load.
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    assert!(!stdout(&p).contains("blocked"), "{}", stdout(&p));
    let s = l.run(&["services", "--root", l.fx.root_arg(), "--preview"]);
    assert_eq!(code(&s), 0, "{}\n{}", stdout(&s), stderr(&s));
    assert!(!stdout(&s).contains("blocked"), "{}", stdout(&s));
    // A requested restart loads the new definition.
    let o = l.approved(&["--restart", "life.agent", "--allow-disruptive", AGENT_OP]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let loaded = fs::read_to_string(&db).unwrap();
    assert!(loaded.ends_with("/agent2.plist\n"), "{loaded}");
    // A load from a file outside the checkout root stays foreign.
    let copy = l.fake.path().join("agent2.plist");
    fs::write(&copy, AGENT_PLIST).unwrap();
    let copy = fs::canonicalize(copy).unwrap();
    fs::write(&db, format!("org.example.agent {}\n", copy.display())).unwrap();
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    assert!(
        stdout(&p).contains("blocked life.agent@service"),
        "{}",
        stdout(&p)
    );
}

#[test]
fn a_session_that_ends_before_the_secrets_scope_names_dfm_secrets_as_the_fix() {
    let l = Life::new();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    // A template change is a re-render: the review does not ask the vault, the scope does.
    put(
        &l.fx.upstream.seed,
        "base/modules/life/files/personal.env.tpl",
        "TOKEN={{ op://vault/item/field }}\nMORE=1\n",
    );
    l.fx.upstream.push("the template changes");
    l.sign_in(false);
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(
        s.contains("  secrets: skipped: no session (life.token)"),
        "{s}"
    );
    assert!(
        s.ends_with("result: ok\nwarning: secrets skipped, no 1Password session for example-account (op whoami exited 1; op signin exited 1): life.token. Fix: unlock 1Password, then run dfm secrets, which renders them\n"),
        "{s}"
    );
    assert_eq!(
        fs::read_to_string(l.fx.h(".config/example/personal.env")).unwrap(),
        "TOKEN=planted-value\n"
    );
    // A plain sync now has nothing to approve; `dfm secrets` renders the change.
    l.sign_in(true);
    let p = l.run(&["secrets", "--root", l.fx.root_arg(), "--preview"]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let o = l.run(&["secrets", "--root", l.fx.root_arg(), "-y", &digest_of(&p)]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert_eq!(
        fs::read_to_string(l.fx.h(".config/example/personal.env")).unwrap(),
        "TOKEN=planted-value\nMORE=1\n"
    );
}

#[test]
fn a_session_check_that_does_not_answer_fails_instead_of_skipping() {
    let l = Life::new();
    l.mark("whoami-killed");
    let o = l.preview(&[]);
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(
        stderr(&o).contains("E_CREDENTIAL_UNAVAILABLE"),
        "{}",
        stderr(&o)
    );
    assert!(stderr(&o).contains("ended by a signal"), "{}", stderr(&o));
    assert!(!stdout(&o).contains("skipped"), "{}", stdout(&o));
}

#[test]
fn a_stop_request_between_scopes_starts_no_later_scope() {
    let l = Life::new();
    l.push_link();
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let o = l.run_env(
        &[("DFM_FAILPOINT", "apply-before-op-life.atuin@package:stop")],
        &["sync", "--root", l.fx.root_arg(), "-y", &digest_of(&p)],
    );
    assert_eq!(code(&o), 143, "{}\n{}", stdout(&o), stderr(&o));
    in_order(
        &stdout(&o),
        &[
            "  config: ok",
            "  packages: not_started",
            "  secrets: not_started",
            "  services: not_started",
            "result: terminated",
        ],
    );
    assert!(!l.log().contains("brew install"), "{}", l.log());
}

#[test]
fn a_refused_sync_ends_with_its_refusal_not_the_warnings() {
    let l = Life::new();
    l.sign_in(false);
    l.push_link();
    // A digest that is not this run's is refused: the plans list the skipped secrets, and no
    // warning follows.
    let o = l.sync(&"0".repeat(64), &[]);
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("skipped: no session life.token"), "{s}");
    assert!(s.ends_with("result: blocked\n"), "{s}");
    assert!(!s.contains("warning:"), "{s}");
    assert!(stderr(&o).contains("E_PLAN_STALE"), "{}", stderr(&o));
}

#[test]
fn a_dangling_service_config_link_the_configuration_removes_leaves_services_blocked() {
    let l = Life::new();
    l.with_bar();
    // Upstream drops bar's config link and its source, while bar still declares the file. The
    // published link now dangles, and the configuration plan removes it: nothing publishes the
    // file again, so the services scope stays blocked.
    let seed = &l.fx.upstream.seed;
    fs::remove_file(seed.join("base/modules/life/files/barrc")).unwrap();
    let service = bar_module("barrc");
    let service = &service[service.find("\n[[resources]]\nid = \"bar\"").unwrap()..];
    put(
        seed,
        "base/modules/life/module.toml",
        &format!("{LIFE}{service}"),
    );
    l.fx.upstream.push("drop bar's config link");
    git(&l.fx.root, &["pull", "-q", "--ff-only", "origin", "main"]);
    assert!(fs::metadata(l.fx.h(".config/bar/barrc")).is_err());
    let allow = ["--allow-disruptive", "remove@life.barrc@.config/bar/barrc"];
    let p = l.preview(&allow);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let s = stdout(&p);
    in_order(
        &s,
        &[
            "scope: config",
            "planned remove@life.barrc@.config/bar/barrc",
            "scope: services",
            "blocked: this scope does not run: life.bar@service E_CONFLICT",
            "warning: services blocked: life.bar@service E_CONFLICT",
        ],
    );
    assert!(
        !s.contains("after the configuration scope publishes"),
        "{s}"
    );
    let log = l.log();
    let o = l.sync(&digest_of(&p), &allow);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    in_order(
        &s,
        &[
            "  config: ok",
            "  services: blocked (life.bar@service E_CONFLICT)",
            "result: ok\nwarning: services blocked: life.bar@service E_CONFLICT",
        ],
    );
    assert!(!s.contains("E_PLAN_STALE"), "{s}");
    assert!(!l.fx.h(".config/bar/barrc").is_symlink());
    // Read-only `brew services info` probes run; nothing starts or restarts the service.
    let new = &l.log()[log.len()..];
    for effect in ["brew services start", "brew services restart"] {
        assert!(!new.contains(effect), "{new}");
    }
}

#[test]
fn a_sync_whose_scopes_fit_the_journal_alone_but_not_together_is_refused_before_publication() {
    use dfm_model::state::{Class, JournalEntry, MAX_JOURNAL_BYTES, Phase};

    let l = Life::unpublished();
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    // The journaled operations of each scope, from its summary list of planned ids, the
    // deferred service start included.
    let mut per_scope: Vec<u64> = Vec::new();
    for line in stdout(&p).lines() {
        if line.starts_with("scope: ") {
            per_scope.push(0);
        } else if line
            .strip_prefix("  planned ")
            .is_some_and(|id| !id.contains(' '))
        {
            *per_scope.last_mut().unwrap() += 1;
        }
    }
    let (most, total) = (
        *per_scope.iter().max().unwrap(),
        per_scope.iter().sum::<u64>(),
    );
    assert!(total > most, "{per_scope:?}");
    // Room for the largest scope alone (4096 bytes per operation), less than one more.
    let free = most * 4096 + 100;
    let journal = l.fx.h(".local/state/dotfiles-manager/state/journal.jsonl");
    let len = fs::metadata(&journal).map_or(0, |m| m.len());
    let line = JournalEntry {
        schema: dfm_model::state::SCHEMA,
        op_id: "closed-1".into(),
        op: "create-file".into(),
        phase: Phase::Done,
        at: "2026-10-10T00:00:00.000000000Z".into(),
        resource: "core.x".into(),
        adapter: "git-config/v1".into(),
        class: Class::Normal,
        recovery: None,
        token: None,
        reason: Some("x".repeat(1024)),
    }
    .to_line()
    .unwrap();
    let room = MAX_JOURNAL_BYTES - free - len;
    let mut bytes = fs::read(&journal).unwrap_or_default();
    bytes.extend(line.repeat(usize::try_from(room).unwrap() / line.len()));
    fs::write(&journal, &bytes).unwrap();
    let before = l.receipt_commands();
    for o in [l.preview(&[]), l.sync(&digest_of(&p), &[])] {
        assert_ne!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
        assert!(stderr(&o).contains("E_LIMIT_EXCEEDED"), "{}", stderr(&o));
    }
    assert_eq!(l.receipt_commands(), before);
    assert!(
        !l.fx
            .h("Library/LaunchAgents/org.example.agent.plist")
            .is_symlink()
    );
    assert!(!l.log().contains("launchctl bootstrap"), "{}", l.log());
}

#[test]
fn a_blocked_secret_and_a_secret_without_a_session_are_both_warned() {
    let l = Life::new();
    l.push_module(
        "\n[[resources]]\nid = \"token2\"\nkind = \"secret\"\nadapter = \"op-template/v1\"\ntarget = \".config/example2/second.env\"\n[resources.value]\ntemplate = \"files/personal.env.tpl\"\naccount = \"example-account\"\nmode = 0o600\n",
        &[],
        "add a second secret",
    );
    // A directory at the first secret's target blocks it; no session skips the second.
    fs::create_dir_all(l.fx.h(".config/example/personal.env")).unwrap();
    l.sign_in(false);
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let s = stdout(&p);
    let warnings: Vec<&str> = s
        .lines()
        .filter(|l| l.starts_with("warning: secrets"))
        .collect();
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("secrets blocked: life.token")),
        "{s}"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("secrets skipped, no 1Password session")
                && w.contains("life.token2")),
        "{s}"
    );
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    let tail = &s[s.find("result: ok\n").unwrap()..];
    assert!(tail.contains("warning: secrets blocked: life.token"), "{s}");
    assert!(
        tail.contains("warning: secrets skipped, no 1Password session for example-account (op whoami exited 1; op signin exited 1): life.token2"),
        "{s}"
    );
    assert!(!l.log().contains("op inject"), "{}", l.log());
}

/// A stopped brew service `baz` that reads the secret's destination.
const BAZ: &str = "\n[[resources]]\nid = \"baz\"\nkind = \"service\"\nadapter = \"brew-service/v1\"\n[resources.value]\nname = \"baz\"\nconfig = [\".config/example/personal.env\"]\n";

/// A synced `life` whose secret is rendered, plus `baz` (and `extra`) upstream.
fn life_with_baz(extra: &str) -> Life {
    let l = Life::new();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(l.fx.h(".config/example/personal.env").is_file());
    fs::write(l.fake.path().join("brew-baz"), "stopped").unwrap();
    l.push_module(&format!("{BAZ}{extra}"), &[], "baz reads the secret");
    l
}

#[test]
fn a_service_on_a_rendered_secret_starts_while_a_locked_vault_skips_its_re_render() {
    let l = life_with_baz("");
    l.sign_in(false);
    let log = l.log();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    in_order(
        &stdout(&o),
        &[
            "  secrets: skipped: no session (life.token)",
            "  services: ok",
            "result: ok\n",
        ],
    );
    let new = &l.log()[log.len()..];
    assert!(!new.contains("op inject"), "{new}");
    assert!(new.contains("brew services start baz"), "{new}");
}

#[test]
fn a_service_on_a_rendered_secret_starts_while_another_secret_blocks_the_secrets_part() {
    let l = life_with_baz(
        "\n[[resources]]\nid = \"token2\"\nkind = \"secret\"\nadapter = \"op-template/v1\"\ntarget = \".config/example2/second.env\"\n[resources.value]\ntemplate = \"files/personal.env.tpl\"\naccount = \"example-account\"\nmode = 0o600\n",
    );
    // A directory at the second secret's target blocks the secrets part.
    fs::create_dir_all(l.fx.h(".config/example2/second.env")).unwrap();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    in_order(
        &stdout(&o),
        &["  secrets: blocked (", "  services: ok", "result: ok\n"],
    );
    assert!(l.log().contains("brew services start baz"), "{}", l.log());
}

#[test]
fn a_service_on_a_secret_not_rendered_yet_is_blocked_while_a_locked_vault_skips_it() {
    let l = Life::new();
    fs::write(l.fake.path().join("brew-baz"), "stopped").unwrap();
    l.push_module(BAZ, &[], "baz reads the secret");
    assert!(!l.fx.h(".config/example/personal.env").exists());
    l.sign_in(false);
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    assert!(
        stdout(&p).contains("which only life.token@.config/example/personal.env publishes"),
        "{}",
        stdout(&p)
    );
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    in_order(
        &stdout(&o),
        &[
            "  secrets: skipped: no session (life.token)",
            "  services: blocked (",
            "result: ok\n",
        ],
    );
    assert!(!l.log().contains("brew services start baz"), "{}", l.log());
}

/// Only a planned service waits for a part that does not run: a service that is already
/// current needs no action, so its missing file does not block the services part.
#[test]
fn a_current_service_on_a_secret_not_rendered_yet_does_not_block_the_services_part() {
    let l = Life::new();
    fs::write(l.fake.path().join("brew-baz"), "started").unwrap();
    l.push_module(BAZ, &[], "baz reads the secret");
    assert!(!l.fx.h(".config/example/personal.env").exists());
    l.sign_in(false);
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let s = stdout(&p);
    assert!(s.contains("current life.baz@service"), "{s}");
    assert!(!s.contains("which only"), "{s}");
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    in_order(
        &stdout(&o),
        &[
            "  secrets: skipped: no session (life.token)",
            "  services: ok",
            "result: ok\n",
        ],
    );
    // The other service of the part still starts.
    assert!(l.log().contains("launchctl bootstrap"), "{}", l.log());
}

#[test]
fn a_definition_source_removed_upstream_gives_one_digest_and_blocks_only_services() {
    // The agent's definition is the owner's own HOME link into the checkout, not a resource.
    let l = Life::unpublished();
    let seed = &l.fx.upstream.seed;
    let link = LIFE.find("\n[[resources]]\nid = \"agent-plist\"").unwrap();
    let agent = LIFE.find("\n[[resources]]\nid = \"agent\"\n").unwrap();
    let unlinked = format!("{}{}", &LIFE[..link], &LIFE[agent..]);
    put(seed, "base/modules/life/module.toml", &unlinked);
    l.fx.upstream.push("the owner links the agent's definition");
    git(&l.fx.root, &["pull", "-q", "--ff-only", "origin", "main"]);
    let plist = l.fx.h("Library/LaunchAgents/org.example.agent.plist");
    fs::create_dir_all(plist.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(
        l.fx.root
            .join("base/modules/life/files/org.example.agent.plist"),
        &plist,
    )
    .unwrap();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    // Upstream drops the definition's source while the agent stays declared, and adds a link.
    // The staged copy has no definition: the review must name the HOME path, not the run's
    // staging directory, or each preview gets another digest.
    fs::remove_file(seed.join("base/modules/life/files/org.example.agent.plist")).unwrap();
    put(
        seed,
        "base/modules/life/module.toml",
        &format!(
            "{unlinked}\n[[resources]]\nid = \"notes\"\nkind = \"link\"\nadapter = \"fs-link/v1\"\ntarget = \".config/life/notes\"\n[resources.value]\nsource = \"files/notes\"\n"
        ),
    );
    put(seed, "base/modules/life/files/notes", "notes\n");
    l.fx.upstream.push("drop the agent's definition");
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let again = l.preview(&[]);
    assert_eq!(code(&again), 0, "{}\n{}", stdout(&again), stderr(&again));
    assert_eq!(digest_of(&p), digest_of(&again), "{}", stdout(&p));
    let s = stdout(&p);
    assert!(!s.contains("staging"), "{s}");
    in_order(
        &s,
        &[
            "scope: services",
            "cannot read Library/LaunchAgents/org.example.agent.plist",
            // After publication the link dangles: the review sees it so too.
            "blocked: this scope does not run: life.agent@service E_CONFLICT, life.agent@service E_PROBE_FAILED",
            "warning: services blocked: life.agent@service E_CONFLICT, life.agent@service E_PROBE_FAILED",
        ],
    );
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(!s.contains("E_PLAN_STALE"), "{s}");
    in_order(
        &s,
        &[
            "  config: ok",
            "  services: blocked (life.agent@service E_CONFLICT, life.agent@service E_PROBE_FAILED)",
            "result: ok\nwarning: services blocked: life.agent@service E_CONFLICT, life.agent@service E_PROBE_FAILED",
        ],
    );
    assert!(l.fx.h(".config/life/notes").is_symlink());
}

/// `LIFE` with the agent's definition generated (`text-fragments/v1`) from its body and the
/// fragments in `.config/agent`.
fn generated_life() -> String {
    let generated = LIFE.replace(
        "kind = \"link\"\nadapter = \"fs-link/v1\"\ntarget = \"Library/LaunchAgents/org.example.agent.plist\"\n[resources.value]\nsource = \"files/org.example.agent.plist\"",
        "kind = \"assemble\"\nadapter = \"text-fragments/v1\"\ntarget = \"Library/LaunchAgents/org.example.agent.plist\"\n[resources.value]\nbody = \"files/org.example.agent.plist\"\nfragments_dir = \".config/agent\"\npattern = \"*.frag\"\nseparator = \"\\n\"",
    );
    assert_ne!(generated, LIFE);
    generated
}

/// Pushes a generated definition of about 1.2 MiB: each part fits the source read limit, and
/// together they pass the 1 MiB definition limit.
fn push_large_definition(l: &Life) {
    let padding = |n: usize| format!("<!-- {} -->\n", "x".repeat(n));
    let seed = &l.fx.upstream.seed;
    put(seed, "base/modules/life/module.toml", &generated_life());
    put(
        seed,
        "base/modules/life/files/org.example.agent.plist",
        &AGENT_PLIST.replacen("<plist", &format!("{}<plist", padding(600 << 10)), 1),
    );
    l.fx.upstream.push("generate a large agent definition");
    let frag = l.fx.h(".config/agent/pad.frag");
    fs::create_dir_all(frag.parent().unwrap()).unwrap();
    fs::write(&frag, padding(600 << 10)).unwrap();
}

#[test]
fn a_generated_definition_over_1_mib_is_reviewed_as_the_published_file_is() {
    // The generated definition is larger than the adapter reads. The review must refuse it as
    // the services scope refuses the published file, not plan a start that goes stale after
    // the configuration scope wrote it.
    let l = Life::unpublished();
    push_large_definition(&l);
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let s = stdout(&p);
    in_order(
        &s,
        &[
            "scope: services",
            "Library/LaunchAgents/org.example.agent.plist exceeds 1 MiB",
            // The definition is not published yet; its size blocks the start all the same.
            "warning: services blocked: life.agent@service E_CONFLICT, life.agent@service E_PROBE_FAILED",
        ],
    );
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(!s.contains("E_PLAN_STALE"), "{s}");
    in_order(
        &s,
        &[
            "  config: ok",
            "  services: blocked (life.agent@service E_CONFLICT, life.agent@service E_PROBE_FAILED)",
            "result: ok",
        ],
    );
    let plist = l.fx.h("Library/LaunchAgents/org.example.agent.plist");
    assert!(fs::metadata(&plist).unwrap().len() > 1 << 20);
    assert!(!l.log().contains("launchctl bootstrap"), "{}", l.log());
    // The services scope on its own gives the same result for the published file.
    let s = l.run(&["services", "--root", l.fx.root_arg(), "--preview"]);
    assert!(
        stdout(&s).contains(
            "blocked: E_PROBE_FAILED life.agent in base/modules/life/module.toml: the state of org.example.agent with launchd-agent/v1 is unknown: Library/LaunchAgents/org.example.agent.plist exceeds 1 MiB"
        ),
        "{}\n{}",
        stdout(&s),
        stderr(&s)
    );
}

#[test]
fn a_published_generated_definition_that_grows_past_1_mib_is_refused_in_the_review() {
    let l = Life::unpublished();
    put(
        &l.fx.upstream.seed,
        "base/modules/life/module.toml",
        &generated_life(),
    );
    l.fx.upstream.push("generate the agent definition");
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(l.log().contains("launchctl bootstrap"), "{}", l.log());
    push_large_definition(&l);
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    in_order(
        &stdout(&p),
        &[
            "scope: services",
            "Library/LaunchAgents/org.example.agent.plist exceeds 1 MiB",
            "warning: services blocked: life.agent@service E_PROBE_FAILED.",
        ],
    );
    let log = l.log();
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(!s.contains("E_PLAN_STALE"), "{s}");
    in_order(
        &s,
        &[
            "  config: ok",
            "  services: blocked (life.agent@service E_PROBE_FAILED)",
            "result: ok",
        ],
    );
    let new = &l.log()[log.len()..];
    assert!(!new.contains("launchctl bootout"), "{new}");
}

#[test]
fn a_hardlinked_generator_input_the_update_keeps_is_refused_at_preview_as_apply_refuses_it() {
    let l = Life::unpublished();
    let seed = &l.fx.upstream.seed;
    put(seed, "base/modules/life/module.toml", &generated_life());
    l.fx.upstream.push("generate the agent definition");
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    // A second hard link to the body in the live checkout. The update does not change the body,
    // so publication keeps the file and its links, while the staged copy has one link.
    let body = "base/modules/life/files/org.example.agent.plist";
    fs::hard_link(l.fx.root.join(body), l.fake.path().join("body-link")).unwrap();
    put(
        seed,
        "base/modules/life/module.toml",
        &format!(
            "{}\n[[resources]]\nid = \"notes\"\nkind = \"link\"\nadapter = \"fs-link/v1\"\ntarget = \".config/life/notes\"\n[resources.value]\nsource = \"files/notes\"\n",
            generated_life()
        ),
    );
    put(seed, "base/modules/life/files/notes", "notes\n");
    l.fx.upstream.push("add a link");
    let refused = format!(
        "E_SOURCE_UNTRUSTED life.agent-plist (Library/LaunchAgents/org.example.agent.plist, value) in base/modules/life/module.toml: source {body} is not a regular file owned by you with one hard link"
    );
    let p = l.preview(&[]);
    assert_eq!(code(&p), 3, "{}\n{}", stdout(&p), stderr(&p));
    in_order(&stdout(&p), &["scope: config", &refused, "result: blocked"]);
    let o = l.sync(&digest_of(&p), &[]);
    assert_ne!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(!stdout(&o).contains("E_PLAN_STALE"), "{}", stdout(&o));
    assert!(!stderr(&o).contains("E_PLAN_STALE"), "{}", stderr(&o));
    assert!(!l.fx.h(".config/life/notes").exists());
    // Live apply on the checkout as publication would leave it refuses the same source.
    git(&l.fx.root, &["pull", "-q", "--ff-only", "origin", "main"]);
    let a = l.run(&["apply", "--root", l.fx.root_arg(), "--preview"]);
    assert!(
        stdout(&a).contains(&refused),
        "{}\n{}",
        stdout(&a),
        stderr(&a)
    );
}

#[test]
fn a_hardlinked_generator_input_the_update_rewrites_is_accepted() {
    let l = Life::unpublished();
    let seed = &l.fx.upstream.seed;
    put(seed, "base/modules/life/module.toml", &generated_life());
    l.fx.upstream.push("generate the agent definition");
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let body = "base/modules/life/files/org.example.agent.plist";
    fs::hard_link(l.fx.root.join(body), l.fake.path().join("body-link")).unwrap();
    // The fast-forward writes the changed body as a new file with one link.
    put(
        seed,
        body,
        &AGENT_PLIST.replace("/usr/bin/true", "/usr/bin/false"),
    );
    l.fx.upstream.push("the agent runs another program");
    let flags = ["--restart", "life.agent", "--allow-disruptive", AGENT_OP];
    let o = l.approved(&flags);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    in_order(
        &stdout(&o),
        &["  config: ok", "  services: ok", "result: ok"],
    );
    assert!(
        fs::read_to_string(l.fx.h("Library/LaunchAgents/org.example.agent.plist"))
            .unwrap()
            .contains("/usr/bin/false")
    );
}

#[test]
fn a_link_and_its_source_removed_upstream_are_removed_by_a_plain_sync() {
    let l = Life::new();
    l.push_link();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(l.fx.h(".config/life/notes").is_symlink());
    // Upstream deletes the link resource and its source file. The review sees the source in
    // --root, which publication then deletes: the removal must not go stale on that.
    let seed = &l.fx.upstream.seed;
    fs::remove_file(seed.join("base/modules/life/files/notes")).unwrap();
    put(seed, "base/modules/life/module.toml", LIFE);
    l.fx.upstream.push("drop the notes link");
    let allow = ["--allow-disruptive", "remove@life.notes@.config/life/notes"];
    let o = l.approved(&allow);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(!s.contains("E_PLAN_STALE"), "{s}");
    in_order(&s, &["  config: ok", "result: ok"]);
    assert!(fs::symlink_metadata(l.fx.h(".config/life/notes")).is_err());
}

/// A settings merge whose fragment directory holds the file a link resource publishes.
const MERGE_FRAGMENT: &str = r#"
[[resources]]
id = "settings"
kind = "merge"
adapter = "claude-settings/v1"
target = ".claude/settings.json"
[resources.value]
fragments_dir = ".claude/settings.d"
pattern = "*.json"
[resources.value.managed]
outputStyle = "STE"

[[resources]]
id = "frag"
kind = "link"
adapter = "fs-link/v1"
target = ".claude/settings.d/10-local.json"
[resources.value]
source = "files/frag.json"
"#;

/// A settings merge that declares a plugin marketplace.
const MERGE_MARKETPLACE: &str = r#"
[[resources]]
id = "settings"
kind = "merge"
adapter = "claude-settings/v1"
target = ".claude/settings.json"
[resources.value.managed.extraKnownMarketplaces.m.source]
source = "github"
repo = "o/r"
"#;

#[test]
fn an_ungranted_marketplace_blocks_the_configuration_part_with_its_trust_origin_line() {
    let l = Life::new();
    l.push_module(MERGE_MARKETPLACE, &[], "add a marketplace");
    let p = l.preview(&[]);
    assert_eq!(code(&p), 3, "{}\n{}", stdout(&p), stderr(&p));
    in_order(
        &stdout(&p),
        &[
            "scope: config",
            "E_SOURCE_UNTRUSTED life.settings",
            "dfm sync --trust-origin 'https://github.com/o/r'",
            "result: blocked",
        ],
    );
    // The run is refused before publication: nothing reaches HOME.
    let o = l.sync(&digest_of(&p), &[]);
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(!l.fx.h(".claude/settings.json").exists());
    // After the grant, the same configuration publishes.
    l.fx.trust("https://github.com/o/r");
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(
        fs::read_to_string(l.fx.h(".claude/settings.json"))
            .unwrap()
            .contains("\"o/r\"")
    );
}

#[test]
fn a_hardlinked_merge_fragment_source_the_update_keeps_is_refused_at_preview_as_apply_refuses_it() {
    let l = Life::new();
    l.push_module(
        MERGE_FRAGMENT,
        &[("frag.json", r#"{"fromFragment":true}"#)],
        "merge a fragment",
    );
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(
        fs::read_to_string(l.fx.h(".claude/settings.json"))
            .unwrap()
            .contains("fromFragment")
    );
    // A second hard link to the fragment's source in the live checkout, which the update keeps.
    let src = "base/modules/life/files/frag.json";
    fs::hard_link(l.fx.root.join(src), l.fake.path().join("frag-link")).unwrap();
    l.push_module(
        &format!(
            "{MERGE_FRAGMENT}\n[[resources]]\nid = \"notes\"\nkind = \"link\"\nadapter = \"fs-link/v1\"\ntarget = \".config/life/notes\"\n[resources.value]\nsource = \"files/notes\"\n"
        ),
        &[("notes", "notes\n")],
        "add a link",
    );
    let refused = "the source of fragment .claude/settings.d/10-local.json is not a regular file owned by you with one hard link";
    let p = l.preview(&[]);
    assert_eq!(code(&p), 3, "{}\n{}", stdout(&p), stderr(&p));
    in_order(
        &stdout(&p),
        &[
            "scope: config",
            "E_SOURCE_UNTRUSTED life.settings",
            refused,
            "result: blocked",
        ],
    );
    let o = l.sync(&digest_of(&p), &[]);
    assert_ne!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(!stdout(&o).contains("E_PLAN_STALE"), "{}", stdout(&o));
    assert!(!stderr(&o).contains("E_PLAN_STALE"), "{}", stderr(&o));
    assert!(!l.fx.h(".config/life/notes").exists());
    // Live apply on the checkout as publication would leave it refuses the same source.
    git(&l.fx.root, &["pull", "-q", "--ff-only", "origin", "main"]);
    let a = l.run(&["apply", "--root", l.fx.root_arg(), "--preview"]);
    in_order(&stdout(&a), &["E_SOURCE_UNTRUSTED life.settings", refused]);
}

#[test]
fn approving_a_takeover_whose_fragment_adoption_is_withheld_is_no_usage_error() {
    let l = Life::new();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    // The owner already holds a settings file and the exact fragment link, made by hand: the
    // merge is a takeover and the fragment link an adoption, and the takeover runs after it.
    fs::create_dir_all(l.fx.h(".claude/settings.d")).unwrap();
    fs::write(l.fx.h(".claude/settings.json"), "{\"theme\":\"dark\"}\n").unwrap();
    fs::set_permissions(
        l.fx.h(".claude/settings.json"),
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    l.push_module(
        MERGE_FRAGMENT,
        &[("frag.json", r#"{"fromFragment":true}"#)],
        "merge a fragment",
    );
    std::os::unix::fs::symlink(
        l.fx.root.join("base/modules/life/files/frag.json"),
        l.fx.h(".claude/settings.d/10-local.json"),
    )
    .unwrap();
    let takeover = "life.settings@.claude/settings.json";
    let p = l.preview(&[]);
    assert!(
        stdout(&p).contains(&format!("withheld: {takeover}")),
        "{}",
        stdout(&p)
    );
    // Approving only the takeover leaves it withheld after the unapproved adoption it runs
    // after. The flag names an operation of the plan: no usage error, the rest runs.
    let o = l.plain(&["--allow-adopt", takeover]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(!stderr(&o).contains("E_USAGE"), "{}", stderr(&o));
    assert!(stdout(&o).contains("result: ok"), "{}", stdout(&o));
    assert_eq!(
        fs::read_to_string(l.fx.h(".claude/settings.json")).unwrap(),
        "{\"theme\":\"dark\"}\n"
    );
}

#[test]
fn a_service_whose_definition_link_adoption_is_withheld_is_reviewed_from_the_existing_link() {
    let l = Life::new();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    // A second agent whose definition is new upstream. The owner already made the exact link
    // by hand: the configuration plan adopts it, and the adoption is withheld.
    let plist = "Library/LaunchAgents/org.example.agent2.plist";
    l.push_module(
        &format!(
            "\n[[resources]]\nid = \"agent2-plist\"\nkind = \"link\"\nadapter = \"fs-link/v1\"\ntarget = \"{plist}\"\n[resources.value]\nsource = \"files/org.example.agent2.plist\"\n\n[[resources]]\nid = \"agent2\"\nkind = \"service\"\nadapter = \"launchd-agent/v1\"\n[resources.value]\nlabel = \"org.example.agent2\"\nplist = \"{plist}\"\n"
        ),
        &[(
            "org.example.agent2.plist",
            &AGENT_PLIST.replace("org.example.agent<", "org.example.agent2<"),
        )],
        "add a second agent",
    );
    std::os::unix::fs::symlink(
        l.fx.root
            .join("base/modules/life/files/org.example.agent2.plist"),
        l.fx.h(plist),
    )
    .unwrap();
    let adopt = format!("life.agent2-plist@{plist}");
    // The withheld adoption writes nothing, so the link stays and the definition it resolves
    // to after publication is the one the services review reads: the agent starts.
    let o = l.plain(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    in_order(
        &s,
        &[
            &format!("withheld: {adopt} (needs --allow-adopt)"),
            "plan digest: ",
            &format!("  config: withheld ({adopt})"),
            "  services: ok",
            "result: ok",
        ],
    );
    assert!(!s.contains("services blocked"), "{s}");
    assert!(
        l.fx.receipt_docs()
            .iter()
            .all(|r| !r.to_string().contains(&adopt)),
        "the withheld adoption ran"
    );
    assert!(
        fs::read_to_string(l.fake.path().join("loaded"))
            .unwrap()
            .contains("org.example.agent2 "),
        "{}",
        l.log()
    );
}

#[test]
fn a_generated_definition_whose_operation_is_withheld_is_reviewed_from_the_home_file() {
    let l = Life::unpublished();
    let seed = &l.fx.upstream.seed;
    put(seed, "base/modules/life/module.toml", &generated_life());
    l.fx.upstream.push("generate the agent definition");
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let plist = l.fx.h("Library/LaunchAgents/org.example.agent.plist");
    assert!(plist.is_file() && !plist.is_symlink());
    // Upstream changes the program and adds a fragment link that the owner already made by
    // hand: the adoption is withheld, and so is the generated definition that runs after it.
    put(
        seed,
        "base/modules/life/module.toml",
        &format!(
            "{}\n[[resources]]\nid = \"afrag\"\nkind = \"link\"\nadapter = \"fs-link/v1\"\ntarget = \".config/agent/a.frag\"\n[resources.value]\nsource = \"files/a.frag\"\n",
            generated_life()
        ),
    );
    put(seed, "base/modules/life/files/a.frag", "<!-- a -->\n");
    put(
        seed,
        "base/modules/life/files/org.example.agent.plist",
        &AGENT_PLIST.replace("/usr/bin/true", "/usr/bin/false"),
    );
    l.fx.upstream.push("the agent runs another program");
    let frag = l.fx.h(".config/agent/a.frag");
    fs::create_dir_all(frag.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(l.fx.root.join("base/modules/life/files/a.frag"), &frag).unwrap();
    // The restart loads the HOME file, which keeps the old program: the review must read that
    // file, not the bytes the withheld operation would write.
    let flags = ["--restart", "life.agent"];
    let p = l.preview(&flags);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let s = stdout(&p);
    in_order(
        &s,
        &[
            "withheld: life.afrag@.config/agent/a.frag (needs --allow-adopt)",
            "withheld: life.agent-plist@Library/LaunchAgents/org.example.agent.plist (runs after a withheld operation)",
        ],
    );
    assert!(s.contains("the definition runs /usr/bin/true"), "{s}");
    assert!(!s.contains("the definition runs /usr/bin/false"), "{s}");
    // The restart runs after the withheld definition, so it is withheld too: it would load the
    // old program the run did not replace.
    assert!(
        s.contains("withheld: life.agent@service (runs after withheld life.agent-plist@"),
        "{s}"
    );
    let log = l.log();
    let o = l.plain(&flags);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(!s.contains("E_PLAN_STALE"), "{s}");
    in_order(
        &s,
        &["  services: withheld (life.agent@service)", "result: ok"],
    );
    assert!(
        fs::read_to_string(&plist)
            .unwrap()
            .contains("/usr/bin/true")
    );
    assert!(
        !l.log()[log.len()..].contains("launchctl boot"),
        "{}",
        l.log()
    );
}

#[test]
fn a_withheld_operation_does_not_count_in_the_combined_journal_check() {
    use dfm_model::state::{Class, JournalEntry, MAX_JOURNAL_BYTES, Phase};

    let l = Life::unpublished();
    // The secret's destination exists and the ledger does not record it: a withheld takeover.
    let env = l.fx.h(".config/example/personal.env");
    fs::create_dir_all(env.parent().unwrap()).unwrap();
    fs::write(&env, "TOKEN=mine\n").unwrap();
    fs::set_permissions(&env, fs::Permissions::from_mode(0o600)).unwrap();
    let id = "life.token@.config/example/personal.env";
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let s = stdout(&p);
    assert!(
        s.contains(&format!("withheld: {id} (needs --allow-adopt)")),
        "{s}"
    );
    // The journaled operations of the run, from each scope's summary list of planned ids.
    let planned: Vec<&str> = s
        .lines()
        .filter_map(|line| line.strip_prefix("  planned "))
        .filter(|id| !id.contains(' '))
        .collect();
    assert!(planned.contains(&id), "{s}");
    let runnable = u64::try_from(planned.len() - 1).unwrap();
    // Room for every operation that runs (4096 bytes each), less than one more.
    let free = runnable * 4096 + 100;
    let journal = l.fx.h(".local/state/dotfiles-manager/state/journal.jsonl");
    let len = fs::metadata(&journal).map_or(0, |m| m.len());
    let line = JournalEntry {
        schema: dfm_model::state::SCHEMA,
        op_id: "closed-1".into(),
        op: "create-file".into(),
        phase: Phase::Done,
        at: "2026-10-10T00:00:00.000000000Z".into(),
        resource: "core.x".into(),
        adapter: "git-config/v1".into(),
        class: Class::Normal,
        recovery: None,
        token: None,
        reason: Some("x".repeat(1024)),
    }
    .to_line()
    .unwrap();
    let room = MAX_JOURNAL_BYTES - free - len;
    let mut bytes = fs::read(&journal).unwrap_or_default();
    bytes.extend(line.repeat(usize::try_from(room).unwrap() / line.len()));
    fs::write(&journal, &bytes).unwrap();
    let o = l.plain(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    in_order(
        &s,
        &[
            "  config: ok",
            "  packages: ok",
            "  secrets: withheld (",
            "  services: ok",
            "result: ok",
        ],
    );
    assert!(!stderr(&o).contains("E_LIMIT_EXCEEDED"), "{}", stderr(&o));
    assert_eq!(fs::read_to_string(&env).unwrap(), "TOKEN=mine\n");
    assert!(!l.log().contains("op inject"), "{}", l.log());
}

// ---- the upgrade step (DFM-31, docs/upgrade.md) ----------------------------------------------

/// `brew` for the upgrade step: nothing outdated unless a marker says so, and `list` prints the
/// `list-<name>` marker. With `outdated-codex`, the cask codex is outdated and its upgrade
/// writes `codex 0.165.0` to `list-codex`; any other upgrade hangs. With `park`, the upgrade
/// creates `git-broken`, as an upgrade of git would break it, waits for `release`, then removes
/// `git-broken` unless `git-stays-broken` exists.
const UPGRADE_BREW: &str = r#"#!/bin/sh
PATH=/usr/bin:/bin
here=$(dirname "$0")
printf 'brew %s\n' "$*" >> "$here/../st/log"
case "$1" in
  update) exit 0 ;;
  outdated)
    if [ -e "$here/../st/outdated-git" ]; then
      echo '{"formulae":[{"name":"git","installed_versions":["2.56.1"],"current_version":"2.56.2"}],"casks":[]}'
    elif [ -e "$here/../st/outdated-uv" ]; then
      echo '{"formulae":[{"name":"uv","installed_versions":["0.1"],"current_version":"0.2"}],"casks":[]}'
    elif [ -e "$here/../st/outdated-codex" ]; then
      echo '{"formulae":[],"casks":[{"name":"codex","installed_versions":["0.164.0"],"current_version":"0.165.0"}]}'
    else
      echo '{"formulae":[],"casks":[]}'
    fi ;;
  upgrade)
    if [ -e "$here/../st/park" ]; then
      touch "$here/../st/git-broken"
      i=0; while [ ! -e "$here/../st/release" ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done
      [ -e "$here/../st/git-stays-broken" ] || rm -f "$here/../st/git-broken"
      rm -f "$here/../st/outdated-uv"; exit 0
    fi
    if [ -e "$here/../st/outdated-git" ]; then rm "$here/../st/outdated-git"; exit 0; fi
    if [ -e "$here/../st/upgrade-ok" ]; then rm -f "$here/../st/outdated-uv"; exit 0; fi
    if [ -e "$here/../st/outdated-codex" ]; then
      rm "$here/../st/outdated-codex"; echo 'codex 0.165.0' > "$here/../st/list-codex"; exit 0
    fi
    touch "$here/../st/started-brew"; exec sleep 30 ;;
  list)
    if [ "$2 $3" = "--formula -1" ]; then cat "$here/../st/brew-installed" 2>/dev/null; exit 0; fi
    [ -n "$4" ] && [ -f "$here/../st/list-$4" ] && cat "$here/../st/list-$4" || exit 1 ;;
  deps) [ -f "$here/../st/brew-deps" ] && cat "$here/../st/brew-deps" || exit 1 ;;
  *) exit 64 ;;
esac
"#;

/// The link-only fixture with updater look-alikes: `claude` in `~/.local/bin`, `codex` in its
/// standalone directory, and `brew` on the provider path.
struct Up {
    fx: Fx,
    fake: TempDir,
}

impl Up {
    /// The profile declares `updaters`, pushed upstream; the first sync publishes it.
    fn new(updaters: &str) -> Up {
        let fx = Fx::new();
        let fake = TempDir::new("sync-updaters");
        let st = fake.path().join("st");
        fs::create_dir_all(fake.path().join("bin")).unwrap();
        fs::create_dir_all(&st).unwrap();
        let up = Up { fx, fake };
        let exe = |p: &Path, body: &str| {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
            fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
        };
        exe(
            &up.fx.h(".local/bin/claude"),
            &native_tool("claude", "update", &st),
        );
        exe(
            &up.fx.h(".codex/packages/standalone/current/bin/codex"),
            &native_tool("codex", "update", &st),
        );
        exe(&up.fake.path().join("bin/brew"), UPGRADE_BREW);
        fs::write(st.join("claude"), "2.1.311 (Claude Code)\n").unwrap();
        fs::write(st.join("codex"), "codex-cli 0.164.0\n").unwrap();
        if !updaters.is_empty() {
            put(
                &up.fx.upstream.seed,
                "profiles/t-01.toml",
                &format!("{}updaters = {updaters}\n", common::PROFILE),
            );
            up.fx.upstream.push("declare the updaters");
        }
        up
    }

    fn st(&self, name: &str) -> PathBuf {
        self.fake.path().join("st").join(name)
    }

    fn log(&self) -> String {
        fs::read_to_string(self.st("log")).unwrap_or_default()
    }

    fn clear_log(&self) {
        let _ = fs::remove_file(self.st("log"));
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_env(&[], args)
    }

    fn command_env(&self, env: &[(&str, &str)], args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.env_clear()
            .envs(env.iter().copied())
            .env(
                "DFM_PROVIDER_PATH",
                format!("{}:/usr/bin:/bin", self.fake.path().join("bin").display()),
            )
            .arg("--home")
            .arg(self.fx.home.path())
            .args(["sync", "--root", self.fx.root_arg()])
            .args(args);
        c
    }

    fn sync(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn upgrade_receipts(&self) -> Vec<serde_json::Value> {
        self.fx
            .receipt_docs()
            .into_iter()
            .filter(|r| r["command"] == "upgrade")
            .collect()
    }
}

#[test]
fn sync_runs_the_declared_updaters() {
    let u = Up::new(r#"["claude", "brew"]"#);
    fs::write(u.st("next-claude"), "2.1.312 (Claude Code)\n").unwrap();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let log = u.log();
    assert!(
        log.contains("claude update") && log.contains("brew update"),
        "{log}"
    );
    let s = stdout(&o);
    assert!(
        s.contains("  updated claude 2.1.311 (Claude Code) -> 2.1.312 (Claude Code)"),
        "{s}"
    );
    assert!(s.contains("  current brew"), "{s}");
    assert!(s.contains("  upgrade: updated=1 current=1"), "{s}");
    // Each row that ran ends with its wall time.
    for name in ["claude", "brew"] {
        let row = s
            .lines()
            .find(|l| l.starts_with("  ") && l.split(' ').nth(3) == Some(name))
            .expect(&s);
        let (_, time) = row.rsplit_once(" (").expect(row);
        assert!(time.ends_with(" s)"), "{row}");
        assert!(time.trim_end_matches(" s)").parse::<f64>().is_ok(), "{row}");
    }
    // The updaters are listed before publication and the scopes, then run after them.
    let listed = s.find("  claude: would run claude update").expect(&s);
    let published = s.find("\npublished:").expect(&s);
    assert!(listed < published, "{s}");
    assert!(published < s.find("  updated claude").expect(&s), "{s}");
}

/// DFM-85: the `mise`, `rustup`, `uv` and `npm` updaters run (at the same time: none uses another's tool) through
/// look-alikes that exit as the real listings do (`rustup check` 100 and `npm outdated` 1 when
/// there is work). No updater needs a grant; `npm` itself is held.
#[test]
fn sync_runs_the_mise_rustup_uv_and_npm_updaters() {
    let u = Up::new(r#"["mise", "rustup", "uv", "npm"]"#);
    let st = u.fake.path().join("st");
    let exe = |p: &Path, body: &str| {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(
            p,
            format!(
                "#!/bin/sh\nPATH=/usr/bin:/bin\nst={}\nprintf '{} %s\\n' \"$*\" >> \"$st/log\"\n{body}\n",
                st.display(),
                p.file_name().unwrap().to_str().unwrap()
            ),
        )
        .unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
    };
    exe(
        &u.fake.path().join("bin/mise"),
        "case \"$1\" in\n  --version) echo '2026.12.1 macos-arm64 (2026-12-02)' ;;\n  self-update) [ \"$2\" = --yes ] || exit 65 ;;\n  ls) echo '{}' ;;\n  install) exit 0 ;;\n  outdated) cat \"$st/mise-outdated\" ;;\n  upgrade) echo '{}' > \"$st/mise-outdated\" ;;\n  *) exit 64 ;;\nesac",
    );
    exe(
        &u.fx.h(".cargo/bin/rustup"),
        "case \"$1\" in\n  check) cat \"$st/rustup-check\"; grep -q 'update available' \"$st/rustup-check\" && exit 100; exit 0 ;;\n  update) echo 'stable-aarch64-apple-darwin - up to date: 1.99.1' > \"$st/rustup-check\" ;;\n  *) exit 64 ;;\nesac",
    );
    exe(
        &u.fake.path().join("bin/uv"),
        "case \"$1 $2\" in\n  'tool list') cat \"$st/uv-list\" ;;\n  'tool upgrade') printf 'a v1.1\\n- a\\n' > \"$st/uv-list\" ;;\n  *) exit 64 ;;\nesac",
    );
    exe(
        &u.fake.path().join("bin/npm"),
        "case \"$1\" in\n  ls) echo '{\"dependencies\":{\"x\":{\"version\":\"1.0\"},\"npm\":{\"version\":\"11.0\"}}}' ;;\n  outdated) cat \"$st/npm-outdated\"; grep -q current \"$st/npm-outdated\" && exit 1; exit 0 ;;\n  update) echo '{}' > \"$st/npm-outdated\" ;;\n  *) exit 64 ;;\nesac",
    );
    fs::write(
        st.join("mise-outdated"),
        r#"{"go":{"current":"1.27.3","latest":"1.27.4"}}"#,
    )
    .unwrap();
    fs::write(
        st.join("rustup-check"),
        "stable-aarch64-apple-darwin - update available: 1.98.1 -> 1.99.1\n",
    )
    .unwrap();
    fs::write(st.join("uv-list"), "a v1.0\n- a\n").unwrap();
    fs::write(
        st.join("npm-outdated"),
        r#"{"x":{"current":"1.0","wanted":"1.1","latest":"1.1"},"npm":{"current":"11.0","wanted":"12.0","latest":"12.0"}}"#,
    )
    .unwrap();
    let tool = u.fx.h(".local/share/uv/tools/a");
    fs::create_dir_all(&tool).unwrap();
    fs::write(
        tool.join("uv-receipt.toml"),
        "[tool]\nrequirements = [{ name = \"a\", directory = \"/x/a\" }]\n",
    )
    .unwrap();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(!s.contains("E_SOURCE_UNTRUSTED"), "{s}");
    assert!(s.contains("  updated mise"), "{s}");
    assert!(s.contains("    note: go 1.27.3 -> 1.27.4 upgraded"), "{s}");
    assert!(s.contains("  updated rustup"), "{s}");
    assert!(s.contains("  updated uv"), "{s}");
    assert!(s.contains("    note: a 1.0 -> 1.1 upgraded"), "{s}");
    assert!(s.contains("  updated npm"), "{s}");
    assert!(
        s.contains("    note: npm 11.0 held (Homebrew's node formula owns it; latest 12.0)"),
        "{s}"
    );
    assert!(s.contains("    note: x 1.0 -> 1.1 upgraded"), "{s}");
    let receipts = u.upgrade_receipts();
    let evidence = &receipts[0]["operations"][0]["upgrade"]["notes"];
    assert!(
        evidence
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "go 1.27.3 -> 1.27.4 upgraded")
    );
    let log = u.log();
    for c in [
        "mise upgrade",
        "rustup update",
        "uv tool upgrade a",
        "npm update -g x\n",
    ] {
        assert!(log.contains(c), "{c}\n{log}");
    }
    assert!(s.contains("  upgrade: updated=4"), "{s}");
    // A second run finds nothing to do.
    u.clear_log();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  current mise"), "{s}");
    assert!(s.contains("  upgrade: current=4"), "{s}");
    assert_eq!(u.upgrade_receipts().len(), 2);
}

/// A launcher without pi's own Node finds `node` through the mise shims, which the provider
/// path does not hold.
#[test]
fn pi_finds_node_through_the_mise_shims() {
    let u = Up::new(r#"["pi"]"#);
    let st = u.fake.path().join("st");
    let node = u.fx.h(".local/share/mise/shims/node");
    fs::create_dir_all(node.parent().unwrap()).unwrap();
    fs::write(&node, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&node, fs::Permissions::from_mode(0o755)).unwrap();
    let launcher = u.fx.h(".pi/agent/bin/pi");
    fs::create_dir_all(launcher.parent().unwrap()).unwrap();
    fs::write(
        &launcher,
        format!(
            r#"#!/bin/sh
command -v node >/dev/null || exit 127
printf 'pi %s\n' "$*" >> "{st}/log"
case "$*" in
  --version) echo 1.9.1 ;;
  'update --self --no-approve') ;;
  'list --no-approve') echo 'No packages installed.' ;;
  *) exit 64 ;;
esac
"#,
            st = st.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).unwrap();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  current pi 1.9.1"), "{s}");
    assert!(
        u.log().contains("pi update --self --no-approve"),
        "{}",
        u.log()
    );
}

/// The `pi` updater runs through the managed launcher at `~/.pi/agent/bin/pi`: `pi update
/// --self`, `pi list`, then one `pi update --extension <source>` per user package. The row and
/// the receipt name the package that moved, and a second run finds everything current.
#[test]
fn sync_updates_pi_and_each_user_package() {
    let u = Up::new(r#"["pi"]"#);
    let st = u.fake.path().join("st");
    let launcher = u.fx.h(".pi/agent/bin/pi");
    fs::create_dir_all(launcher.parent().unwrap()).unwrap();
    fs::write(
        &launcher,
        format!(
            r#"#!/bin/sh
PATH=/usr/bin:/bin
st={st}
printf 'pi %s\n' "$*" >> "$st/log"
case "$*" in
  --version) cat "$st/version" ;;
  'update --self --no-approve') echo 1.8.0 > "$st/version" ;;
  'list --no-approve') printf 'User packages:\n  npm:@s/tool\n    /installed/tool\n' ;;
  'update --extension npm:@s/tool --no-approve')
    if [ -e "$st/current" ]; then echo 'npm:@s/tool is already up to date'
    else printf 'Updated 1 package:\n  npm:@s/tool 1.0 -> 1.1\n'; touch "$st/current"; fi ;;
  *) exit 64 ;;
esac
"#,
            st = st.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(st.join("version"), "1.7.0\n").unwrap();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  pi: would run pi update --self"), "{s}");
    assert!(s.contains("  updated pi 1.7.0 -> 1.8.0"), "{s}");
    assert!(
        s.contains("    note: npm:@s/tool 1.0 -> 1.1 upgraded"),
        "{s}"
    );
    assert!(s.contains("  upgrade: updated=1"), "{s}");
    let log = u.log();
    for c in [
        "pi --version",
        "pi update --self --no-approve",
        "pi list --no-approve",
        "pi update --extension npm:@s/tool --no-approve",
    ] {
        assert!(log.contains(c), "{c}\n{log}");
    }
    let receipts = u.upgrade_receipts();
    assert!(
        receipts[0]["operations"][0]["upgrade"]["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "npm:@s/tool 1.0 -> 1.1 upgraded"),
        "{:?}",
        receipts[0]
    );
    // The second run finds pi and the package current.
    u.clear_log();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  current pi 1.8.0"), "{s}");
    assert!(s.contains("  upgrade: current=1"), "{s}");
    assert_eq!(u.upgrade_receipts().len(), 2);
}

/// An `agents` fixture with real git: the install script in the bound checkout logs its call,
/// and the working copy `~/projects/agents` is a clone of a local registry remote at `v1`, which
/// then gets `v2`. Returns the copy and its revision.
fn registry_fixture(u: &Up) -> (PathBuf, String) {
    let seed = &u.fx.upstream.seed;
    let script = "scripts/install-agent-registry.sh";
    put(
        seed,
        script,
        &format!(
            "#!/bin/sh\nprintf 'install %s %s\\n' \"$0\" \"$*\" >> {}\n",
            u.st("log").display()
        ),
    );
    fs::set_permissions(seed.join(script), fs::Permissions::from_mode(0o755)).unwrap();
    u.fx.upstream.push("add the install script");
    let registry = Remote::new(u.fake.path(), "registry");
    put(&registry.seed, "pyproject.toml", "");
    registry.push("v1");
    fs::create_dir_all(u.fx.h("projects")).unwrap();
    git(
        &u.fx.h("projects"),
        &["clone", "-q", &registry.origin(), "agents"],
    );
    let copy = u.fx.h("projects/agents");
    let before = git(&copy, &["rev-parse", "--short", "HEAD"]);
    put(&registry.seed, "agents/x.md", "x\n");
    registry.push("v2");
    (copy, before)
}

/// `agents` installs from the working copy with real git and runs the install script from the
/// bound checkout with the copy's path. It needs no grant and never fetches: the registry's
/// newer commit stays out of the copy.
#[test]
fn sync_installs_the_agent_registry_from_the_working_copy_without_fetching() {
    let u = Up::new(r#"["agents"]"#);
    let script = "scripts/install-agent-registry.sh";
    let (copy, before) = registry_fixture(&u);
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  current agents"), "{s}");
    assert!(
        s.contains(&format!(
            "    note: installed from working copy {}",
            copy.display()
        )),
        "{s}"
    );
    assert!(s.contains("  upgrade: current=1"), "{s}");
    assert!(!s.contains("E_SOURCE_UNTRUSTED"), "{s}");
    assert_eq!(git(&copy, &["rev-parse", "--short", "HEAD"]), before);
    assert!(!copy.join(".git/FETCH_HEAD").exists());
    let root = fs::canonicalize(&u.fx.root).unwrap();
    assert_eq!(
        u.log(),
        format!(
            "install {} {}\n",
            root.join(script).display(),
            copy.display()
        )
    );
}

/// DFM-25 (C01): a declared `git-checkout/v1` needs no grant. The first sync clones it in the
/// packages scope; the next sync's `checkouts` row fast-forwards it with real git.
#[test]
fn sync_clones_a_declared_checkout_then_fast_forwards_it() {
    let u = Up::new(r#"["checkouts"]"#);
    let tool = Remote::new(u.fake.path(), "tool");
    put(&tool.seed, "README", "v1\n");
    tool.push("v1");
    put(
        &u.fx.upstream.seed,
        "base/modules/extra/module.toml",
        &format!(
            "{}\n[[resources]]\nid = \"tool\"\nkind = \"package\"\nadapter = \"git-checkout/v1\"\n[resources.value]\nurl = \"{}\"\npath = \"x/tool\"\n",
            common::EXTRA,
            tool.origin()
        ),
    );
    u.fx.upstream.push("declare the checkout");
    let copy = u.fx.h("x/tool");
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let before = git(&copy, &["rev-parse", "--short", "HEAD"]);
    let s = stdout(&o);
    assert!(s.contains("  current checkouts"), "{s}");
    assert!(
        s.contains(&format!("    note: extra.tool current at {before}")),
        "{s}"
    );
    put(&tool.seed, "README", "v2\n");
    tool.push("v2");
    let after = git(&tool.bare, &["rev-parse", "--short", "refs/heads/main"]);
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(
        s.contains("  checkouts: would fast-forward 1 checkout ("),
        "{s}"
    );
    assert!(s.contains("  updated checkouts"), "{s}");
    assert!(
        s.contains(&format!("    note: extra.tool {before} -> {after}")),
        "{s}"
    );
    assert_eq!(git(&copy, &["rev-parse", "--short", "HEAD"]), after);
}

/// DFM-25 (C01 slice 5): a checkout whose `update_policy` is `native-request` (a tool that pulls
/// its own checkout) is cloned by the packages scope when missing, and the `checkouts` row never
/// pulls it.
#[test]
fn sync_clones_a_held_checkout_and_never_pulls_it() {
    let u = Up::new(r#"["checkouts"]"#);
    let tool = Remote::new(u.fake.path(), "tool");
    put(&tool.seed, "README", "v1\n");
    tool.push("v1");
    put(
        &u.fx.upstream.seed,
        "base/modules/extra/module.toml",
        &format!(
            "{}\n[[resources]]\nid = \"tool\"\nkind = \"package\"\nadapter = \"git-checkout/v1\"\n[resources.value]\nurl = \"{}\"\npath = \"x/tool\"\nupdate_policy = \"native-request\"\n",
            common::EXTRA,
            tool.origin()
        ),
    );
    u.fx.upstream.push("declare the held checkout");
    let copy = u.fx.h("x/tool");
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let before = git(&copy, &["rev-parse", "--short", "HEAD"]);
    put(&tool.seed, "README", "v2\n");
    tool.push("v2");
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(
        s.contains("  checkouts: would fast-forward no checkout; 1 held by update_policy"),
        "{s}"
    );
    assert!(s.contains("  current checkouts"), "{s}");
    assert!(
        s.contains("    note: extra.tool held (update_policy native-request); not pulled"),
        "{s}"
    );
    assert_eq!(git(&copy, &["rev-parse", "--short", "HEAD"]), before);
}

/// The checkout `extra.tool` of `tool`, declared upstream and cloned by a first sync. Returns the
/// checkout path and the revision it holds.
fn cloned_checkout(u: &Up, tool: &Remote) -> (PathBuf, String) {
    cloned_checkout_at(u, tool, &tool.origin())
}

/// As [`cloned_checkout`], with `url` as the declared url.
fn cloned_checkout_at(u: &Up, tool: &Remote, url: &str) -> (PathBuf, String) {
    put(&tool.seed, "README", "v1\n");
    tool.push("v1");
    put(
        &u.fx.upstream.seed,
        "base/modules/extra/module.toml",
        &format!(
            "{}\n[[resources]]\nid = \"tool\"\nkind = \"package\"\nadapter = \"git-checkout/v1\"\n[resources.value]\nurl = \"{url}\"\npath = \"x/tool\"\n",
            common::EXTRA,
        ),
    );
    u.fx.upstream.push("declare the checkout");
    let copy = u.fx.h("x/tool");
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let before = git(&copy, &["rev-parse", "--short", "HEAD"]);
    put(&tool.seed, "README", "v2\n");
    tool.push("v2");
    (copy, before)
}

#[test]
fn the_checkout_updater_preserves_an_ignored_file_the_remote_starts_tracking() {
    let u = Up::new(r#"["checkouts"]"#);
    let tool = Remote::new(u.fake.path(), "tool");
    let (copy, before) = cloned_checkout(&u, &tool);
    put(&copy, ".git/info/exclude", "local.conf\n");
    put(&copy, "local.conf", "local\n");
    put(&tool.seed, "local.conf", "upstream\n");
    tool.push("add configuration");
    let o = u.sync(&[]);
    assert!(
        stdout(&o).contains("failed checkouts"),
        "{}\n{}",
        stdout(&o),
        stderr(&o)
    );
    assert_eq!(git(&copy, &["rev-parse", "--short", "HEAD"]), before);
    assert_eq!(
        fs::read_to_string(copy.join("local.conf")).unwrap(),
        "local\n"
    );
}

/// A command-running key in a declared checkout's own configuration blocks its pull before any
/// fetch, as sync's checkout configuration rule does (docs/sync.md).
#[test]
fn a_checkout_whose_configuration_runs_a_command_is_blocked_before_the_fetch() {
    let u = Up::new(r#"["checkouts"]"#);
    let tool = Remote::new(u.fake.path(), "tool");
    let (copy, before) = cloned_checkout(&u, &tool);
    let ran = u.fake.path().join("ssh-ran");
    // The first sync fetched once; only a fetch of this run may leave FETCH_HEAD now.
    let _ = fs::remove_file(copy.join(".git/FETCH_HEAD"));
    git(
        &copy,
        &[
            "config",
            "core.sshCommand",
            &format!("touch {}", ran.display()),
        ],
    );
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  blocked checkouts"), "{s}");
    assert!(s.contains("core.sshcommand"), "{s}");
    assert!(!copy.join(".git/FETCH_HEAD").exists());
    assert!(!ran.exists());
    assert_eq!(git(&copy, &["rev-parse", "--short", "HEAD"]), before);
}

#[test]
fn the_checkout_updater_runs_no_hook_of_the_copy() {
    let u = Up::new(r#"["checkouts"]"#);
    let tool = Remote::new(u.fake.path(), "tool");
    let (copy, before) = cloned_checkout(&u, &tool);
    let ran = u.st("hook-ran");
    let hook = copy.join(".git/hooks/post-merge");
    fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", ran.display())).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  updated checkouts"), "{s}");
    assert_ne!(git(&copy, &["rev-parse", "--short", "HEAD"]), before);
    assert!(!ran.exists(), "the copy's post-merge hook ran");
}

/// The owner's `url.*.insteadOf` rewrites the declared url and the upstream alike, so the
/// checkout is pulled; the rewrite is the owner's intent (Codex #102).
#[test]
fn an_insteadof_rule_of_the_owner_rewrites_the_declared_url_too() {
    let u = Up::new(r#"["checkouts"]"#);
    let tool = Remote::new(u.fake.path(), "tool");
    let declared = "https://example.invalid/o/tool";
    fs::write(
        u.fx.h(".gitconfig"),
        format!("[url \"{}\"]\n\tinsteadOf = {declared}\n", tool.origin()),
    )
    .unwrap();
    let (copy, before) = cloned_checkout_at(&u, &tool, declared);
    let after = git(&tool.bare, &["rev-parse", "--short", "refs/heads/main"]);
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  updated checkouts"), "{s}");
    assert!(
        s.contains(&format!("    note: extra.tool {before} -> {after}")),
        "{s}"
    );
    assert_eq!(git(&copy, &["rev-parse", "--short", "HEAD"]), after);
}

#[test]
fn a_token_that_an_insteadof_rule_adds_is_never_printed_or_recorded() {
    let u = Up::new(r#"["checkouts"]"#);
    let tool = Remote::new(u.fake.path(), "tool");
    put(&tool.seed, "README", "v1\n");
    tool.push("v1");
    let declared = "https://example.invalid/o/tool";
    let copy = u.fx.h("x/tool");
    fs::create_dir_all(copy.parent().unwrap()).unwrap();
    git(
        u.fake.path(),
        &["clone", "-q", &tool.origin(), copy.to_str().unwrap()],
    );
    git(&copy, &["remote", "set-url", "origin", declared]);
    put(
        &u.fx.upstream.seed,
        "base/modules/extra/module.toml",
        &format!(
            "{}\n[[resources]]\nid = \"tool\"\nkind = \"package\"\nadapter = \"git-checkout/v1\"\n[resources.value]\nurl = \"{declared}\"\npath = \"x/tool\"\n",
            common::EXTRA,
        ),
    );
    u.fx.upstream.push("declare the checkout");
    fs::write(
        u.fx.h(".gitconfig"),
        "[url \"https://x-access-token:s3cret-token@127.0.0.1:9/\"]\n\tinsteadOf = https://example.invalid/\n",
    )
    .unwrap();
    let o = u.sync(&[]);
    let s = stdout(&o);
    assert_eq!(code(&o), 0, "{s}\n{}", stderr(&o));
    assert!(!s.contains("s3cret-token"), "{s}");
    assert!(!stderr(&o).contains("s3cret-token"), "{}", stderr(&o));
    assert!(!s.contains("not the declared"), "{s}");
    assert!(s.contains("  failed checkouts"), "{s}");
    assert!(s.contains(" fetch --quiet "), "{s}");
    let dir = u.fx.h(".local/state/dotfiles-manager/state/receipts");
    let receipts: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();
    assert!(receipts.iter().any(|r| r.contains("updater:checkouts")));
    assert!(receipts.iter().all(|r| !r.contains("s3cret-token")));
}

/// A HOME directory linked into the bound checkout, as `~/.config/tmux` is on the M5: a declared
/// checkout below it lands in the bound checkout. Where the checkout's git ignores that path, the
/// checkout is cloned and pulled; where it does not, it is a note and nothing is pulled.
#[test]
fn a_checkout_in_an_ignored_directory_of_the_bound_checkout_is_pulled() {
    for ignored in [true, false] {
        let u = Up::new(r#"["checkouts"]"#);
        let seed = &u.fx.upstream.seed;
        // The loader reads only the roots, so the clone's `.git` below `plugins` is not read.
        put(
            seed,
            "base/bundle.toml",
            &format!(
                "{}\n[sources]\nroots = [\"base\", \"profiles\"]\n",
                common::BUNDLE
            ),
        );
        if ignored {
            put(seed, ".gitignore", "plugins/\n");
        }
        u.fx.upstream.push("plugins");
        fs::create_dir_all(u.fx.root.join("plugins")).unwrap();
        fs::create_dir_all(u.fx.h(".config")).unwrap();
        std::os::unix::fs::symlink(u.fx.root.join("plugins"), u.fx.h(".config/plugins")).unwrap();
        let tool = Remote::new(u.fake.path(), "tool");
        put(&tool.seed, "README", "v1\n");
        tool.push("v1");
        put(
            seed,
            "base/modules/extra/module.toml",
            &format!(
                "{}\n[[resources]]\nid = \"tool\"\nkind = \"package\"\nadapter = \"git-checkout/v1\"\n[resources.value]\nurl = \"{}\"\npath = \".config/plugins/tool\"\n",
                common::EXTRA,
                tool.origin()
            ),
        );
        u.fx.upstream.push("declare the checkout");
        let o = u.sync(&[]);
        assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
        let s = stdout(&o);
        let note = "is a dotfiles source checkout; sync updates it";
        if ignored {
            assert!(u.fx.root.join("plugins/tool/.git").exists(), "{s}");
            assert!(s.contains("  current checkouts"), "{s}");
            assert!(!s.contains(note), "{s}");
        } else {
            // The same rule at plan time: the packages scope refuses it, and nothing is cloned.
            assert!(!u.fx.root.join("plugins/tool").exists(), "{s}");
            assert!(s.contains("E_MANIFEST_INVALID"), "{s}");
            assert!(s.contains("  blocked checkouts"), "{s}");
            assert!(s.contains(note), "{s}");
        }
    }
}

/// A checkout that a nested source declares needs a grant for its url: sync's `checkouts` row is
/// blocked with the `--trust-origin` command, and nothing is fetched (docs/sync.md, "Source
/// identities").
#[test]
fn a_checkout_that_a_nested_source_declares_is_blocked_without_a_grant() {
    let u = Up::new(r#"["checkouts"]"#);
    let tool = Remote::new(u.fake.path(), "tool");
    put(&tool.seed, "README", "v1\n");
    tool.push("v1");
    // Cloned by hand, so the row reaches the grant check.
    let copy = u.fx.h("x/tool");
    fs::create_dir_all(copy.parent().unwrap()).unwrap();
    git(
        u.fake.path(),
        &["clone", "-q", &tool.origin(), copy.to_str().unwrap()],
    );
    put(&tool.seed, "README", "v2\n");
    tool.push("v2");
    let before = git(&copy, &["rev-parse", "--short", "HEAD"]);
    let ext = Remote::new(u.fx.work.path(), "ext");
    put(
        &ext.seed,
        "modules/work/module.toml",
        &format!(
            "{WORK}\n[[resources]]\nid = \"tool\"\nkind = \"package\"\nadapter = \"git-checkout/v1\"\n[resources.value]\nurl = \"{}\"\npath = \"x/tool\"\n",
            tool.origin()
        ),
    );
    put(&ext.seed, "modules/work/files/profile", "work=1\n");
    let pin = ext.push("ext initial");
    let seed = &u.fx.upstream.seed;
    put(seed, "base/bundle.toml", BUNDLE_WITH_EXT);
    put(
        seed,
        "profiles/t-01.toml",
        &format!(
            "{}updaters = [\"checkouts\"]\n",
            common::PROFILE.replace("modules = [\"extra\"]", "modules = [\"extra\", \"work\"]")
        ),
    );
    put(
        seed,
        "dotfiles-manager.lock",
        &lock_for(&[
            (&u.fx.origin(), None, "."),
            (&ext.origin(), Some(&pin), "base/ext"),
        ]),
    );
    u.fx.upstream.push("add the ext source");
    u.fx.trust(&ext.origin());
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  blocked checkouts"), "{s}");
    assert!(
        s.contains(&format!(
            "    note: E_SOURCE_UNTRUSTED: no grant for {}; review it, then run dfm sync --trust-origin '{}'",
            tool.origin(),
            tool.origin()
        )),
        "{s}"
    );
    assert!(!copy.join(".git/FETCH_HEAD").exists());
    assert_eq!(git(&copy, &["rev-parse", "--short", "HEAD"]), before);
}

/// Owner decision of 2026-11-12: `skills` needs no source record and no grant. It runs the
/// latest CLI.
#[test]
fn skills_runs_without_a_record_or_a_grant() {
    let u = Up::new(r#"["skills"]"#);
    let mise = u.fake.path().join("bin/mise");
    fs::write(
        &mise,
        format!(
            "#!/bin/sh\nprintf 'mise %s\\n' \"$*\" >> {}\n",
            u.st("log").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&mise, fs::Permissions::from_mode(0o755)).unwrap();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  current skills"), "{s}");
    assert!(!s.contains("E_SOURCE_UNTRUSTED"), "{s}");
    assert_eq!(u.log(), "mise exec -- npx --yes skills@latest update\n");
}

#[test]
fn a_second_copy_shows_the_version_brew_left() {
    // codex runs before brew; the note is read after both.
    let u = Up::new(r#"["codex", "brew"]"#);
    fs::write(u.st("list-codex"), "codex 0.164.0\n").unwrap();
    fs::write(u.st("outdated-codex"), "").unwrap();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  updated brew"), "{s}");
    assert!(
        s.contains("  note: codex second copy: Homebrew cask codex 0.165.0"),
        "{s}"
    );
    assert!(!s.contains("Homebrew cask codex 0.164.0"), "{s}");
}

/// DFM-25 (C01 slice 5): `lefthook install` runs in the bound checkout, and a failure there does
/// not stop the next declared updater.
#[test]
fn a_failing_lefthook_install_in_the_bound_checkout_does_not_stop_the_next_updater() {
    let u = Up::new(r#"["lefthook", "claude"]"#);
    let log = u.st("log");
    fs::write(
        u.fake.path().join("bin/lefthook"),
        format!(
            "#!/bin/sh\nprintf 'lefthook %s | pwd=%s\\n' \"$*\" \"$(/bin/pwd)\" >> {}\nexit 1\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(
        u.fake.path().join("bin/lefthook"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  failed lefthook"), "{s}");
    assert!(s.contains("  current claude"), "{s}");
    let root = u.fx.root.canonicalize().unwrap();
    let log = u.log();
    assert!(
        log.lines()
            .any(|l| l == format!("lefthook install | pwd={}", root.display())),
        "{log}"
    );
    assert!(log.contains("claude update"), "{log}");
}

/// DFM-25 (C05): an updater that writes through a dfm link in HOME into the bound checkout
/// changes the tracked file the link reaches. Its row fails and the note names the file in the
/// checkout, not the link (docs/upgrade.md, "Tracked files").
#[test]
fn an_updater_that_writes_a_tracked_file_through_a_home_link_fails_and_names_the_checkout_path() {
    let u = Up::new(r#"["claude"]"#);
    let o = u.sync(&["--no-upgrade"]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let link = u.fx.h(".config/git/config");
    let tracked = u.fx.root.join("base/modules/core/files/gitconfig");
    assert_eq!(
        fs::canonicalize(&link).unwrap(),
        fs::canonicalize(&tracked).unwrap()
    );
    fs::write(u.st("write-claude"), link.to_str().unwrap()).unwrap();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  failed claude"), "{s}");
    let root = fs::canonicalize(&u.fx.root).unwrap();
    let named = |r: &Path| {
        s.contains(&format!(
            "    note: E_CONFLICT: claude changed the tracked file {}/base/modules/core/files/gitconfig (M); it is left in place, not reverted, staged or committed",
            r.display()
        ))
    };
    assert!(named(&u.fx.root) || named(&root), "{s}");
    assert!(!s.contains(&link.display().to_string()), "{s}");
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(fs::read_to_string(&tracked).unwrap().ends_with("changed\n"));
}

/// Starts a sync whose `brew upgrade --formula uv` hangs, with `brew deps` printing `deps`,
/// waits until codex ran beside it, then stops the run and returns its standard output.
fn codex_beside_a_hanging_brew(deps: &str) -> String {
    let u = Up::new(r#"["brew", "codex"]"#);
    fs::write(u.st("outdated-uv"), "").unwrap();
    fs::write(u.st("brew-deps"), deps).unwrap();
    let child = u
        .command(&[])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let t0 = std::time::Instant::now();
    // codex's step receipt is written when its row is recorded, so its row precedes the stop.
    while !(u.st("started-brew").exists()
        && u.fx.receipt_docs().iter().any(|r| {
            r["command"] == "upgrade-step" && r["operations"][0]["resource"] == "updater:codex"
        }))
    {
        assert!(t0.elapsed().as_secs() < 60, "{}", u.log());
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let kill = Command::new("/bin/kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let o = child.wait_with_output().unwrap();
    assert_eq!(code(&o), 130, "{}", stdout(&o));
    stdout(&o)
}

#[test]
fn an_updater_whose_formulae_brew_does_not_touch_runs_beside_brew_upgrade() {
    let s = codex_beside_a_hanging_brew(
        "git: gettext pcre2\nlefthook: \nmise: \nopenssh: openssl@4\nuv: \nreadline: \n",
    );
    in_order(&s, &["  current codex", "  pending brew"]);
}

fn breakable_git(u: &Up) {
    let p = u.fake.path().join("bin/git");
    fs::write(
        &p,
        format!(
            "#!/bin/sh\nst={}\nif [ -e \"$st/git-broken\" ]; then echo refused >> \"$st/git-refused\"; exit 1; fi\nexec /usr/bin/git \"$@\"\n",
            u.fake.path().join("st").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
}

fn codex_parked_beside_brew(git_stays_broken: bool) -> String {
    let u = Up::new(r#"["brew", "codex"]"#);
    breakable_git(&u);
    fs::write(u.st("outdated-uv"), "").unwrap();
    fs::write(u.st("park"), "").unwrap();
    fs::write(
        u.st("brew-deps"),
        "git: gettext pcre2\nlefthook: \nmise: \nopenssh: openssl@4\nuv: \nreadline: \n",
    )
    .unwrap();
    if git_stays_broken {
        fs::write(u.st("git-stays-broken"), "").unwrap();
    }
    let child = u
        .command(&[])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let t0 = std::time::Instant::now();
    while fs::read_to_string(u.st("git-refused"))
        .unwrap_or_default()
        .lines()
        .count()
        < 2
    {
        assert!(t0.elapsed().as_secs() < 60, "{}", u.log());
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(u.log().contains("codex update"), "{}", u.log());
    fs::write(u.st("release"), "").unwrap();
    let o = child.wait_with_output().unwrap();
    let s = stdout(&o);
    assert_eq!(code(&o), 0, "{s}\n{}", stderr(&o));
    s
}

#[test]
fn a_row_whose_tracked_read_fails_while_brew_runs_is_read_again_when_brew_ends() {
    let s = codex_parked_beside_brew(false);
    assert!(!s.contains("could not be checked"), "{s}");
    in_order(&s, &["upgrade:\n", " brew ", "  current codex"]);
}

#[test]
fn a_parked_row_that_still_cannot_be_read_after_brew_fails() {
    let s = codex_parked_beside_brew(true);
    in_order(
        &s,
        &[
            "upgrade:\n",
            "  failed brew",
            "the tracked files could not be checked after brew",
            "  failed codex",
            "the tracked files could not be checked after codex",
        ],
    );
}

/// Runs `["brew", "codex"]` to its end and checks that codex started after brew's last command.
fn codex_waits_for_brew(u: &Up) {
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let log = u.log();
    let brew_end = log.rfind("brew outdated").expect(&log);
    assert!(log.find("codex update").expect(&log) > brew_end, "{log}");
}

#[test]
fn an_updater_whose_formula_brew_upgrades_waits_for_brew() {
    let u = Up::new(r#"["brew", "codex"]"#);
    fs::write(u.st("outdated-git"), "").unwrap();
    fs::write(u.st("brew-deps"), "git: gettext\n").unwrap();
    codex_waits_for_brew(&u);
}

#[test]
fn an_updater_whose_formula_depends_on_an_upgraded_one_waits_for_brew() {
    let u = Up::new(r#"["brew", "codex"]"#);
    fs::write(u.st("outdated-uv"), "").unwrap();
    fs::write(u.st("upgrade-ok"), "").unwrap();
    fs::write(u.st("brew-deps"), "git: gettext uv\n").unwrap();
    codex_waits_for_brew(&u);
}

#[test]
fn every_dependent_waits_for_brew_when_its_dependencies_cannot_be_read() {
    // No `brew-deps` marker: the look-alike's `brew deps` exits 1.
    let u = Up::new(r#"["brew", "codex"]"#);
    fs::write(u.st("outdated-uv"), "").unwrap();
    fs::write(u.st("upgrade-ok"), "").unwrap();
    codex_waits_for_brew(&u);
}

#[test]
fn a_blocked_updater_that_changed_a_tracked_file_fails_its_row() {
    let u = Up::new(r#"["claude"]"#);
    let o = u.sync(&["--no-upgrade"]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let tracked = u.fx.root.join("profiles/t-01.toml");
    put(
        &u.fx.home.path().join(".local/bin"),
        "claude",
        &format!(
            "#!/bin/sh\n[ \"$1\" = --version ] && echo changed >> {}\nexit 0\n",
            tracked.display()
        ),
    );
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  failed claude"), "{s}");
    assert!(
        s.contains("    note: claude --version printed no version"),
        "{s}"
    );
    assert!(
        s.contains("    note: E_CONFLICT: claude changed the tracked file "),
        "{s}"
    );
}

/// A tracked file that changes while two updaters run is charged to both: each row fails and
/// names the overlap, because the guard sees the change, not its author.
#[test]
fn a_tracked_change_while_updaters_overlap_fails_each_of_them() {
    let u = Up::new(r#"["claude", "codex"]"#);
    let o = u.sync(&["--no-upgrade"]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let tracked = u.fx.root.join("profiles/t-01.toml");
    fs::write(u.st("write-claude"), tracked.to_str().unwrap()).unwrap();
    fs::write(u.st("hang-codex"), "").unwrap();
    let child = u
        .command(&[])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // claude's step receipt is written after the snapshot that saw its change.
    let t0 = std::time::Instant::now();
    while !(u.st("started-codex").exists()
        && u.fx.receipt_docs().iter().any(|r| {
            r["command"] == "upgrade-step" && r["operations"][0]["resource"] == "updater:claude"
        }))
    {
        assert!(
            t0.elapsed().as_secs() < 60,
            "claude never ended beside codex\n{}",
            u.log()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let kill = Command::new("/bin/kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let o = child.wait_with_output().unwrap();
    let s = stdout(&o);
    assert_eq!(code(&o), 130, "{s}");
    let note = "profiles/t-01.toml changed (M) while claude, codex ran; it is left in place, not reverted, staged or committed";
    in_order(&s, &["  failed claude", note, "  failed codex", note]);
    assert!(s.contains("  upgrade: failed=2"), "{s}");
}

/// DFM-25 (C05, G5): an updater that changes a tracked file in the bound checkout fails its
/// row with the file named. The change stays, unstaged and uncommitted.
#[test]
fn an_updater_that_changes_a_tracked_file_fails_its_row_and_leaves_the_change() {
    let u = Up::new(r#"["claude"]"#);
    let o = u.sync(&["--no-upgrade"]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let tracked = u.fx.root.join("profiles/t-01.toml");
    let before = fs::read_to_string(&tracked).unwrap();
    fs::write(u.st("write-claude"), tracked.to_str().unwrap()).unwrap();
    let head = u.fx.head();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  failed claude"), "{s}");
    assert!(
        s.contains("    note: E_CONFLICT: claude changed the tracked file "),
        "{s}"
    );
    assert!(
        s.contains(
            "profiles/t-01.toml (M); it is left in place, not reverted, staged or committed"
        ),
        "{s}"
    );
    assert!(s.contains("  upgrade: failed=1"), "{s}");
    assert!(s.contains("\nwarning: upgrade claude failed: "), "{s}");
    assert_eq!(
        fs::read_to_string(&tracked).unwrap(),
        format!("{before}changed\n")
    );
    assert_eq!(
        git(
            &u.fx.root,
            &["status", "--porcelain", "--untracked-files=no"]
        ),
        " M profiles/t-01.toml"
    );
    assert_eq!(u.fx.head(), head);
    let r = u.upgrade_receipts();
    let ops = r.last().unwrap()["operations"].as_array().unwrap().clone();
    assert_eq!(ops[0]["status"], "failed", "{ops:?}");
    assert!(
        ops[0]["error"].as_str().unwrap().contains("E_CONFLICT"),
        "{ops:?}"
    );
}

/// DFM-25 (C05, G5): a tracked file that was already modified before the updaters keeps its
/// status line when an updater rewrites it. The content hash still shows the change.
#[test]
fn an_updater_that_rewrites_an_already_modified_file_fails_its_row() {
    let u = Up::new(r#"["claude"]"#);
    let o = u.sync(&["--no-upgrade"]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let tracked = u.fx.root.join("base/modules/extra/files/zshrc");
    fs::write(&tracked, "export A=2\n").unwrap();
    fs::write(u.st("write-claude"), tracked.to_str().unwrap()).unwrap();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  failed claude"), "{s}");
    assert!(
        s.contains("base/modules/extra/files/zshrc (M); it is left in place"),
        "{s}"
    );
    assert_eq!(
        fs::read_to_string(&tracked).unwrap(),
        "export A=2\nchanged\n"
    );
    // Without a rewrite the same modified file passes.
    fs::remove_file(u.st("write-claude")).unwrap();
    let o = u.sync(&[]);
    assert!(stdout(&o).contains("  current claude"), "{}", stdout(&o));
}

/// DFM-25 (G6): a declared updater that cannot run stays in the listing, the rows, the summary
/// and the receipt as `blocked`; it is never dropped from the update set.
#[test]
fn a_blocked_updater_is_listed_and_counted_not_dropped() {
    let u = Up::new(r#"["opencode", "claude"]"#);
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  opencode: blocked: not installed at "), "{s}");
    assert!(s.contains("  blocked opencode ("), "{s}");
    assert!(s.contains("  current claude"), "{s}");
    assert!(s.contains("  upgrade: current=1 blocked=1"), "{s}");
    assert!(
        s.contains("\nwarning: upgrade opencode blocked: not installed at "),
        "{s}"
    );
    let r = u.upgrade_receipts();
    let ops: Vec<(&str, &str)> = r[0]["operations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| {
            (
                o["resource"].as_str().unwrap(),
                o["status"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        ops,
        [
            ("updater:opencode", "blocked"),
            ("updater:claude", "current")
        ]
    );
}

#[test]
fn sync_runs_updaters_when_nothing_changes() {
    let u = Up::new(r#"["claude"]"#);
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    u.clear_log();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("nothing to change: no approval needed"), "{s}");
    assert!(s.contains("  current claude"), "{s}");
    assert!(u.log().contains("claude update"), "{}", u.log());
}

#[test]
fn no_upgrade_skips_every_updater() {
    let u = Up::new(r#"["claude", "brew"]"#);
    let o = u.sync(&["--no-upgrade"]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert_eq!(u.log(), "");
    let s = stdout(&o);
    assert!(s.contains("upgrade: skipped (--no-upgrade)"), "{s}");
    assert!(u.upgrade_receipts().is_empty());
}

#[test]
fn preview_lists_read_only_candidates_without_modifying_provider_state() {
    let u = Up::new(r#"["claude", "brew"]"#);
    fs::write(u.st("outdated-codex"), "").unwrap();
    let o = u.sync(&["--preview"]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  claude: would run claude update"), "{s}");
    assert!(s.contains("  brew: would run brew update"), "{s}");
    assert!(
        s.contains("candidate: cask codex 0.164.0 -> 0.165.0"),
        "{s}"
    );
    assert!(
        s.contains("candidate: candidate versions unavailable before execution"),
        "{s}"
    );
    assert!(u.st("outdated-codex").exists());
    assert_eq!(u.log(), "");
    assert!(u.upgrade_receipts().is_empty());
}

#[test]
fn profile_without_updaters_says_so() {
    let u = Up::new("");
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(
        stdout(&o).contains("upgrade: none declared in the profile"),
        "{}",
        stdout(&o)
    );
    assert_eq!(u.log(), "");
    assert!(u.upgrade_receipts().is_empty());
}

#[test]
fn a_failed_updater_warns_and_exits_0() {
    let u = Up::new(r#"["codex", "claude"]"#);
    fs::write(u.st("fail-codex"), "").unwrap();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  failed codex"), "{s}");
    assert!(u.log().contains("claude update"), "{}", u.log());
    let last = s.lines().last().unwrap();
    assert!(
        last.starts_with("warning: upgrade codex failed: codex update exited 1"),
        "{s}"
    );
}

#[test]
fn strict_upgrade_reports_aggregate_failure_after_finishing_remaining_updaters() {
    let u = Up::new(r#"["codex", "claude"]"#);
    fs::write(u.st("fail-codex"), "").unwrap();
    let o = u.sync(&["--strict-upgrade"]);
    assert_eq!(code(&o), 1, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stdout(&o).contains("result: failed"));
    assert!(stdout(&o).contains("warning: upgrade codex failed"));
    assert!(u.log().contains("claude update"));
    fs::remove_file(u.st("fail-codex")).unwrap();
    assert_eq!(code(&u.sync(&["--strict-upgrade"])), 0);
}

#[test]
fn a_refused_sync_runs_no_updater() {
    let u = Up::new(r#"["claude"]"#);
    // An origin the grants do not hold is refused before any fetch.
    fs::remove_file(u.fx.h(".local/state/dotfiles-manager/state/grants.json")).unwrap();
    let o = u.sync(&[]);
    assert_ne!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert_eq!(u.log(), "");
}

#[test]
fn a_scope_that_fails_after_publication_runs_no_updater() {
    let u = Up::new(r#"["claude"]"#);
    fs::write(u.fake.path().join("bin/brew"), common::providers::FAKE_BREW).unwrap();
    fs::write(u.fake.path().join("fail"), "").unwrap();
    put(
        &u.fx.upstream.seed,
        "base/modules/extra/module.toml",
        &format!(
            "{}\n[[resources]]\nid = \"atuin\"\nkind = \"package\"\nadapter = \"homebrew/v1\"\n[resources.value]\nname = \"atuin\"\nupdate_policy = \"rolling\"\ndowngrade = \"forbid\"\n",
            common::EXTRA
        ),
    );
    u.fx.upstream.push("declare a package");
    let o = u.sync(&[]);
    let s = stdout(&o);
    assert_eq!(code(&o), 1, "{s}\n{}", stderr(&o));
    assert!(s.contains("  packages: failed"), "{s}");
    let brew = fs::read_to_string(u.fake.path().join("log")).unwrap_or_default();
    assert!(brew.contains("brew install"), "{brew}");
    assert_eq!(u.log(), "");
    assert!(
        u.fx.receipt_docs()
            .iter()
            .all(|r| r["command"] != "upgrade" && r["command"] != "upgrade-step")
    );
}

#[test]
fn a_stale_digest_runs_no_updater() {
    let u = Up::new(r#"["claude"]"#);
    let o = u.sync(&["--yes-plan", &"0".repeat(64)]);
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_PLAN_STALE"), "{}", stderr(&o));
    assert_eq!(u.log(), "");
    assert!(u.upgrade_receipts().is_empty());
}

#[test]
fn a_grant_without_a_digest_runs_no_updater() {
    let u = Up::new(r#"["claude"]"#);
    let o = u.sync(&["--trust-origin", &u.fx.origin()]);
    assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stderr(&o).contains("E_APPROVAL_REQUIRED"), "{}", stderr(&o));
    assert_eq!(u.log(), "");
    assert!(u.upgrade_receipts().is_empty());
}

#[test]
fn a_completed_updater_is_auditable_after_a_hard_stop() {
    // side-channels conflicts with every updater, so it waits for claude and never starts.
    let u = Up::new(r#"["claude", "side-channels"]"#);
    let o = u
        .command_env(&[("DFM_FAILPOINT", "sync-after-upgrade-step:abort")], &[])
        .output()
        .unwrap();
    assert!(!o.status.success());
    assert!(u.upgrade_receipts().is_empty());
    let steps: Vec<_> =
        u.fx.receipt_docs()
            .into_iter()
            .filter(|r| r["command"] == "upgrade-step")
            .collect();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0]["operations"][0]["resource"], "updater:claude");
    assert_eq!(
        steps[0]["operations"][0]["upgrade"]["after_version"],
        "2.1.311 (Claude Code)"
    );
}

#[test]
fn the_upgrade_receipt_records_each_updater() {
    let u = Up::new(r#"["codex", "claude"]"#);
    fs::write(u.st("fail-codex"), "").unwrap();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let r = u.upgrade_receipts();
    assert_eq!(r.len(), 1, "{r:?}");
    let steps: Vec<_> =
        u.fx.receipt_docs()
            .into_iter()
            .filter(|r| r["command"] == "upgrade-step")
            .collect();
    assert_eq!(steps.len(), 2);
    for step in steps {
        let op = &step["operations"][0];
        assert!(r[0]["operations"].as_array().unwrap().contains(op));
        assert!(
            step["op_id"]
                .as_str()
                .unwrap()
                .starts_with(r[0]["op_id"].as_str().unwrap())
        );
    }
    assert_eq!(
        r[0]["operations"][1]["upgrade"]["before_version"],
        "2.1.311 (Claude Code)"
    );
    assert_eq!(
        r[0]["operations"][1]["upgrade"]["after_version"],
        "2.1.311 (Claude Code)"
    );
    let ops = r[0]["operations"].as_array().unwrap();
    let rows: Vec<(&str, &str, &str)> = ops
        .iter()
        .map(|o| {
            (
                o["resource"].as_str().unwrap(),
                o["adapter"].as_str().unwrap(),
                o["status"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("updater:codex", "updater/v1", "failed"),
            ("updater:claude", "updater/v1", "current")
        ]
    );
    assert_eq!(r[0]["result"]["outcome"], "failed");
    assert_eq!(r[0]["result"]["exit_code"], 1);
}

/// Starts a plain sync, waits until `claude update` and `codex update` both started (they do
/// not conflict, so they run at the same time), sends SIGINT and returns the run.
fn interrupted(u: &Up) -> Output {
    fs::write(u.st("hang-claude"), "").unwrap();
    fs::write(u.st("hang-codex"), "").unwrap();
    let child = u
        .command(&[])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let t0 = std::time::Instant::now();
    while !(u.st("started-claude").exists() && u.st("started-codex").exists()) {
        assert!(
            t0.elapsed().as_secs() < 60,
            "claude and codex update never both started"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let kill = Command::new("/bin/kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let o = child.wait_with_output().unwrap();
    for name in [
        "hang-claude",
        "hang-codex",
        "started-claude",
        "started-codex",
    ] {
        fs::remove_file(u.st(name)).unwrap();
    }
    o
}

/// The stop's exit, the pending rows, their warnings and the receipt.
fn assert_stopped(u: &Up, o: &Output) {
    let s = stdout(o);
    assert_eq!(code(o), 130, "{s}\n{}", stderr(o));
    assert!(s.contains("  pending claude"), "{s}");
    assert!(s.contains("  pending codex"), "{s}");
    assert!(s.contains("\nwarning: upgrade claude pending"), "{s}");
    assert!(s.contains("\nwarning: upgrade codex pending"), "{s}");
    assert_eq!(u.upgrade_receipts().len(), 1);
}

/// A stop request during one claude plugin update ends the row as pending, and no later plugin
/// update starts.
#[test]
fn a_stop_during_a_claude_plugin_update_starts_no_later_plugin() {
    let u = Up::new(r#"["claude"]"#);
    fs::write(
        u.st("plugins-claude"),
        r#"[{"id":"a@m","scope":"user","installPath":"/x/a"},{"id":"b@m","scope":"user","installPath":"/x/b"}]"#,
    )
    .unwrap();
    fs::write(u.st("hang-plugin-claude"), "").unwrap();
    let child = u
        .command(&[])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let t0 = std::time::Instant::now();
    while !u.st("started-plugin-claude").exists() {
        assert!(
            t0.elapsed().as_secs() < 60,
            "the plugin update never started\n{}",
            u.log()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let kill = Command::new("/bin/kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let o = child.wait_with_output().unwrap();
    let s = stdout(&o);
    assert_eq!(code(&o), 130, "{s}");
    assert!(s.contains("  pending claude"), "{s}");
    let log = u.log();
    assert!(
        log.contains("claude plugin update --json --scope user a@m"),
        "{log}"
    );
    assert!(!log.contains("b@m"), "{log}");
}

#[test]
fn updaters_that_do_not_conflict_run_at_the_same_time() {
    let u = Up::new(r#"["claude", "codex"]"#);
    fs::write(u.st("hang-claude"), "").unwrap();
    let child = u
        .command(&[])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // codex, declared after claude, runs and ends while claude update still runs.
    let t0 = std::time::Instant::now();
    // codex's step receipt is written when its row is recorded, so its row precedes the stop.
    while !(u.st("started-claude").exists()
        && u.fx.receipt_docs().iter().any(|r| {
            r["command"] == "upgrade-step" && r["operations"][0]["resource"] == "updater:codex"
        }))
    {
        assert!(
            t0.elapsed().as_secs() < 60,
            "codex did not run beside claude\n{}",
            u.log()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let kill = Command::new("/bin/kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let o = child.wait_with_output().unwrap();
    let s = stdout(&o);
    assert_eq!(code(&o), 130, "{s}");
    in_order(&s, &["  current codex", "  pending claude"]);
    // The receipt keeps the declared order.
    let r = u.upgrade_receipts();
    let ops: Vec<&str> = r[0]["operations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["resource"].as_str().unwrap())
        .collect();
    assert_eq!(ops, ["updater:claude", "updater:codex"]);
}

#[test]
fn a_stop_leaves_the_updaters_that_wait_for_a_conflict_unstarted() {
    // checkouts runs git from the provider path, which brew may replace, so it waits for brew.
    let u = Up::new(r#"["brew", "checkouts"]"#);
    fs::write(u.st("outdated-uv"), "").unwrap();
    let child = u
        .command(&[])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let t0 = std::time::Instant::now();
    while !u.st("started-brew").exists() {
        assert!(t0.elapsed().as_secs() < 60, "brew upgrade never started");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let kill = Command::new("/bin/kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let o = child.wait_with_output().unwrap();
    let s = stdout(&o);
    assert_eq!(code(&o), 130, "{s}");
    in_order(
        &s,
        &[
            "  pending brew",
            "  pending checkouts (0.0 s)",
            "    note: not started: the run was stopped",
        ],
    );
}

#[test]
fn an_interrupted_upgrade_does_not_block_the_next_sync() {
    let u = Up::new(r#"["claude", "codex"]"#);
    let o = interrupted(&u);
    assert_stopped(&u, &o);
    u.clear_log();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let log = u.log();
    assert!(
        log.contains("claude update") && log.contains("codex update"),
        "{log}"
    );
}

#[test]
fn an_interrupted_upgrade_after_nothing_to_change_exits_with_the_stop() {
    let u = Up::new(r#"["claude", "codex"]"#);
    let o = u.sync(&["--no-upgrade"]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let o = interrupted(&u);
    assert!(stdout(&o).contains("nothing to change"), "{}", stdout(&o));
    assert_stopped(&u, &o);
}

#[test]
fn an_updater_that_asks_the_terminal_fails_instead_of_waiting() {
    let u = Up::new(r#"["claude"]"#);
    fs::write(u.st("tty-claude"), "").unwrap();
    // `script` gives the run a controlling terminal, as an owner's shell does.
    let cmd = u.command(&[]);
    let mut c = Command::new("/usr/bin/script");
    c.arg("-q").arg("/dev/null").arg(cmd.get_program());
    c.args(cmd.get_args());
    c.env_clear();
    for (k, v) in cmd.get_envs() {
        if let Some(v) = v {
            c.env(k, v);
        }
    }
    use std::os::unix::process::CommandExt;
    let mut child = c
        .process_group(0)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let t0 = std::time::Instant::now();
    let done = loop {
        if child.try_wait().unwrap().is_some() {
            break true;
        }
        if t0.elapsed().as_secs() >= 30 {
            break false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    if !done {
        let _ = Command::new("/bin/kill")
            .args(["-KILL", &format!("-{pid}")])
            .status();
    }
    let o = child.wait_with_output().unwrap();
    assert!(done, "sync waited at the terminal: {}", stdout(&o));
    // Output on a terminal is colored, so read the summary line.
    assert!(stdout(&o).contains("upgrade: failed=1"), "{}", stdout(&o));
}

fn gated_codex(u: &Up) {
    put(
        &u.fx
            .home
            .path()
            .join(".codex/packages/standalone/current/bin"),
        "codex",
        &format!(
            "#!/bin/sh\nst={}\ncase \"$1\" in\n  --version) echo 'codex-cli 0.164.0' ;;\n  update) i=0; while [ ! -e \"$st/release\" ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done ;;\nesac\n",
            u.fake.path().join("st").display()
        ),
    );
}

fn wait_for_step(u: &Up, name: &str) {
    let t0 = std::time::Instant::now();
    let resource = format!("updater:{name}");
    while !u.fx.receipt_docs().iter().any(|r| {
        r["command"] == "upgrade-step" && r["operations"][0]["resource"] == resource.as_str()
    }) {
        assert!(t0.elapsed().as_secs() < 60, "no step receipt for {name}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn an_upgrade_step_error_starts_no_more_updaters_and_records_the_running_ones() {
    let u = Up::new(r#"["claude", "codex", "side-channels"]"#);
    gated_codex(&u);
    let child = u
        .command_env(&[("DFM_FAILPOINT", "sync-after-upgrade-step:error")], &[])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_step(&u, "claude");
    fs::write(u.st("release"), "").unwrap();
    let o = child.wait_with_output().unwrap();
    let s = stdout(&o);
    assert_ne!(code(&o), 0, "{s}");
    assert!(s.contains("  upgrade: failed (E_IO_FAILED)"), "{s}");
    let steps: Vec<String> =
        u.fx.receipt_docs()
            .into_iter()
            .filter(|r| r["command"] == "upgrade-step")
            .map(|r| r["operations"][0]["resource"].as_str().unwrap().to_string())
            .collect();
    assert_eq!(steps.len(), 2, "{steps:?}");
    assert!(steps.contains(&"updater:codex".to_string()), "{steps:?}");
    assert!(!s.contains("side-channels ("), "{s}");
    assert!(u.upgrade_receipts().is_empty());
}

#[test]
fn a_halted_upgrade_step_keeps_the_warnings_of_the_rows_before_it() {
    let u = Up::new(r#"["claude", "codex"]"#);
    gated_codex(&u);
    fs::write(u.st("fail-claude"), "").unwrap();
    let child = u
        .command(&[])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_step(&u, "claude");
    let receipts = u.fx.h(".local/state/dotfiles-manager/state/receipts");
    fs::set_permissions(&receipts, fs::Permissions::from_mode(0o500)).unwrap();
    fs::write(u.st("release"), "").unwrap();
    let o = child.wait_with_output().unwrap();
    fs::set_permissions(&receipts, fs::Permissions::from_mode(0o700)).unwrap();
    let s = stdout(&o);
    assert_ne!(code(&o), 0, "{s}");
    assert!(s.contains("  upgrade: failed ("), "{s}");
    assert!(
        s.contains("\nwarning: upgrade claude failed: claude update exited 1"),
        "{s}"
    );
}

#[test]
fn an_upgrade_step_error_keeps_the_scope_summary() {
    let u = Up::new(r#"["claude"]"#);
    let o = u
        .command_env(&[("DFM_FAILPOINT", "sync-before-upgrade-lock:error")], &[])
        .output()
        .unwrap();
    let s = stdout(&o);
    assert_ne!(code(&o), 0, "{s}");
    assert!(s.contains("scopes:\n  config: ok"), "{s}");
    assert!(s.contains("  upgrade: failed ("), "{s}");
    assert_eq!(u.log(), "");
}

#[test]
fn no_upgrade_with_preview_is_allowed() {
    let u = Up::new(r#"["claude"]"#);
    let o = u.sync(&["--preview", "--no-upgrade"]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(
        stdout(&o).contains("upgrade: skipped (--no-upgrade)"),
        "{}",
        stdout(&o)
    );
}

#[test]
fn no_upgrade_twice_is_a_usage_error() {
    let u = Up::new("");
    let o = u.sync(&["--no-upgrade", "--no-upgrade"]);
    assert_eq!(code(&o), 2, "{}\n{}", stdout(&o), stderr(&o));
    assert!(
        stderr(&o).contains("--no-upgrade given twice"),
        "{}",
        stderr(&o)
    );
}

#[test]
fn a_blocked_scope_still_runs_the_upgrade() {
    let l = Life::new();
    let st = l.fake.path().join("st");
    fs::create_dir_all(&st).unwrap();
    fs::write(st.join("claude"), "2.1.311 (Claude Code)\n").unwrap();
    let claude = l.fx.h(".local/bin/claude");
    fs::create_dir_all(claude.parent().unwrap()).unwrap();
    fs::write(&claude, native_tool("claude", "update", &st)).unwrap();
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
    let seed = &l.fx.upstream.seed;
    put(
        seed,
        "profiles/t-01.toml",
        &format!(
            "{}updaters = [\"claude\"]\n",
            common::PROFILE.replace("modules = [\"extra\"]", "modules = [\"extra\", \"life\"]")
        ),
    );
    // A template change is a re-render that the secrets scope skips without a session.
    put(
        seed,
        "base/modules/life/files/personal.env.tpl",
        "TOKEN={{ op://vault/item/field }}\nMORE=1\n",
    );
    l.fx.upstream.push("declare claude; the template changes");
    l.sign_in(false);
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(
        s.contains("  secrets: skipped: no session (life.token)"),
        "{s}"
    );
    assert!(s.contains("  current claude 2.1.311 (Claude Code)"), "{s}");
    assert!(s.contains("  upgrade: current=1"), "{s}");
    assert!(s.contains("\nwarning: secrets skipped"), "{s}");
}

/// The owner's decision of 2026-10-31: a trial does not hold brew. brew upgrades a trial's cask
/// with everything else, as if the trial were adopted.
#[test]
fn an_active_homebrew_trial_leaves_the_brew_run_unchanged() {
    let u = Up::new(r#"["brew"]"#);
    let o = u.sync(&["--no-upgrade"]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let o = Command::new(BIN)
        .env_clear()
        .arg("--home")
        .arg(u.fx.home.path())
        .args(["__record-trial", "--id", "trial-codex", "--tool", "codex"])
        .arg("--baseline-path")
        .arg(u.fx.h(".config/codex"))
        .output()
        .unwrap();
    assert_eq!(code(&o), 0, "{}", stderr(&o));
    let record =
        u.fx.h(".local/state/dotfiles-manager/state/trials/trial-codex.json");
    let mut t: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    t["package"] = serde_json::json!({"adapter": "homebrew/v1", "name": "codex"});
    fs::write(&record, serde_json::to_vec(&t).unwrap()).unwrap();
    fs::write(u.st("outdated-codex"), "").unwrap();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  updated brew"), "{s}");
    assert!(!s.contains("trial"), "{s}");
    assert!(u.log().contains("brew upgrade --cask codex"), "{}", u.log());
}

#[test]
fn an_unreadable_trial_record_leaves_the_brew_run_unchanged() {
    let u = Up::new(r#"["brew", "claude"]"#);
    let trials = u.fx.h(".local/state/dotfiles-manager/state/trials");
    fs::create_dir_all(&trials).unwrap();
    fs::write(trials.join("t-bad.json"), "not json").unwrap();
    let o = u.sync(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("  current brew"), "{s}");
    assert!(!s.contains("trial record"), "{s}");
    let log = u.log();
    assert!(log.contains("brew update"), "{log}");
    assert!(log.contains("claude update"), "{log}");
}

#[test]
fn an_unfinished_trial_record_leaves_the_brew_run_unchanged() {
    let u = Up::new(r#"["brew"]"#);
    // A missing trials directory refuses the run before any scope (E_STORAGE_INVALID, the
    // store's rule for every writer); an interrupted trial write reaches the upgrade step.
    let trials = u.fx.h(".local/state/dotfiles-manager/state/trials");
    fs::write(trials.join(".t-new.json.1.tmp"), "{").unwrap();
    let o = u.sync(&[]);
    let s = stdout(&o);
    assert_eq!(code(&o), 0, "{s}\n{}", stderr(&o));
    assert!(u.log().contains("brew update"), "{}", u.log());
    assert!(s.contains("  current brew"), "{s}");
    assert!(!s.contains("trial record"), "{s}");
}

#[test]
fn the_upgrade_step_reads_the_updaters_again_under_its_lock() {
    let u = Up::new(r#"["claude", "codex"]"#);
    let o = u.sync(&["--no-upgrade"]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    // The next run has nothing to change and parks before the upgrade lock.
    let release = u.fake.path().join("release-upgrade");
    let parked = u
        .command_env(
            &[(
                "DFM_FAILPOINT",
                &format!("sync-before-upgrade-lock:wait-{}", release.display()),
            )],
            &[],
        )
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let reached = release.with_extension("reached");
    let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !reached.exists() {
        assert!(
            std::time::Instant::now() < end,
            "the failpoint was not reached"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // Meanwhile the published profile drops claude and adds brew, which the review did not list.
    put(
        &u.fx.root,
        "profiles/t-01.toml",
        &format!("{}updaters = [\"codex\", \"brew\"]\n", common::PROFILE),
    );
    fs::write(&release, "go").unwrap();
    let o = parked.wait_with_output().unwrap();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let log = u.log();
    assert!(!log.contains("claude update"), "{log}");
    assert!(log.contains("codex update"), "{log}");
    // The codex row's second-copy check asks `brew list`; the brew updater never ran.
    assert!(!log.contains("brew update"), "{log}");
}

#[test]
fn a_stop_during_brew_upgrade_starts_no_other_brew_command() {
    let u = Up::new(r#"["brew"]"#);
    fs::write(u.st("outdated-uv"), "").unwrap();
    let child = u
        .command(&[])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let started = u.st("started-brew");
    let t0 = std::time::Instant::now();
    while !started.exists() {
        assert!(t0.elapsed().as_secs() < 60, "brew upgrade never started");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let kill = Command::new("/bin/kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let o = child.wait_with_output().unwrap();
    assert_eq!(code(&o), 130, "{}", stdout(&o));
    assert!(stdout(&o).contains("  pending brew"), "{}", stdout(&o));
    let log = u.log();
    assert_eq!(
        log.lines().last(),
        Some("brew upgrade --formula uv"),
        "{log}"
    );
}

#[test]
fn a_service_restart_after_a_withheld_configuration_takeover_is_withheld_too() {
    let l = Life::new();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    // bar reads a settings file the owner already holds and the ledger does not record: its
    // merge is a takeover, withheld without --allow-adopt. The restart bar was asked for must
    // not run on the file the run did not write.
    fs::write(l.fake.path().join("brew-bar"), "started").unwrap();
    fs::create_dir_all(l.fx.h(".claude")).unwrap();
    fs::write(l.fx.h(".claude/settings.json"), "{\"theme\":\"dark\"}\n").unwrap();
    fs::set_permissions(
        l.fx.h(".claude/settings.json"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    l.push_module(
        "\n[[resources]]\nid = \"settings\"\nkind = \"merge\"\nadapter = \"claude-settings/v1\"\ntarget = \".claude/settings.json\"\n[resources.value.managed]\noutputStyle = \"STE\"\n\n[[resources]]\nid = \"bar\"\nkind = \"service\"\nadapter = \"brew-service/v1\"\n[resources.value]\nname = \"bar\"\nconfig = [\".claude/settings.json\"]\n",
        &[],
        "bar reads the merged settings",
    );
    let takeover = "life.settings@.claude/settings.json";
    let restart = ["--restart", "life.bar"];
    let o = l.plain(&restart);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    in_order(
        &s,
        &[
            &format!("withheld: {takeover} (needs --allow-adopt)"),
            &format!("withheld: life.bar@service (runs after withheld {takeover})"),
            "plan digest: ",
            &format!("  config: withheld ({takeover})"),
            "  services: withheld (life.bar@service)",
            "result: ok",
            "warning: services withheld: life.bar@service, after a withheld operation of an earlier scope",
        ],
    );
    assert!(!l.log().contains("brew services restart"), "{}", l.log());
    assert_eq!(
        fs::read_to_string(l.fx.h(".claude/settings.json")).unwrap(),
        "{\"theme\":\"dark\"}\n"
    );
    // With the takeover approved, the merge runs first and the restart after it.
    let o = l.plain(&["--restart", "life.bar", "--allow-adopt", takeover]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    in_order(&stdout(&o), &["  config: ok", "  services: ok"]);
    assert!(l.log().contains("brew services restart bar"), "{}", l.log());
}

/// DFM-33: `sync` before the owner commits an adoption copies the dirty checkout into staging,
/// so the adopted link is current, not a removal or a conflict.
#[test]
fn sync_after_adopt_before_the_commit_keeps_the_link_current() {
    let fx = Fx::new();
    let bin = fx.work.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let scanner = bin.join("gitleaks");
    fs::write(&scanner, common::providers::FAKE_GITLEAKS).unwrap();
    fs::set_permissions(&scanner, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let run = |args: &[&str]| {
        Command::new(BIN)
            .env_clear()
            .env("DFM_PROVIDER_PATH", &path)
            .arg("--home")
            .arg(fx.home.path())
            .args(args)
            .output()
            .unwrap()
    };
    // A trial with no provider package (the harness record), so no Brewfile line is needed.
    let dir = fx.h(".config/tuicr");
    let o = run(&[
        "__record-trial",
        "--id",
        "trial-tuicr",
        "--tool",
        "tuicr",
        "--baseline-path",
        dir.to_str().unwrap(),
    ]);
    assert_eq!(code(&o), 0, "{}", stderr(&o));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("config.toml"), "theme = 1\n").unwrap();
    let adopt = [
        "adopt",
        "trial-tuicr",
        "--module",
        "core",
        "--root",
        fx.root_arg(),
    ];
    let p = run(&[&adopt[..], &["--preview"]].concat());
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let o = run(&[&adopt[..], &["--yes-plan", &digest_of(&p)]].concat());
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let o = fx.preview();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    let t = stdout(&o);
    assert!(
        t.lines()
            .any(|l| l.contains("current") && l.contains("core.config-tuicr-config-toml@")),
        "{t}"
    );
    assert!(!t.contains("remove@core.config-tuicr"), "{t}");
    assert!(!t.contains("blocked"), "{t}");
}

/// A blocked configuration part refuses the whole run before publication (docs/sync.md, "A
/// blocked packages, secrets or services plan", and exit 3): no later part runs.
#[test]
fn a_blocked_configuration_part_refuses_the_run_before_publication() {
    let l = Life::new();
    let (head, receipts, log) = (l.fx.head(), l.receipt_commands(), l.log());
    l.push_link();
    // A directory where the new link goes: the configuration part is blocked.
    fs::create_dir_all(l.fx.h(".config/life/notes/inner")).unwrap();
    let blocked = "E_CONFLICT life.notes (.config/life/notes, target) in base/modules/life/module.toml: .config/life/notes is a directory where a link is needed";
    let p = l.preview(&[]);
    assert_eq!(code(&p), 3, "{}\n{}", stdout(&p), stderr(&p));
    assert!(stderr(&p).contains(blocked), "{}", stderr(&p));
    for o in [l.sync(&digest_of(&p), &[]), l.plain(&[])] {
        assert_eq!(code(&o), 3, "{}\n{}", stdout(&o), stderr(&o));
        assert!(
            stderr(&o).contains(&format!("error: {blocked}")),
            "{}",
            stderr(&o)
        );
        assert!(stdout(&o).ends_with("result: blocked\n"), "{}", stdout(&o));
    }
    // Nothing was published, nothing ran, and no receipt was written.
    assert_eq!(l.fx.head(), head);
    assert!(!l.fx.h(".config/life/notes").is_symlink());
    let new = &l.log()[log.len()..];
    for effect in ["brew install", "op inject", "launchctl bootstrap"] {
        assert!(!new.contains(effect), "a blocked sync ran {effect}:\n{new}");
    }
    assert_eq!(l.receipt_commands(), receipts);
}

/// `doctor`, `state check` and recovery read the one `sync` receipt and the journal of a
/// combined run (docs/state.md, "The `sync` receipt").
#[test]
fn doctor_state_check_and_recovery_read_the_state_a_sync_run_leaves() {
    let l = Life::new();
    let o = l.approved(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert_eq!(
        l.receipt_commands().last().map(String::as_str),
        Some("sync")
    );
    let doctor = || l.run(&["doctor", "--root", l.fx.root_arg()]);
    let check = || l.run(&["state", "check"]);
    let o = doctor();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(
        stdout(&o).contains("detail: sync ok (exit 0) finished"),
        "{}",
        stdout(&o)
    );
    assert!(!stdout(&o).contains("ERROR"), "{}", stdout(&o));
    let o = check();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stdout(&o).ends_with("state ok\n"), "{}", stdout(&o));
    // A sync that dies between an operation's intent and its effect leaves an open intent.
    l.push_link();
    let p = l.preview(&[]);
    assert_eq!(code(&p), 0, "{}\n{}", stdout(&p), stderr(&p));
    let receipts = l.receipt_commands();
    let o = l.run_env(
        &[("DFM_FAILPOINT", "apply-before-effect:abort")],
        &["sync", "--root", l.fx.root_arg(), "-y", &digest_of(&p)],
    );
    assert!(!o.status.success(), "{}\n{}", stdout(&o), stderr(&o));
    assert_eq!(l.receipt_commands(), receipts);
    let o = check();
    assert_eq!(code(&o), 1, "{}\n{}", stdout(&o), stderr(&o));
    assert!(
        stdout(&o).contains("E_OP_INTERRUPTED journal.jsonl: operation create-dir"),
        "{}",
        stdout(&o)
    );
    let o = doctor();
    assert_eq!(code(&o), 1, "{}\n{}", stdout(&o), stderr(&o));
    assert!(
        stdout(&o).contains("ERROR   E_OP_INTERRUPTED intent"),
        "{}",
        stdout(&o)
    );
    let o = l.run(&["state", "recover"]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(stdout(&o).contains(" as failed"), "{}", stdout(&o));
    let o = check();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    // The next sync completes the run and writes its own `sync` receipt.
    let o = l.plain(&[]);
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(l.fx.h(".config/life/notes").is_symlink());
    assert_eq!(l.receipt_commands().len(), receipts.len() + 1);
    assert_eq!(
        l.receipt_commands().last().map(String::as_str),
        Some("sync")
    );
    let o = doctor();
    assert_eq!(code(&o), 0, "{}\n{}", stdout(&o), stderr(&o));
    assert!(!stdout(&o).contains("ERROR"), "{}", stdout(&o));
}

/// A `script/v1` declaration in the published tree: plain `dfm sync` blocks it without a grant
/// and installs it with one, through the `curl` look-alike and the real `sandbox-exec` (DFM-83).
#[test]
fn sync_installs_a_declared_script_tool_only_with_its_grant() {
    use common::providers::{FAKE_CURL, FAKE_SANDBOX_EXEC};
    const URL: &str = "https://boat.dev/install";
    if !Path::new("/usr/bin/sandbox-exec").exists() || common::is_root() {
        common::skip("needs sandbox-exec and a non-root user");
        return;
    }
    let fx = Fx::new();
    let providers = fx.work.path().join("providers");
    let bin = providers.join("bin");
    fs::create_dir_all(&bin).unwrap();
    // /usr/bin stays off the provider path, so the curl look-alike is not shadowed.
    for (name, body) in [
        ("curl", FAKE_CURL),
        ("sandbox-exec", FAKE_SANDBOX_EXEC),
        ("git", "#!/bin/sh\nexec /usr/bin/git \"$@\"\n"),
    ] {
        let p = bin.join(name);
        fs::write(&p, body).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(
        providers.join("curl-body"),
        "#!/bin/sh\nset -e\n/bin/mkdir -p \"$HOME/.boat\" \"$HOME/.local/bin\"\nprintf '#!/bin/sh\\n' > \"$HOME/.boat/boat\"\n/bin/chmod 755 \"$HOME/.boat/boat\"\n/bin/ln -s \"$HOME/.boat/boat\" \"$HOME/.local/bin/boat\"\n",
    )
    .unwrap();
    let tmp = fx.h("tmp");
    fs::create_dir_all(&tmp).unwrap();
    let seed = &fx.upstream.seed;
    let manifest = format!(
        "{}\n[[resources]]\nid = \"boat\"\nkind = \"package\"\nadapter = \"script/v1\"\n[resources.value]\nurl = \"{URL}\"\neffective_url = \"{URL}\"\nshell = \"sh\"\nbinary = \".local/bin/boat\"\n",
        common::EXTRA
    );
    put(seed, "base/modules/extra/module.toml", &manifest);
    fx.upstream.push("declare boat");
    let run = |args: &[&str]| {
        Command::new(BIN)
            .env_clear()
            .env("DFM_PROVIDER_PATH", &bin)
            .env("DFM_LOGIN_SHELL", "/bin/sh")
            .env("USER", "t")
            .env("TMPDIR", &tmp)
            .arg("--home")
            .arg(fx.home.path())
            .args(["sync", "--root", fx.root_arg()])
            .args(args)
            .output()
            .unwrap()
    };
    let log = || fs::read_to_string(providers.join("log")).unwrap_or_default();
    let all = |o: &Output| format!("{}\n{}", stdout(o), stderr(o));
    // No grant: the packages row is blocked with the command; the rest runs and nothing is
    // fetched.
    let o = run(&[]);
    assert_eq!(code(&o), 0, "{}", all(&o));
    assert!(
        all(&o).contains(&format!("dfm sync --trust-origin 'script:{URL}'")),
        "{}",
        all(&o)
    );
    assert!(!fx.h(".local/bin/boat").exists());
    assert!(!log().contains("curl "), "{}", log());
    let o = run(&["--trust-origin", &format!("script:{URL}")]);
    assert_eq!(code(&o), 3, "{}", all(&o));
    assert!(
        fx.grants()
            .contains(&format!("\"script\":\"script:{URL}\"")),
        "{}",
        fx.grants()
    );
    // With the grant: one fetch under the lock, the script runs sandboxed, the tool is there.
    let o = run(&[]);
    assert_eq!(code(&o), 0, "{}", all(&o));
    assert!(fx.h(".local/bin/boat").exists(), "{}", all(&o));
    assert_eq!(log().matches("curl ").count(), 1, "{}", log());
    assert!(log().contains("/run-sync-"), "{}", log());
    // The next sync finds it current and runs nothing.
    let o = run(&[]);
    assert_eq!(code(&o), 0, "{}", all(&o));
    assert_eq!(log().matches("curl ").count(), 1, "{}", log());
}
