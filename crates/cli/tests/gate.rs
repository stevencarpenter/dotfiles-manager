//! Structural gate tests: crate layout, OS separation and distribution.

mod common;

use common::repo_root;
use std::fs;
use std::path::Path;
use std::process::Command;

fn rs_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

#[test]
fn the_isolated_build_is_enabled_for_this_run() {
    // Through a variable: the value is a build-time constant, which is the point of the test.
    let enabled = std::hint::black_box(cfg!(feature = "test-isolation"));
    assert!(
        enabled,
        "this run skipped the CLI tests that require test-isolation. Run `just check-tests` for the full suite or `cargo test --locked -p dfm-cli --features test-isolation --test gate` for this target"
    );
}

#[test]
fn the_documented_fixture_count_is_the_real_one() {
    let doc = fs::read_to_string(repo_root().join("docs/bootstrap.md")).unwrap();
    let said: usize = doc
        .split("Shared checker fixtures (")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .expect("docs/bootstrap.md states the fixture count");
    let real = fs::read_dir(repo_root().join("tests/fixtures/build-controls/cases"))
        .unwrap()
        .filter(|e| e.as_ref().unwrap().path().is_dir())
        .count();
    assert_eq!(said, real, "update the count in docs/bootstrap.md");
}

#[test]
fn os_bound_names_stay_in_platform_macos() {
    let forbidden = [
        "/usr/bin",
        "/bin/",
        "/opt/homebrew",
        "/Users/",
        "Library/",
        "dscl",
        "NFSHomeDirectory",
        "launchctl",
        "homebrew",
        "xcode",
    ];
    // No OS-bound name in `model` or `engine`.
    let mut files = Vec::new();
    for krate in ["model", "engine"] {
        let before = files.len();
        rs_files(&repo_root().join(format!("crates/{krate}/src")), &mut files);
        assert!(files.len() > before, "no sources found for {krate}");
    }
    for f in files {
        // Compared without regard to case, so `Xcode` and `Homebrew` are caught too.
        let text = fs::read_to_string(&f).unwrap().to_lowercase();
        for needle in forbidden {
            assert!(
                !text.contains(&needle.to_lowercase()),
                "{} names {needle}",
                f.display()
            );
        }
    }
}

#[test]
fn bootstrap_script_literals_match_the_platform_crate() {
    let sh = fs::read_to_string(repo_root().join("scripts/bootstrap.sh")).unwrap();
    let value = |key: &str| -> String {
        let line = sh
            .lines()
            .find(|l| l.starts_with(&format!("{key}=")))
            .unwrap_or_else(|| panic!("{key} missing"));
        line[key.len() + 1..]
            .split_whitespace()
            .next()
            .unwrap()
            .to_string()
    };
    assert_eq!(value("DATA_REL"), dfm_platform_macos::DATA_DIR);
    assert_eq!(value("CACHE_REL"), dfm_platform_macos::CACHE_DIR);
    assert_eq!(value("SYSPATH"), dfm_platform_macos::SYSTEM_PATH.join(":"));
}

#[test]
fn test_isolation_is_never_in_default_or_the_release_graph() {
    let manifest = fs::read_to_string(repo_root().join("crates/cli/Cargo.toml")).unwrap();
    assert!(
        !manifest
            .lines()
            .any(|l| l.trim_start().starts_with("default")),
        "cli declares default features"
    );
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let o = Command::new(cargo)
        .current_dir(repo_root())
        .args([
            "tree",
            "--locked",
            "--offline",
            "-p",
            "dfm-cli",
            "-e",
            "normal,build",
            "-f",
            "{p} {f}",
        ])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let tree = String::from_utf8_lossy(&o.stdout);
    assert!(tree.contains("dfm-cli"), "{tree}");
    assert!(
        !tree.contains("test-isolation"),
        "release graph enables test-isolation:\n{tree}"
    );
    // The engine's abort and wait code exists only with this feature.
    assert!(
        tree.contains("dfm-engine") && !tree.contains("failpoints"),
        "release graph enables failpoints:\n{tree}"
    );
}

/// The host triple, from `rustc -vV`. `cargo metadata --filter-platform` with it needs only the
/// packages a build for this machine downloads, so the test also runs offline with a fresh
/// CARGO_HOME after a plain build (without the filter it wants every target's packages).
fn host_triple() -> String {
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let o = Command::new(rustc).arg("-vV").output().unwrap();
    String::from_utf8_lossy(&o.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .expect("rustc -vV prints a host line")
        .trim()
        .to_string()
}

fn metadata() -> serde_json::Value {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let o = Command::new(cargo)
        .current_dir(repo_root())
        .args([
            "metadata",
            "--locked",
            "--offline",
            "--format-version",
            "1",
            "--filter-platform",
        ])
        .arg(host_triple())
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    serde_json::from_slice(&o.stdout).unwrap()
}

/// Every registry dependency of every workspace member, of every kind (normal, dev, build), is
/// pinned to one exact version (`=`). A target-specific dependency is refused, and nothing but
/// the binary crate depends on the binary crate. Which crates are direct dependencies is not
/// restricted: the owner removed that rule on 2026-10-31 (DFM-79, DESIGN.md section 11).
#[test]
fn every_registry_dependency_is_pinned_to_an_exact_version() {
    let m = metadata();
    let packages = m["packages"].as_array().unwrap();
    for id in m["workspace_members"].as_array().unwrap() {
        let p = packages.iter().find(|p| p["id"] == *id).unwrap();
        let name = p["name"].as_str().unwrap();
        for d in p["dependencies"].as_array().unwrap() {
            let dep = d["name"].as_str().unwrap();
            assert!(
                d["target"].is_null(),
                "{name}: target-specific dependency {dep}"
            );
            assert!(
                name == "dfm-cli" || dep != "dfm-cli",
                "{name} depends on dfm-cli"
            );
            if d["path"].is_null() {
                let req = d["req"].as_str().unwrap();
                assert!(
                    req.starts_with('=') && !req.contains(','),
                    "{name}: {dep} is not pinned with = (got {req})"
                );
            }
        }
    }
}

/// libc is used by one module only (the signal handler). It is already in the lock file as
/// rustix's dependency. The engine asks for no default features.
#[test]
fn libc_is_one_exact_version_with_no_default_features_and_one_resolved_package() {
    let m = metadata();
    let ids = m["packages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["name"] == "libc")
        .count();
    assert_eq!(ids, 1, "exactly one libc version");
    let engine = m["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "dfm-engine")
        .unwrap();
    let dep = engine["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == "libc")
        .unwrap();
    assert_eq!(dep["uses_default_features"], false);
    assert!(dep["features"].as_array().unwrap().is_empty());
}

/// The source of a file without `//` comments and without the text inside string literals (a
/// crude scan, a guard rail: the compiler lint is the enforcement). The keyword is built in the
/// tests, so this file does not contain it itself.
fn code_only(text: &str) -> String {
    let (mut out, mut in_str, mut chars) = (String::new(), false, text.chars().peekable());
    while let Some(c) = chars.next() {
        match (in_str, c) {
            (true, '\\') => {
                chars.next();
            }
            (true, '"') => in_str = false,
            (true, _) => {}
            (false, '"') => in_str = true,
            (false, '/') if chars.peek() == Some(&'/') => {
                for d in chars.by_ref() {
                    if d == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            (false, _) => out.push(c),
        }
    }
    out
}

fn has_keyword(code: &str, word: &str) -> bool {
    code.match_indices(word).any(|(i, _)| {
        let before = code[..i].chars().next_back();
        let after = code[i + word.len()..].chars().next();
        let ident = |c: char| c.is_alphanumeric() || c == '_';
        !before.is_some_and(ident) && !after.is_some_and(ident)
    })
}

/// DFM-47: the lint attribute layer. Text that names the lint may appear only in the crate roots
/// and in the signal module, and the exceptions are one `expect` each on `install`,
/// `kill_child`, `new_session`, `foreground_group`, `take_terminal` and `terminal_is_ours`. This
/// reads raw text, so a comment, a raw string or a character literal cannot hide an attribute.
#[test]
fn the_unsafe_lint_is_named_only_in_the_crate_roots_and_on_the_six_signal_functions() {
    let lint = ["un", "safe_code"].concat();
    let roots = [
        "crates/model/src/lib.rs",
        "crates/platform_macos/src/lib.rs",
        "crates/cli/src/lib.rs",
        "crates/cli/src/main.rs",
    ];
    let mut files = Vec::new();
    rs_files(&repo_root().join("crates"), &mut files);
    for f in &files {
        let rel = f.strip_prefix(repo_root()).unwrap().display().to_string();
        let t = fs::read_to_string(f).unwrap();
        let named = t.contains(&lint);
        let allowed = roots.contains(&rel.as_str())
            || rel == "crates/engine/src/lib.rs"
            || rel == "crates/engine/src/signal.rs";
        assert!(!named || allowed, "{rel} names {lint}");
    }
    let forbid = format!("#![forbid({lint})]");
    for root in roots {
        let t = fs::read_to_string(repo_root().join(root)).unwrap();
        assert_eq!(t.matches(&lint).count(), 1, "{root}");
        assert!(t.contains(&forbid), "{root} lacks {forbid}");
    }
    let engine = fs::read_to_string(repo_root().join("crates/engine/src/lib.rs")).unwrap();
    assert_eq!(engine.matches(&lint).count(), 1);
    assert!(engine.contains(&format!("#![deny({lint})]")));
    // The signal module: one `expect` each, directly on `pub fn install` (the handlers), on
    // `pub(crate) fn kill_child` (ending a provider child, DFM-22) and on
    // `pub(crate) fn new_session` (an updater child without a terminal, DFM-31), on
    // `pub(crate) fn foreground_group` and `pub(crate) fn take_terminal` (a script trial child
    // that reads the terminal, DFM-81), on `pub fn terminal_is_ours` (the check of that
    // handoff), and no `allow`.
    let module = fs::read_to_string(repo_root().join("crates/engine/src/signal.rs")).unwrap();
    let flat: String = module.split_whitespace().collect::<Vec<_>>().join(" ");
    let functions = [
        "pub fn install()",
        "pub(crate) fn kill_child(",
        "pub(crate) fn new_session(",
        "pub(crate) fn foreground_group(",
        "pub(crate) fn take_terminal(",
        "pub fn terminal_is_ours(",
    ];
    assert_eq!(module.matches(&lint).count(), functions.len(), "{module}");
    assert!(
        !flat.contains(&format!("allow({lint}")),
        "signal.rs allows {lint}"
    );
    let mut rest = flat.as_str();
    for want in functions {
        let at = rest
            .find(&format!("#[expect( {lint}, reason = "))
            .or_else(|| rest.find(&format!("#[expect({lint}, reason = ")))
            .unwrap_or_else(|| panic!("signal.rs lacks the expect attribute for {want}"));
        let after = &rest[at..];
        let end = after.find("fn ").unwrap();
        // The attribute sits directly on the function: nothing else is declared between them.
        assert!(
            after[..end].matches("fn ").count() == 0
                && after[end..].starts_with(
                    want.trim_start_matches("pub(crate) ")
                        .trim_start_matches("pub ")
                ),
            "the expect is not on {want}: {}",
            &after[..end.min(200)]
        );
        rest = &after[end..];
    }
    let manifest = fs::read_to_string(repo_root().join("Cargo.toml")).unwrap();
    assert!(manifest.contains(&format!("{lint} = \"deny\"")));
}

/// DFM-47: the keyword layer, a second check behind the lint layer. Comments and string literals
/// are stripped by a crude scan.
#[test]
fn the_unsafe_keyword_appears_only_in_the_engine_signal_module() {
    let word = ["un", "safe"].concat();
    let mut files = Vec::new();
    rs_files(&repo_root().join("crates"), &mut files);
    let mut seen = Vec::new();
    for f in &files {
        if has_keyword(&code_only(&fs::read_to_string(f).unwrap()), &word) {
            seen.push(f.strip_prefix(repo_root()).unwrap().display().to_string());
        }
    }
    assert_eq!(seen, ["crates/engine/src/signal.rs"], "{seen:?}");
    // Every block carries its safety argument.
    let module = fs::read_to_string(repo_root().join("crates/engine/src/signal.rs")).unwrap();
    let blocks = module.matches(&format!("{word} {{")).count();
    assert!(blocks > 0 && module.matches("// SAFETY:").count() >= blocks);
}

/// DFM-47 C03: only the mutating path of `apply` installs the handlers. The call is in one place
/// and it comes after the preview return, the lock and no earlier. `trial` (DFM-32) starts a
/// provider before it decides anything, so it arms them once, before its first probe; `adopt`
/// (DFM-33) does the same before its first scan.
#[test]
fn only_the_mutating_path_of_apply_installs_the_signal_handlers() {
    let mut files = Vec::new();
    rs_files(&repo_root().join("crates"), &mut files);
    let mut callers: Vec<_> = files
        .iter()
        // The runner tests install the handlers to get the process-group mode; they are tests.
        .filter(|f| {
            !f.ends_with("crates/engine/src/signal.rs")
                && !f.ends_with("tests/gate.rs")
                && !f.ends_with("tests/runner.rs")
        })
        .filter(|f| fs::read_to_string(f).unwrap().contains("signal::install("))
        .map(|f| f.strip_prefix(repo_root()).unwrap().display().to_string())
        .collect();
    // Directory order is not sorted.
    callers.sort();
    // sync arms them before its first updater when no scope ran (docs/upgrade.md).
    assert_eq!(
        callers,
        [
            "crates/cli/src/adopt_cmd.rs",
            "crates/cli/src/apply_cmd.rs",
            "crates/cli/src/purge_cmd.rs",
            "crates/cli/src/sync_cmd.rs",
            "crates/cli/src/trial_cmd.rs",
            "crates/cli/src/trial_cmd/script.rs"
        ]
    );
    // `purge` (DFM-34) probes the providers before it decides, so it arms them once first.
    let purge = fs::read_to_string(repo_root().join("crates/cli/src/purge_cmd.rs")).unwrap();
    assert_eq!(purge.matches("signal::install(").count(), 1);
    assert!(
        purge.find("signal::install(").unwrap() < purge.find("decide(&facts, &readable)").unwrap()
    );
    // `adopt` (DFM-33) runs gitleaks, git and brew before it decides, so it arms them once first.
    let adopt = fs::read_to_string(repo_root().join("crates/cli/src/adopt_cmd.rs")).unwrap();
    assert_eq!(adopt.matches("signal::install(").count(), 1);
    assert!(adopt.find("signal::install(").unwrap() < adopt.find("let first = decide(").unwrap());
    let sync = fs::read_to_string(repo_root().join("crates/cli/src/sync_cmd.rs")).unwrap();
    assert_eq!(sync.matches("signal::install(").count(), 1);
    assert!(sync.find("signal::install(").unwrap() < sync.find("updater::run(").unwrap());
    let trial = fs::read_to_string(repo_root().join("crates/cli/src/trial_cmd.rs")).unwrap();
    assert_eq!(trial.matches("signal::install(").count(), 1);
    assert!(trial.find("signal::install(").unwrap() < trial.find("find_owner(&runner").unwrap());
    // The script trial (DFM-81) arms them before the PATH check and the fetch. The needles name
    // the calls in `run`, not the definitions earlier in the file.
    let script =
        fs::read_to_string(repo_root().join("crates/cli/src/trial_cmd/script.rs")).unwrap();
    assert_eq!(script.matches("signal::install(").count(), 1);
    let install = script.find("signal::install(").unwrap();
    assert!(install < script.find("on_path(&layout.home").unwrap());
    assert!(install < script.find("fetch(&runner").unwrap());
    let t = fs::read_to_string(repo_root().join("crates/cli/src/apply_cmd.rs")).unwrap();
    let at = |needle: &str| {
        let i = t
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} is missing"));
        assert_eq!(t.matches(needle).count(), 1, "{needle:?} is not unique");
        i
    };
    // Two calls install the handlers: the `arm` closure of `run_inner`, for the scopes that start
    // a provider child before the lock, and the guarded call of `execute_locked`, for the run
    // under the lock.
    let installs: Vec<usize> = t
        .match_indices("signal::install(")
        .map(|(i, _)| i)
        .collect();
    assert_eq!(installs.len(), 2, "{installs:?}");
    let (inner, locked) = (at("fn run_inner("), at("fn execute_locked("));
    assert!(inner < installs[0] && installs[0] < locked);
    // `run_inner` arms once, only for a provider scope, before its first child (the first plan).
    let arms: Vec<usize> = t.match_indices("arm()").map(|(i, _)| i).collect();
    assert_eq!(arms.len(), 1, "{arms:?}");
    assert!(at("if args.scope != Scope::Config {") < arms[0]);
    assert!(arms[0] < at("first = load_resolved("));
    // `execute_locked` installs them when nothing did yet, before the first write.
    assert!(locked < installs[1]);
    let guard = at("if !dfm_engine::signal::installed() {");
    assert!(guard < installs[1]);
    assert!(
        t[guard..installs[1]]
            .trim_start_matches("if !dfm_engine::signal::installed() {")
            .trim()
            .strip_suffix("dfm_engine::")
            .is_some_and(str::is_empty),
        "the guard is not directly before the install"
    );
    assert!(installs[1] < at("apply(&run, &locked)"));
    // `run_inner` runs the plan only after the preview returned, the lock and the second plan
    // (which runs `id -u`).
    let call = t[inner..locked]
        .find("execute_locked(")
        .map(|i| inner + i)
        .unwrap();
    assert!(at("if args.preview {") < call);
    assert!(at("Store::open_write_with(") < call);
    assert!(at("let locked = plan_for(") < call);
    // `sync` runs the plan only under its writer lock and after the plan of the published tree.
    let call = sync.find("apply_cmd::execute_locked(").unwrap();
    assert_eq!(sync.matches("apply_cmd::execute_locked(").count(), 1);
    for needle in [
        "Store::open_write_with(sys, &layout, fail.clone(), false)",
        "plan_staged(ctx, &binding, (&root, &rel), &root, args)",
    ] {
        assert_eq!(sync.matches(needle).count(), 1, "{needle:?}");
        assert!(sync.find(needle).unwrap() < call, "{needle:?}");
    }
}

/// rustix is the one crate allowed to reach the OS, through its safe fs API only. Its resolved
/// features must be exactly these. A deny-list would miss a new feature.
#[test]
fn rustix_is_resolved_with_exactly_the_alloc_fs_and_std_features() {
    let m = metadata();
    let ids: Vec<&serde_json::Value> = m["packages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["name"] == "rustix")
        .map(|p| &p["id"])
        .collect();
    assert_eq!(ids.len(), 1, "exactly one rustix version: {ids:?}");
    let node = m["resolve"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == *ids[0])
        .unwrap();
    let mut features: Vec<&str> = node["features"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap())
        .collect();
    features.sort_unstable();
    assert_eq!(features, ["alloc", "fs", "std"]);
    // And the requested features and default-features flag of the one edge that names it.
    let engine = m["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "dfm-engine")
        .unwrap();
    let dep = engine["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == "rustix")
        .unwrap();
    assert_eq!(dep["uses_default_features"], false);
    let mut asked: Vec<&str> = dep["features"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap())
        .collect();
    asked.sort_unstable();
    assert_eq!(asked, ["fs", "std"]);
}

/// The environment variables only a `test-isolation` build reads.
const ISOLATION_NAMES: [&str; 6] = [
    "DFM_WIDTH",
    "DFM_FAILPOINT",
    "DFM_HOME",
    "DFM_BINDING",
    "DFM_PLATFORM",
    "DFM_PROVIDER_PATH",
];

#[test]
fn a_plain_release_build_of_every_target_has_no_test_isolation() {
    let target = common::TempDir::new("release-graph");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let build = |args: &[&str]| {
        let o = Command::new(&cargo)
            .current_dir(repo_root())
            .args(["build", "--locked", "--offline", "--target-dir"])
            .arg(target.path())
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    };
    build(&["--release", "--workspace", "--all-targets"]);
    let release_bin = target.path().join("release/dfm");
    let v = Command::new(&release_bin)
        .arg("--version")
        .output()
        .unwrap();
    let v = String::from_utf8_lossy(&v.stdout);
    assert!(
        v.starts_with("dfm ") && !v.contains("test-isolation"),
        "{v}"
    );
    // The isolation variables are compiled out: `width()` and `fail_from_env()` have no name to
    // read. The scan has a positive control, the isolated test binary, which must name all of
    // them, so a renamed or run-time-built variable cannot make the release scan pass vacuously.
    let isolated_bin = if cfg!(feature = "test-isolation") {
        Path::new(env!("CARGO_BIN_EXE_dfm")).to_owned()
    } else {
        build(&[
            "-p",
            "dfm-cli",
            "--bin",
            "dfm",
            "--features",
            "test-isolation",
        ]);
        target.path().join("debug/dfm")
    };
    let release = fs::read(&release_bin).unwrap();
    let isolated = fs::read(&isolated_bin).unwrap();
    let names_in = |bin: &[u8]| {
        ISOLATION_NAMES
            .into_iter()
            .filter(|n| bin.windows(n.len()).any(|w| w == n.as_bytes()))
            .collect::<Vec<_>>()
    };
    assert_eq!(names_in(&isolated), ISOLATION_NAMES, "the control binary");
    assert_eq!(names_in(&release), Vec::<&str>::new(), "the release binary");
    // The release `width()` is the default. `DFM_WIDTH` narrows the isolated table and does
    // nothing to the release one. HOME is a scratch directory that is not the account home, so
    // `doctor` stops at the HOME check and reads and writes nothing else.
    let home = common::TempDir::new("release-width");
    let doctor = |bin: &Path, width: Option<&str>| {
        let mut c = Command::new(bin);
        c.env_clear().env("HOME", home.path());
        if let Some(w) = width {
            c.env("DFM_WIDTH", w);
        }
        c.args(["doctor", "--root"])
            .arg(home.path())
            .output()
            .unwrap()
    };
    let (plain, narrow) = (doctor(&release_bin, None), doctor(&release_bin, Some("20")));
    assert_eq!(plain.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&plain.stdout).contains("E_HOME_MISMATCH"));
    assert_eq!(
        plain.stdout, narrow.stdout,
        "the release width ignores DFM_WIDTH"
    );
    assert_eq!(
        fs::read_dir(home.path()).unwrap().count(),
        0,
        "nothing was created"
    );
    let isolated_doctor = |width: Option<&str>| {
        let mut c = Command::new(&isolated_bin);
        c.env_clear().args(["--home", "/a b"]);
        if let Some(w) = width {
            c.env("DFM_WIDTH", w);
        }
        c.args(["doctor", "--root"])
            .arg(home.path())
            .output()
            .unwrap()
            .stdout
    };
    assert_ne!(
        isolated_doctor(None),
        isolated_doctor(Some("20")),
        "control: DFM_WIDTH changes the isolated table"
    );
    // The release binary has no `--home` flag, so it is a usage error before anything is read
    // or written. This does not run `apply`: it proves only that the flag is absent.
    let scratch = common::TempDir::new("release-apply");
    let o = Command::new(&release_bin)
        .env_clear()
        .env("DFM_HOME", scratch.path())
        .arg("--home")
        .arg(scratch.path())
        .args(["apply", "--root"])
        .arg(scratch.path())
        .output()
        .unwrap();
    assert_eq!(
        o.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(
        fs::read_dir(scratch.path()).unwrap().count(),
        0,
        "nothing was created"
    );
}

/// The `partition:` matrix lists of the hosted CI jobs (.github/workflows/contract-check.yml),
/// in order: the test job, then the install job. Each job passes its entry unchanged as
/// `DFM_TEST_PARTITION`, which scripts/check_all.sh turns into a nextest selection.
fn ci_partitions() -> Vec<Vec<String>> {
    let workflow =
        fs::read_to_string(repo_root().join(".github/workflows/contract-check.yml")).unwrap();
    let passed = workflow
        .lines()
        .filter(|l| l.trim() == "DFM_TEST_PARTITION: ${{ matrix.partition }}")
        .count();
    let lists: Vec<_> = workflow
        .lines()
        .filter_map(|l| {
            let list = l.trim_start().strip_prefix("partition: [")?;
            Some(
                list.trim_end()
                    .strip_suffix(']')
                    .unwrap()
                    .split(',')
                    .map(|n| n.trim().trim_matches('"').to_string())
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    assert_eq!(
        (lists.len(), passed),
        (2, 2),
        "one test and one install partition matrix, each passed as DFM_TEST_PARTITION"
    );
    lists
}

/// `<kind>:1/N` to `<kind>:N/N` (`count` or `hash`), the nextest partitions that together hold
/// every selected test.
fn partitions(kind: &str, total: usize) -> Vec<String> {
    (1..=total).map(|k| format!("{kind}:{k}/{total}")).collect()
}

/// Hosted CI builds the whole test set once into a nextest archive (scripts/check_all.sh,
/// step rust-archive). Each matrix entry lists the parts one job runs in turn: `solo` is the test
/// the script names in `solo_test`, and a `hash` partition holds a share of every other test.
/// Every test runs in exactly one job when the entries together hold `solo` and each partition 1
/// to N exactly once and the solo test exists. Every workspace test target is in the archive when
/// it needs no feature but test-isolation and the failpoints feature it switches on.
#[test]
fn every_cli_test_target_is_in_one_ci_shard() {
    let mut parts: Vec<String> = ci_partitions()
        .remove(0)
        .iter()
        .flat_map(|entry| entry.split_whitespace().map(str::to_string))
        .collect();
    parts.sort();
    let total = parts.len() - 1;
    let mut want = vec!["solo".to_string()];
    want.extend(partitions("hash", total));
    want.sort();
    assert_eq!(
        parts, want,
        "the test matrix entries of contract-check.yml together hold solo and each partition 1 to {total} exactly once"
    );
    let script = fs::read_to_string(repo_root().join("scripts/check_all.sh")).unwrap();
    let solo = script
        .lines()
        .find_map(|l| l.strip_prefix("solo_test="))
        .expect("scripts/check_all.sh names solo_test");
    let gate = fs::read_to_string(repo_root().join("crates/cli/tests/gate.rs")).unwrap();
    assert!(
        gate.contains(&format!("#[test]\nfn {solo}() {{")),
        "solo_test={solo} in scripts/check_all.sh names no test in crates/cli/tests/gate.rs"
    );
    let m = metadata();
    let members = m["workspace_members"].as_array().unwrap();
    let targets: Vec<_> = m["packages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| members.contains(&p["id"]))
        .flat_map(|p| p["targets"].as_array().unwrap())
        .filter(|t| t["kind"].as_array().unwrap().iter().any(|k| k == "test"))
        .collect();
    assert!(targets.iter().any(|t| t["name"] == "gate"), "{targets:?}");
    for t in targets {
        // test-isolation switches on dfm-engine/failpoints.
        let mut features = t["required-features"].as_array().into_iter().flatten();
        assert!(
            features.all(|f| f == "test-isolation" || f == "failpoints"),
            "{}: the archive enables only test-isolation and failpoints, so it would not build this target",
            t["name"]
        );
    }
}

/// Hosted CI runs the #[ignore]d install tests from the same archive in `count` partitions of
/// at most three tests (each builds the manager in release mode). The local path of
/// step_network_tests runs every ignored test of the workspace, so the tests stay in
/// crates/cli/tests/bootstrap.rs, where the install jobs expect them.
#[test]
fn every_ignored_test_is_in_one_install_shard() {
    let list = ci_partitions().remove(1);
    let total = list.len();
    assert_eq!(
        list,
        partitions("count", total),
        "list each install partition 1 to {total} once in contract-check.yml"
    );
    let mut files = Vec::new();
    for dir in [
        "crates/cli/tests",
        "crates/cli/src",
        "crates/engine",
        "crates/model",
        "crates/platform_macos",
    ] {
        rs_files(&repo_root().join(dir), &mut files);
    }
    let mut ignored = Vec::new();
    for f in files {
        let text = fs::read_to_string(&f).unwrap();
        let mut lines = text.lines();
        while let Some(l) = lines.next() {
            if l.trim_start().starts_with("#[ignore") {
                let name = lines
                    .find_map(|n| n.trim_start().strip_prefix("fn "))
                    .and_then(|n| n.split('(').next())
                    .unwrap()
                    .to_string();
                assert!(
                    f.ends_with("crates/cli/tests/bootstrap.rs"),
                    "{name}: the install jobs run only tests/bootstrap.rs; move it there"
                );
                ignored.push(name);
            }
        }
    }
    assert!(!ignored.is_empty());
    assert!(
        ignored.len() <= 3 * total,
        "{} install tests need at least {} partitions in contract-check.yml",
        ignored.len(),
        ignored.len().div_ceil(3)
    );
}
