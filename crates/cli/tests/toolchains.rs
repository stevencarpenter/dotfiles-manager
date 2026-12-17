//! `packages --update`: the rolling update of `mise/v1` and `uv-tool/v1` tools through the
//! isolated binary (DFM-24, docs/toolchains.md).
//!
//! Every run passes `--home <temp dir>` and an empty environment, plus `DFM_PROVIDER_PATH`
//! pointing at a directory with `mise`, `uv` and `brew` look-alikes. Each look-alike logs its
//! arguments and the provider variables it saw, lists what an `installed-<provider>` file
//! names, and changes that file only on an install or upgrade, so no real provider runs and
//! nothing reaches the network.

mod common;

use common::{TempDir, code, text};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_dfm");
const DUCKDB: &str = "extra.duckdb@package";
const GO: &str = "extra.go@package";
const JAVA: &str = "extra.java@package";
const NUV: &str = "extra.nuv@package";

/// Two rolling mise tools (one a version prefix), one held mise tool and one rolling uv tool.
const EXTRA: &str = r#"schema = 1
id = "extra"
platforms = ["macos", "linux"]
requires = []

[[resources]]
id = "duckdb"
kind = "package"
adapter = "mise/v1"
[resources.value]
name = "duckdb"
update_policy = "rolling"

[[resources]]
id = "go"
kind = "package"
adapter = "mise/v1"
[resources.value]
name = "go@1.27"
update_policy = "rolling"

[[resources]]
id = "java"
kind = "package"
adapter = "mise/v1"
[resources.value]
name = "java@21.0.2"
update_policy = "rolling"

[[resources]]
id = "nuv"
kind = "package"
adapter = "uv-tool/v1"
[resources.value]
name = "nuv"
update_policy = "rolling"
"#;

/// `mise ls --installed --json <tool>` answers from `installed-mise` (one `<tool> <version>`
/// line per installed version). `mise install <tool>@<selector>` adds the version `latest-mise`
/// names for the tool (`<prefix>.0` when a prefix does not match it, `2.0.0` when there is
/// none) unless that version is listed, as mise does; it never removes one. A bare tool name
/// exits 1 as a failed install, because real mise installs only the version its configuration
/// requests for a bare name, and the manager runs it with `MISE_NO_CONFIG=1`. The `fail` marker
/// makes an install fail. Any other subcommand (`prune`, `uninstall`, `upgrade`, `latest`)
/// exits 64, so a call to one fails its run.
const FAKE_MISE: &str = r#"#!/bin/sh
PATH=/usr/bin:/bin:$PATH
here=$(dirname "$0")
printf 'mise %s | yes=%s auto=%s noconfig=%s\n' "$*" "${MISE_YES:-unset}" "${MISE_NOT_FOUND_AUTO_INSTALL:-unset}" "${MISE_NO_CONFIG:-unset}" >> "$here/../log"
db="$here/../installed-mise"
case "$1" in
  ls)
    [ "$2 $3" = "--installed --json" ] || exit 64
    name=$4
    sep=""; printf '['
    grep "^$name " "$db" 2>/dev/null | while read -r _ ver _; do
      printf '%s{"version":"%s","installed":true}' "$sep" "$ver"; sep=","
    done
    printf ']\n'
    exit 0 ;;
  install)
    [ -e "$here/../fail" ] && { echo "mise ERROR PLANTED" >&2; exit 1; }
    case "$2" in *@*) ;; *) echo "mise ERROR no version requested for $2" >&2; exit 1 ;; esac
    tool=${2%%@*}; want=${2#*@}; [ "$want" = latest ] && want=""
    new=$(grep "^$tool " "$here/../latest-mise" 2>/dev/null | head -1 | cut -d' ' -f2)
    [ -z "$new" ] && new=2.0.0
    case "$want" in "") ;; *) case "$new" in "$want".*) ;; *) new="$want.0" ;; esac ;; esac
    grep -qx "$tool $new" "$db" 2>/dev/null || echo "$tool $new" >> "$db"
    exit 0 ;;
  *) exit 64 ;;
esac
"#;

/// `uv tool list` prints `<name> v<version>` and `- <name>` per line of `installed-uv`, or
/// `No tools installed`. `uv tool upgrade <name>` replaces the version with the one
/// `latest-uv` names (`2.0.0` when there is none); `uv tool install <name>` adds `1.0.0`.
/// `uv tool install "<name> @ <source>"` writes the receipt uv would for the tool the `uv-builds`
/// marker names: a `git` requirement `<url>?rev=<rev>` for `git+<url>@<rev>`, `<url>` with no
/// `?rev=` for a ref-less `git+<url>` (as uv records it), else a `directory` one. The `nopython` marker makes a change fail as uv does when no interpreter
/// is found and downloads are off.
const FAKE_UV: &str = r#"#!/bin/sh
PATH=/usr/bin:/bin:$PATH
here=$(dirname "$0")
printf 'uv %s | noconfig=%s offline=%s downloads=%s progress=%s nocache=%s\n' "$*" "${UV_NO_CONFIG:-unset}" "${UV_OFFLINE:-unset}" "${UV_PYTHON_DOWNLOADS:-unset}" "${UV_NO_PROGRESS:-unset}" "${UV_NO_CACHE:-unset}" >> "$here/../log"
db="$here/../installed-uv"
[ "$1" = tool ] || exit 64
case "$2" in
  list)
    if [ -s "$db" ]; then
      while read -r n v; do printf '%s v%s\n- %s\n' "$n" "$v" "$n"; done < "$db"
    else
      echo "No tools installed"
    fi
    exit 0 ;;
  install|upgrade)
    [ -e "$here/../nopython" ] && { echo "error: No interpreter found" >&2; exit 2; }
    case "$3" in *" @ "*) src=${3#* @ } ;; *) src="" ;; esac
    if [ -n "$src" ]; then
      built=$(cat "$here/../uv-builds")
      [ "$built" = "${3%% @ *}" ] || { echo "package name $built differs from the requested name" >&2; exit 1; }
      dir="$HOME/.local/share/uv/tools/$built"; mkdir -p "$dir"
      case "$src" in
        git+*@*) s=${src#git+}; req="git = \"${s%@*}?rev=${s##*@}\"" ;;
        git+*) req="git = \"${src#git+}\"" ;;
        file://*) req="directory = \"${src#file://}\"" ;;
        *) exit 64 ;;
      esac
      printf '[tool]\nrequirements = [{ name = "%s", %s }]\n' "$built" "$req" > "$dir/uv-receipt.toml"
      grep -v "^$built " "$db" > "$db.next" 2>/dev/null
      echo "$built 1.0.0" >> "$db.next"; mv "$db.next" "$db"
      exit 0
    fi
    name=$3
    new=$(grep "^$name " "$here/../latest-uv" 2>/dev/null | head -1 | cut -d' ' -f2)
    [ -z "$new" ] && new=2.0.0
    [ "$2" = install ] && new=1.0.0
    grep -v "^$name " "$db" > "$db.next" 2>/dev/null; echo "$name $new" >> "$db.next"; mv "$db.next" "$db"
    exit 0 ;;
  *) exit 64 ;;
esac
"#;

/// `brew --cellar` and `brew --caskroom` print the fixture's `Cellar` and `Caskroom`; nothing
/// else is answered. A homebrew/v1 package under `--update` is probed and then held.
const FAKE_BREW: &str = r#"#!/bin/sh
PATH=/usr/bin:/bin:$PATH
here=$(dirname "$0")
printf 'brew %s\n' "$*" >> "$here/../log"
case "$1" in
  --cellar) echo "$(cd "$here/.." && pwd)/Cellar"; exit 0 ;;
  --caskroom) echo "$(cd "$here/.." && pwd)/Caskroom"; exit 0 ;;
  *) exit 64 ;;
esac
"#;

struct Fx {
    home: TempDir,
    _src: TempDir,
    root: PathBuf,
    fake: TempDir,
}

fn stderr(o: &Output) -> String {
    text(&o.stderr)
}

fn digest_of(o: &Output) -> String {
    text(&o.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("plan digest: ").map(str::to_string))
        .unwrap_or_else(|| panic!("no digest in\n{}\n{}", text(&o.stdout), stderr(o)))
}

impl Fx {
    fn new() -> Fx {
        let fx = Fx {
            home: TempDir::new("toolchains-home"),
            _src: TempDir::new("toolchains-src"),
            root: PathBuf::new(),
            fake: TempDir::new("toolchains-providers"),
        };
        let root = fx._src.path().join("root");
        let fx = Fx { root, ..fx };
        fx.put("base/bundle.toml", common::BUNDLE);
        fx.put("base/modules/core/module.toml", common::CORE);
        fx.put("base/modules/core/files/gitconfig", "[user]\n");
        fx.put("base/modules/core/files/ssh_config", "Host *\n");
        fx.put("base/modules/extra/module.toml", EXTRA);
        fx.put("profiles/t-01.toml", common::PROFILE);
        fs::create_dir_all(fx.bin()).unwrap();
        for (name, body) in [("mise", FAKE_MISE), ("uv", FAKE_UV), ("brew", FAKE_BREW)] {
            let p = fx.bin().join(name);
            fs::write(&p, body).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // The usual state: every declared tool installed, a newer duckdb and go available.
        fx.installed(
            "mise",
            "duckdb 1.5.5\nduckdb 1.5.6\ngo 1.27.1\njava 21.0.2\n",
        );
        fx.installed("uv", "nuv 0.5.2\n");
        fx.uv_receipt(
            "nuv",
            "[tool]\nrequirements = [{ name = \"nuv\" }]\nentrypoints = []\n",
        );
        fx.marker("latest-mise", "duckdb 1.6.0\ngo 1.27.2\njava 22.0.0\n");
        let p = fx.root.join("profiles/t-01.toml");
        let o = fx.run(&[
            "bind",
            "--profile",
            p.to_str().unwrap(),
            "--machine-id",
            "m5-test",
            "--root",
            fx.root.to_str().unwrap(),
        ]);
        assert_eq!(code(&o), 0, "{}", stderr(&o));
        fx
    }

    fn bin(&self) -> PathBuf {
        self.fake.path().join("bin")
    }

    fn put(&self, rel: &str, content: &str) {
        let p = self.root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    fn marker(&self, name: &str, content: &str) {
        fs::write(self.fake.path().join(name), content).unwrap();
    }

    /// The installed tools of a provider, one `<name> <version>` line each.
    fn installed(&self, provider: &str, lines: &str) {
        self.marker(&format!("installed-{provider}"), lines);
    }

    fn listed(&self, provider: &str) -> String {
        fs::read_to_string(self.fake.path().join(format!("installed-{provider}")))
            .unwrap_or_default()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.fake.path().join("log")).unwrap_or_default()
    }

    /// The provider commands that changed something, in order.
    fn changes(&self) -> Vec<String> {
        self.log()
            .lines()
            .filter(|l| l.contains(" install ") || l.contains(" upgrade "))
            .map(|l| l.split(" | ").next().unwrap_or(l).to_string())
            .collect()
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.env_clear()
            .env("DFM_PROVIDER_PATH", self.bin())
            .arg("--home")
            .arg(self.home.path())
            .args(args);
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn root_arg(&self) -> &str {
        self.root.to_str().unwrap()
    }

    fn preview(&self, update: bool) -> Output {
        let mut args = vec!["packages", "--root", self.root_arg(), "--preview", "--all"];
        if update {
            args.push("--update");
        }
        self.run(&args)
    }

    fn packages(&self, update: bool, digest: &str) -> Output {
        let mut args = vec!["packages", "--root", self.root_arg(), "--yes-plan", digest];
        if update {
            args.push("--update");
        }
        self.run(&args)
    }

    /// Plans and applies one run; the digest comes from the preview of the same mode.
    fn apply(&self, update: bool) -> Output {
        let o = self.preview(update);
        assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
        self.packages(update, &digest_of(&o))
    }

    fn state(&self) -> PathBuf {
        self.home.path().join(".local/state/dotfiles-manager/state")
    }

    fn receipts(&self) -> Vec<serde_json::Value> {
        let Ok(dir) = fs::read_dir(self.state().join("receipts")) else {
            return Vec::new();
        };
        dir.map(|e| serde_json::from_slice(&fs::read(e.unwrap().path()).unwrap()).unwrap())
            .collect()
    }

    /// The receipt uv keeps for an installed tool, which `uv tool upgrade` resolves from.
    fn uv_receipt(&self, name: &str, body: &str) {
        let dir = self.home.path().join(".local/share/uv/tools").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("uv-receipt.toml"), body).unwrap();
    }

    /// The extra module with one more uv tool `src`, built by the fake uv from `source`.
    fn with_source(&self, source: &str) {
        self.marker("uv-builds", "token-auditor");
        self.put(
            "base/modules/extra/module.toml",
            &format!(
                "{EXTRA}\n[[resources]]\nid = \"src\"\nkind = \"package\"\nadapter = \"uv-tool/v1\"\n[resources.value]\nname = \"token-auditor\"\nupdate_policy = \"rolling\"\nsource = \"{source}\"\n"
            ),
        );
    }

    /// An executable of `name` another owner put in `~/.local/bin`.
    fn other_copy(&self, name: &str) -> PathBuf {
        let dir = self.home.path().join(".local/bin");
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        fs::write(&p, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p
    }
}

#[test]
fn a_rolling_update_upgrades_mise_and_uv_tools_keeps_every_installed_version_and_holds_a_held_one()
{
    let fx = Fx::new();
    let o = fx.preview(true);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    let t = text(&o.stdout);
    assert!(t.contains(&format!("planned {DUCKDB}")), "{t}");
    assert!(
        t.contains("upgrade duckdb with mise/v1 to the newest version the provider resolves at apply time; the installed 1.5.5 1.5.6 stay"),
        "{t}"
    );
    assert!(t.contains(&format!("planned {GO}")), "{t}");
    assert!(t.contains(&format!("planned {NUV}")), "{t}");
    assert!(t.contains(&format!("held {JAVA}")), "{t}");
    assert!(
        t.contains(
            "java@21.0.2 is installed by mise/v1 and held (21.0.2, an exact pin resolves to itself); not upgraded"
        ),
        "{t}"
    );
    assert!(t.contains("not_in_scope core.git@scope"), "{t}");
    // The default view, without --all, still lists the held row (DFM-88).
    let d = fx.run(&["packages", "--root", fx.root_arg(), "--preview", "--update"]);
    let dt = text(&d.stdout);
    assert!(dt.contains(&format!("held {JAVA}")), "{dt}");
    assert!(!dt.contains("not_in_scope core.git@scope"), "{dt}");
    // The preview ran read-only listings only, with the provider variables that keep them so.
    let log = fx.log();
    assert!(
        log.contains("mise ls --installed --json duckdb | yes=1 auto=false noconfig=1"),
        "{log}"
    );
    assert!(
        log.contains("mise ls --installed --json go | yes=1 auto=false noconfig=1"),
        "{log}"
    );
    assert!(
        log.contains("uv tool list | noconfig=1 offline=1 downloads=never progress=1"),
        "{log}"
    );
    assert!(fx.changes().is_empty(), "{log}");
    let o = fx.packages(true, &digest_of(&o));
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    let out = text(&o.stdout);
    for op in [DUCKDB, GO, NUV] {
        assert!(out.contains(&format!("updated {op}")), "{out}");
    }
    assert!(out.contains(&format!("held {JAVA}")), "{out}");
    assert!(out.contains("counts: updated=3 current=0 "), "{out}");
    assert!(out.contains(" held=1 "), "{out}");
    assert!(out.contains("result: ok"), "{out}");
    assert_eq!(
        fx.changes(),
        [
            "mise install duckdb@latest",
            "mise install go@1.27",
            "uv tool upgrade nuv"
        ]
    );
    let log = fx.log();
    assert!(
        log.contains("mise install duckdb@latest | yes=1 auto=false noconfig=1"),
        "{log}"
    );
    assert!(
        log.contains("uv tool upgrade nuv | noconfig=1 offline=unset downloads=never progress=1"),
        "{log}"
    );
    // Only listings, installs and upgrades ever run: nothing prunes, uninstalls, resolves a
    // version or edits a configuration.
    for line in log.lines() {
        assert!(
            [
                "mise ls ",
                "mise install ",
                "uv tool list",
                "uv tool upgrade "
            ]
            .iter()
            .any(|p| line.starts_with(p)),
            "{line}"
        );
    }
    // Every version that was installed is still listed; the new ones are beside them.
    assert_eq!(
        fx.listed("mise"),
        "duckdb 1.5.5\nduckdb 1.5.6\ngo 1.27.1\njava 21.0.2\nduckdb 1.6.0\ngo 1.27.2\n"
    );
    assert_eq!(fx.listed("uv"), "nuv 2.0.0\n");
    let r = fx.receipts();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0]["command"], "packages");
    assert_eq!(r[0]["update"], true);
    let ops = r[0]["operations"].as_array().unwrap();
    let status = |res: &str| ops.iter().find(|o| o["resource"] == res).unwrap()["status"].clone();
    assert_eq!(status("extra.duckdb"), "updated");
    assert_eq!(status("extra.java"), "held");
    assert_eq!(r[0]["result"]["counts"]["held"], 1);
    assert_eq!(r[0]["result"]["counts"]["current"], 0);
    // Another update with nothing newer changes nothing: the provider is asked, the listing
    // before and after is the same, so each tool is current. The receipt records the attempt.
    let o = fx.apply(true);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    let out = text(&o.stdout);
    for op in [DUCKDB, GO, NUV] {
        assert!(out.contains(&format!("current {op}")), "{out}");
    }
    assert!(out.contains(&format!("held {JAVA}")), "{out}");
    assert!(out.contains("counts: updated=0 current=3 "), "{out}");
    assert!(out.contains(" held=1 "), "{out}");
    assert_eq!(fx.changes().len(), 6, "{}", fx.log());
    assert_eq!(fx.receipts().len(), 2);
}

#[test]
fn a_plain_packages_run_never_upgrades_a_rolling_tool_and_a_pin_change_installs_beside_the_old() {
    let fx = Fx::new();
    // Everything is installed, a newer duckdb exists: a sync-style run is current throughout.
    let o = fx.apply(false);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    let out = text(&o.stdout);
    for op in [DUCKDB, GO, JAVA, NUV] {
        assert!(out.contains(&format!("current {op}")), "{out}");
    }
    assert!(fx.changes().is_empty(), "{}", fx.log());
    assert!(fx.receipts().is_empty());
    // A new declared pin is installed; the old version stays and nothing else moves.
    fx.put(
        "base/modules/extra/module.toml",
        &EXTRA.replace("name = \"go@1.27\"", "name = \"go@1.28\""),
    );
    let o = fx.preview(false);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(text(&o.stdout).contains("install go@1.28 with mise/v1"));
    let o = fx.packages(false, &digest_of(&o));
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(text(&o.stdout).contains(&format!("updated {GO}")));
    assert_eq!(fx.changes(), ["mise install go@1.28"]);
    assert_eq!(fx.receipts()[0]["update"], false);
    assert!(fx.listed("mise").contains("go 1.27.1\n"));
    assert!(fx.listed("mise").contains("go 1.28.0\n"));
    // A plain packages digest does not approve an update, and the other way round.
    let d = digest_of(&fx.preview(false));
    let o = fx.packages(true, &d);
    assert_eq!(code(&o), 3, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(stderr(&o).contains("E_PLAN_STALE"), "{}", stderr(&o));
    // `--update` belongs to packages only.
    for args in [
        &["secrets", "--root", fx.root_arg(), "--preview", "--update"][..],
        &["packages", "--root", fx.root_arg(), "--update", "--update"][..],
    ] {
        let o = fx.run(args);
        assert_eq!(code(&o), 2, "{}\n{}", stderr(&o), text(&o.stdout));
    }
}

#[test]
fn a_missing_runtime_blocks_the_plan_and_a_missing_interpreter_fails_the_upgrade() {
    let fx = Fx::new();
    // No uv on the fixed search path: the probe cannot run, and nothing installs one.
    fs::remove_file(fx.bin().join("uv")).unwrap();
    let o = fx.preview(true);
    assert_eq!(code(&o), 3, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(stderr(&o).contains("E_PROBE_FAILED"), "{}", stderr(&o));
    assert!(text(&o.stdout).contains(&format!("blocked {NUV}")));
    assert!(fx.changes().is_empty(), "{}", fx.log());
    fs::write(fx.bin().join("uv"), FAKE_UV).unwrap();
    fs::set_permissions(fx.bin().join("uv"), fs::Permissions::from_mode(0o755)).unwrap();
    // uv finds no interpreter and may not download one: the upgrade fails, is journaled as
    // failed, and the listing is unchanged.
    fx.marker("nopython", "");
    let o = fx.apply(true);
    assert_eq!(code(&o), 1, "{}\n{}", stderr(&o), text(&o.stdout));
    let out = text(&o.stdout);
    assert!(out.contains(&format!("failed {NUV}")), "{out}");
    assert!(out.contains("uv tool upgrade nuv exited 2"), "{out}");
    assert!(!out.contains("No interpreter found"), "{out}");
    assert!(out.contains(&format!("updated {DUCKDB}")), "{out}");
    assert_eq!(fx.listed("uv"), "nuv 0.5.2\n");
    let journal = fs::read_to_string(fx.state().join("journal.jsonl")).unwrap();
    assert!(journal.contains("\"failed\""), "{journal}");
}

#[test]
fn a_copy_from_another_owner_is_reported_under_packages_and_blocks_the_update() {
    let fx = Fx::new();
    // A duckdb from another owner beside the mise one. A sync-style run leaves both alone: the
    // declared provider lists the tool, so it is current, not a broken install.
    let other = fx.other_copy("duckdb");
    let o = fx.preview(false);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(text(&o.stdout).contains(&format!("current {DUCKDB}")));
    // An update would deepen the duplicate ownership: it blocks until one owner is chosen.
    let o = fx.preview(true);
    assert_eq!(code(&o), 3, "{}\n{}", stderr(&o), text(&o.stdout));
    let e = stderr(&o);
    assert!(e.contains("E_CONFLICT"), "{e}");
    assert!(
        e.contains(&format!(
            "duckdb is declared for mise/v1 but an executable {} exists",
            other.display()
        )),
        "{e}"
    );
    assert!(fx.changes().is_empty(), "{}", fx.log());
    fs::remove_file(&other).unwrap();
    // The providers' own entries are not another owner: a mise shim, and uv's link from
    // `~/.local/bin` into its tool directory.
    let shims = fx.home.path().join(".local/share/mise/shims");
    fs::create_dir_all(&shims).unwrap();
    fs::write(shims.join("duckdb"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(shims.join("duckdb"), fs::Permissions::from_mode(0o755)).unwrap();
    let entry = fx.home.path().join(".local/share/uv/tools/nuv/bin/nuv");
    fs::create_dir_all(entry.parent().unwrap()).unwrap();
    fs::write(&entry, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&entry, fs::Permissions::from_mode(0o755)).unwrap();
    let link = fx.home.path().join(".local/bin/nuv");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&entry, &link).unwrap();
    let o = fx.preview(true);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    let t = text(&o.stdout);
    assert!(t.contains(&format!("planned {DUCKDB}")), "{t}");
    assert!(t.contains(&format!("planned {NUV}")), "{t}");
    // A file that replaced uv's link (a hand install, pipx) is another owner: the upgrade
    // would link over it.
    fs::remove_file(&link).unwrap();
    let other = fx.other_copy("nuv");
    let o = fx.preview(true);
    assert_eq!(code(&o), 3, "{}\n{}", stderr(&o), text(&o.stdout));
    let e = stderr(&o);
    assert!(
        e.contains(&format!(
            "nuv is declared for uv-tool/v1 but an executable {} exists",
            other.display()
        )),
        "{e}"
    );
}

#[test]
fn a_uv_tool_installed_from_a_git_or_path_source_is_held_and_an_unreadable_receipt_holds_too() {
    let fx = Fx::new();
    for (body, why) in [
        (
            "[tool]\nrequirements = [{ name = \"nuv\", git = \"ssh://git@example.invalid/nuv\" }]\nentrypoints = []\n",
            "installed from a git source, which an upgrade would resolve again outside the plan",
        ),
        (
            "[tool]\nrequirements = [{ name = \"nuv\", path = \"/tmp/nuv\" }]\n",
            "installed from a path source",
        ),
        // `uv tool upgrade` keeps the index the install was given: the plan never showed it.
        (
            "[tool]\nrequirements = [{ name = \"nuv\" }]\n\n[tool.options]\nindex-url = \"https://example.invalid/simple\"\n",
            "installed with uv options (index-url), which an upgrade would keep outside the plan",
        ),
        (
            "[tool]\nrequirements = [{ name = \"nuv\" }]\n\n[tool.options]\ndefault-index = \"https://example.invalid/simple\"\n",
            "installed with uv options (default-index)",
        ),
        ("[tool]\nentrypoints = []\n", "lists no tool requirements"),
        ("not = [toml", "is not TOML"),
    ] {
        fx.uv_receipt("nuv", body);
        let o = fx.preview(true);
        assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
        let t = text(&o.stdout);
        assert!(t.contains(&format!("held {NUV}")), "{t}");
        assert!(
            t.contains("nuv is installed by uv-tool/v1 and held (0.5.2, "),
            "{t}"
        );
        assert!(t.contains(why), "{why}: {t}");
    }
    fs::remove_file(
        fx.home
            .path()
            .join(".local/share/uv/tools/nuv/uv-receipt.toml"),
    )
    .unwrap();
    let o = fx.apply(true);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    let t = text(&o.stdout);
    assert!(t.contains(&format!("held {NUV}")), "{t}");
    assert!(
        t.contains("cannot read") && t.contains("uv-receipt.toml: entity not found"),
        "{t}"
    );
    assert!(!fx.log().contains("uv tool upgrade"), "{}", fx.log());
    // A plain packages run reads no receipt: the tool is listed, so it is current.
    let o = fx.preview(false);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(text(&o.stdout).contains("nuv is installed by uv-tool/v1 (0.5.2)"));
}

/// A package has no hold (owner decision of 2026-11-30): a manifest that still asks for one, or
/// carries a typo, is refused with the fix, with or without --update.
#[test]
fn a_package_policy_other_than_rolling_is_a_manifest_error_in_both_modes() {
    for (name, policy) in [
        ("nuv", "hold"),
        ("go@1.27", "native-request"),
        ("duckdb", "rollng"),
    ] {
        let fx = Fx::new();
        fx.put(
            "base/modules/extra/module.toml",
            &EXTRA.replace(
                &format!("name = \"{name}\"\nupdate_policy = \"rolling\""),
                &format!("name = \"{name}\"\nupdate_policy = \"{policy}\""),
            ),
        );
        for update in [false, true] {
            let o = fx.preview(update);
            assert_eq!(code(&o), 3, "{}\n{}", stderr(&o), text(&o.stdout));
            let e = stderr(&o);
            assert!(e.contains("E_MANIFEST_INVALID"), "{e}");
            assert!(
                e.contains(&format!(
                    "update_policy = \"{policy}\" is retired: dfm rolls every package manager and holds no package. Fix: delete the update_policy line"
                )),
                "{e}"
            );
        }
        assert!(fx.changes().is_empty(), "{}", fx.log());
    }
}

#[test]
fn exact_pins_local_builds_and_providers_without_a_rolling_path_are_kept() {
    let fx = Fx::new();
    // A git-ref build of duckdb beside the registry versions; an exact mise pin; a homebrew/v1
    // package, which this build does not update.
    fx.installed(
        "mise",
        "duckdb 1.5.6\nduckdb ref:main\ngo 1.27.1\njava 21.0.2\n",
    );
    let cellar = fx.fake.path().join("Cellar/atuin/18.0.0");
    fs::create_dir_all(&cellar).unwrap();
    fs::write(
        cellar.join("INSTALL_RECEIPT.json"),
        r#"{"source":{"tap":"homebrew/core"}}"#,
    )
    .unwrap();
    fx.put(
        "base/modules/extra/module.toml",
        &format!(
            "{}\n[[resources]]\nid = \"atuin\"\nkind = \"package\"\nadapter = \"homebrew/v1\"\n[resources.value]\nname = \"atuin\"\nupdate_policy = \"rolling\"\n",
            EXTRA.replace(
                "name = \"go@1.27\"",
                "name = \"go@1.27.1\""
            )
        ),
    );
    let o = fx.apply(true);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    let out = text(&o.stdout);
    assert!(
        out.contains("duckdb is installed by mise/v1 and held (1.5.6 ref:main, ref:main is a local build, which is kept)"),
        "{out}"
    );
    assert!(
        out.contains(
            "go@1.27.1 is installed by mise/v1 and held (1.27.1, an exact pin resolves to itself)"
        ),
        "{out}"
    );
    assert!(
        out.contains("atuin is installed by homebrew/v1 and held (18.0.0, homebrew/v1 has no rolling update path in this build)"),
        "{out}"
    );
    assert!(out.contains(&format!("updated {NUV}")), "{out}");
    for op in [DUCKDB, GO, "extra.atuin@package"] {
        assert!(out.contains(&format!("held {op}")), "{out}");
    }
    assert!(out.contains("counts: updated=1 current=0 "), "{out}");
    assert!(out.contains(" held=4 "), "{out}");
    let r = fx.receipts();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0]["result"]["counts"]["held"], 4);
    assert_eq!(r[0]["result"]["counts"]["current"], 0);
    assert_eq!(fx.changes(), ["uv tool upgrade nuv"]);
    assert_eq!(
        fx.listed("mise"),
        "duckdb 1.5.6\nduckdb ref:main\ngo 1.27.1\njava 21.0.2\n"
    );
}

#[test]
fn a_local_build_outside_the_declared_prefix_holds_the_tool() {
    let fx = Fx::new();
    // `go@1.27` lists only `1.27.1`; the git-ref build is outside the prefix but is still a
    // local build of go, which the update must not install beside.
    fx.installed(
        "mise",
        "duckdb 1.5.5\ngo 1.27.1\ngo ref:feature\njava 21.0.2\n",
    );
    let o = fx.apply(true);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    let out = text(&o.stdout);
    assert!(
        out.contains("go@1.27 is installed by mise/v1 and held (1.27.1, ref:feature is a local build, which is kept)"),
        "{out}"
    );
    assert!(out.contains(&format!("held {GO}")), "{out}");
    assert!(out.contains("counts: updated=2 current=0 "), "{out}");
    assert!(out.contains(" held=2 "), "{out}");
    assert_eq!(fx.receipts()[0]["result"]["counts"]["held"], 2);
    assert_eq!(
        fx.changes(),
        ["mise install duckdb@latest", "uv tool upgrade nuv"]
    );
    assert_eq!(
        fx.listed("mise"),
        "duckdb 1.5.5\ngo 1.27.1\ngo ref:feature\njava 21.0.2\nduckdb 1.6.0\n"
    );
}

#[test]
fn an_exact_mise_pin_is_current_under_update_and_a_prefix_still_rolls() {
    let fx = Fx::new();
    // `mise install go@1.27.1` with 1.27.1 installed is a no-op: the pin cannot advance, so
    // the row holds it instead of planning an upgrade every run.
    let exact = EXTRA.replace("name = \"go@1.27\"", "name = \"go@1.27.1\"");
    fx.put("base/modules/extra/module.toml", &exact);
    let o = fx.apply(true);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    let out = text(&o.stdout);
    assert!(
        out.contains("go@1.27.1 is installed by mise/v1 and held (1.27.1, an exact pin resolves to itself); not upgraded"),
        "{out}"
    );
    assert!(out.contains(&format!("held {GO}")), "{out}");
    assert!(out.contains("counts: updated=2 current=0 "), "{out}");
    assert!(out.contains(" held=2 "), "{out}");
    assert_eq!(fx.receipts()[0]["result"]["counts"]["held"], 2);
    assert_eq!(
        fx.changes(),
        ["mise install duckdb@latest", "uv tool upgrade nuv"]
    );
    // The prefix form of the same declaration rolls to the newest 1.27.x.
    fx.put("base/modules/extra/module.toml", EXTRA);
    let o = fx.apply(true);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(
        text(&o.stdout).contains(&format!("updated {GO}")),
        "{}",
        text(&o.stdout)
    );
    assert!(fx.changes().contains(&"mise install go@1.27".to_string()));
    assert!(fx.listed("mise").contains("go 1.27.2\n"));
}

#[test]
fn a_uv_source_that_is_not_an_index_name_is_refused_before_any_provider_runs() {
    let fx = Fx::new();
    // The first two pass the general package-name rule and are refused by the uv rule; the
    // rest fail the general rule. Every one is a manifest error, and no provider runs.
    for (i, source) in [
        "nuv@0.5",
        "pypi:nuv",
        "git+https://example.invalid/nuv",
        "./nuv",
        "nuv==0.5",
    ]
    .iter()
    .enumerate()
    {
        fx.put(
            "base/modules/extra/module.toml",
            &EXTRA.replace("name = \"nuv\"", &format!("name = \"{source}\"")),
        );
        for update in [false, true] {
            let o = fx.preview(update);
            assert_eq!(code(&o), 3, "{source}: {}\n{}", stderr(&o), text(&o.stdout));
            assert!(stderr(&o).contains("E_MANIFEST_INVALID"), "{}", stderr(&o));
            assert_eq!(
                stderr(&o).contains("uv-tool/v1 takes a package-index name"),
                i < 2,
                "{}",
                stderr(&o)
            );
        }
    }
    assert!(!fx.log().contains("uv "), "{}", fx.log());
}

#[test]
fn an_interrupted_upgrade_keeps_the_installed_versions_and_blocks_until_resolved() {
    let fx = Fx::new();
    let d = digest_of(&fx.preview(true));
    // The first upgrade (duckdb) finished, but the manager never recorded the outcome.
    let crash = fx
        .cmd(&[
            "packages",
            "--root",
            fx.root_arg(),
            "--yes-plan",
            &d,
            "--update",
        ])
        .env("DFM_FAILPOINT", "apply-after-effect:abort")
        .output()
        .unwrap();
    assert!(!crash.status.success());
    assert_eq!(fx.changes(), ["mise install duckdb@latest"]);
    assert!(fx.listed("mise").contains("duckdb 1.5.6\n"));
    assert!(fx.listed("mise").contains("duckdb 1.6.0\n"));
    let journal = fx.state().join("journal.jsonl");
    let intent: serde_json::Value = serde_json::from_str(
        fs::read_to_string(&journal)
            .unwrap()
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(intent["phase"], "intent");
    let id = intent["op_id"].as_str().unwrap().to_string();
    // Every later run, update or not, blocks the resource and runs no provider change for it.
    for update in [true, false] {
        let o = fx.preview(update);
        assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
        let o = fx.packages(update, &digest_of(&o));
        assert_ne!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
        assert!(stderr(&o).contains("E_OP_INTERRUPTED"), "{}", stderr(&o));
        assert!(stderr(&o).contains(&id), "{}", stderr(&o));
        assert!(text(&o.stdout).contains(&format!("blocked {DUCKDB}")));
    }
    assert_eq!(
        fx.changes().len(),
        1,
        "the unresolved upgrade must not run again"
    );
    let o = fx.run(&["state", "resolve", &id, "--as", "failed"]);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    // The newest version is already listed, so the next update leaves duckdb current.
    let o = fx.apply(true);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(text(&o.stdout).contains(&format!("current {DUCKDB}")));
    assert!(text(&o.stdout).contains("result: ok"));
}

#[test]
fn a_read_only_plan_starts_no_provider_and_doctor_only_queries_providers() {
    let fx = Fx::new();
    assert_eq!(code(&fx.run(&["plan", "--root", fx.root_arg()])), 0);
    assert!(!fx.fake.path().join("log").exists());
    assert_eq!(code(&fx.run(&["doctor", "--root", fx.root_arg()])), 0);
    assert!(
        fx.log()
            .contains("uv tool list | noconfig=1 offline=1 downloads=never progress=1 nocache=1"),
        "{}",
        fx.log()
    );
    assert!(fx.changes().is_empty());
    assert!(!fx.home.path().join(".cache/dotfiles-manager/run").exists());
}

const SRC: &str = "extra.src@package";
const GIT: &str = "git+https://github.com/o/r@2026.11.11";

/// A declared source needs no grant: the owner wrote it in the owner's own checkout.
#[test]
fn a_git_source_installs_without_a_grant() {
    let fx = Fx::new();
    fx.with_source(GIT);
    let o = fx.apply(false);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(
        text(&o.stdout).contains(&format!("updated {SRC}")),
        "{}",
        text(&o.stdout)
    );
    assert_eq!(
        fx.changes(),
        [format!("uv tool install token-auditor @ {GIT}")]
    );
    // Installed at the declared tag: the next run is current and changes nothing.
    let o = fx.apply(false);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(
        text(&o.stdout).contains(&format!("current {SRC}")),
        "{}",
        text(&o.stdout)
    );
    assert_eq!(fx.changes().len(), 1, "{}", fx.log());
}

const ROLLING: &str = "git+https://github.com/o/r";

/// A git source without a ref is the rolling form: it installs the default branch, and only a
/// receipt of the same repository without a rev is current. A receipt pinned to a tag or a
/// commit is a source switch: `uv tool upgrade` keeps the pin, so the tool would never roll.
#[test]
fn a_ref_less_git_source_installs_and_only_a_ref_less_receipt_is_current() {
    let fx = Fx::new();
    fx.with_source(ROLLING);
    let o = fx.apply(false);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    assert_eq!(
        fx.changes(),
        [format!("uv tool install token-auditor @ {ROLLING}")]
    );
    // The receipt the install wrote, read back as is: uv records no rev for this form.
    let written = fs::read_to_string(
        fx.home
            .path()
            .join(".local/share/uv/tools/token-auditor/uv-receipt.toml"),
    )
    .unwrap();
    assert!(!written.contains("?rev="), "{written}");
    let o = fx.apply(false);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(
        text(&o.stdout).contains(&format!("current {SRC}")),
        "{}",
        text(&o.stdout)
    );
    assert_eq!(fx.changes().len(), 1, "{}", fx.log());
    let receipt = |git: &str| {
        format!("[tool]\nrequirements = [{{ name = \"token-auditor\", git = \"{git}\" }}]\n")
    };
    fx.uv_receipt("token-auditor", &receipt("https://github.com/o/r"));
    let o = fx.apply(false);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(
        text(&o.stdout).contains(&format!("current {SRC}")),
        "{}",
        text(&o.stdout)
    );
    assert_eq!(fx.changes().len(), 1, "{}", fx.log());
    // The same repository pinned to a tag or a commit needs explicit approval.
    for rev in ["2026.11.11", "0123456789abcdef0123456789abcdef01234567"] {
        fx.uv_receipt(
            "token-auditor",
            &receipt(&format!("https://github.com/o/r?rev={rev}")),
        );
        let o = fx.preview(false);
        let t = text(&o.stdout);
        assert_eq!(code(&o), 3, "{rev}: {}\n{t}", stderr(&o));
        assert!(t.contains("replace token-auditor"), "{rev}: {t}");
        assert!(
            t.contains(&format!("git+https://github.com/o/r@{rev}")),
            "{rev}: {t}"
        );
        assert!(t.contains("--allow-adopt"), "{rev}: {t}");
    }
    assert_eq!(fx.changes().len(), 1, "{}", fx.log());
    // Switching to a different repository needs explicit approval.
    fx.uv_receipt(
        "token-auditor",
        &receipt("https://github.com/o/other?rev=1.0.0"),
    );
    let o = fx.preview(false);
    assert_eq!(code(&o), 3, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(
        text(&o.stdout).contains("replace token-auditor"),
        "{}",
        text(&o.stdout)
    );
    assert!(
        text(&o.stdout).contains("--allow-adopt"),
        "{}",
        text(&o.stdout)
    );
}

/// Under the update, a ref-less source tool rolls with `uv tool upgrade`, as an index tool does.
#[test]
fn the_update_rolls_a_ref_less_git_source_tool() {
    let fx = Fx::new();
    fx.with_source(ROLLING);
    fx.installed("uv", "nuv 0.5.2\ntoken-auditor 1.0.0\n");
    let receipt =
        "[tool]\nrequirements = [{ name = \"token-auditor\", git = \"https://github.com/o/r\" }]\n";
    fx.uv_receipt(
        "token-auditor",
        &format!("{receipt}[tool.options]\ncompile-bytecode = true\n"),
    );
    let o = fx.preview(true);
    assert_eq!(code(&o), 3, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(text(&o.stdout).contains("the uv receipt does not identify one recognized source"));
    assert!(fx.changes().is_empty(), "{}", fx.log());

    fx.uv_receipt("token-auditor", receipt);
    let o = fx.apply(true);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    let changes = fx.changes();
    assert!(
        changes
            .iter()
            .any(|c| c.starts_with("uv tool upgrade token-auditor")),
        "{changes:?}"
    );
    assert!(
        !changes.iter().any(|c| c.contains("install --force")),
        "{changes:?}"
    );
}

/// A source that a nested source declares is not the owner's: it needs a grant, and a path
/// source is refused (docs/sync.md, "Source identities").
#[test]
fn a_git_source_from_a_nested_source_installs_only_with_a_grant() {
    let fx = Fx::new();
    fx.with_source(GIT);
    let module = fs::read_to_string(fx.root.join("base/modules/extra/module.toml")).unwrap();
    common::nest_extra(&fx.root, &module);
    for update in [false, true] {
        let o = fx.preview(update);
        let t = format!("{}{}", text(&o.stdout), stderr(&o));
        assert_eq!(code(&o), 3, "{t}");
        assert!(t.contains("E_SOURCE_UNTRUSTED"), "{t}");
        assert!(
            t.contains("dfm sync --trust-origin 'https://github.com/o/r'"),
            "{t}"
        );
    }
    assert!(fx.changes().is_empty(), "{}", fx.log());
    common::grant_aside(&fx.root, "https://github.com/o/r", |a| fx.run(a));
    let o = fx.apply(false);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    assert_eq!(
        fx.changes(),
        [format!("uv tool install token-auditor @ {GIT}")]
    );
}

/// A pinned receipt with install options under the ref-less form is not switched, since the
/// plan would not show the options; the refusal names the reinstall in both modes.
#[test]
fn a_pinned_receipt_with_options_of_a_ref_less_git_source_names_the_reinstall() {
    let fx = Fx::new();
    fx.with_source(ROLLING);
    fx.installed("uv", "nuv 0.5.2\ntoken-auditor 1.0.0\n");
    fx.uv_receipt(
        "token-auditor",
        "[tool]\nrequirements = [{ name = \"token-auditor\", git = \"https://github.com/o/r?rev=2026.11.11\" }]\n[tool.options]\ncompile-bytecode = true\n",
    );
    for update in [false, true] {
        let o = fx.preview(update);
        let t = format!("{}{}", text(&o.stdout), stderr(&o));
        assert_eq!(code(&o), 3, "{update}: {t}");
        assert!(
            t.contains("pins token-auditor to git+https://github.com/o/r@2026.11.11"),
            "{update}: {t}"
        );
        assert!(t.contains("uv tool install --force"), "{update}: {t}");
    }
    assert!(fx.changes().is_empty(), "{}", fx.log());
}

/// A ref-less source tool whose receipt pins a tag is not upgraded under the update: uv would
/// keep the tag. The plan shows the switch to the ref-less source, which needs approval.
#[test]
fn the_update_replaces_a_pinned_receipt_of_a_ref_less_git_source_tool() {
    let fx = Fx::new();
    fx.with_source(ROLLING);
    fx.installed("uv", "nuv 0.5.2\ntoken-auditor 1.0.0\n");
    fx.uv_receipt(
        "token-auditor",
        "[tool]\nrequirements = [{ name = \"token-auditor\", git = \"https://github.com/o/r?rev=2026.11.11\" }]\n",
    );
    let preview = fx.preview(true);
    let t = text(&preview.stdout);
    assert_eq!(code(&preview), 3, "{}\n{t}", stderr(&preview));
    assert!(t.contains("git+https://github.com/o/r@2026.11.11"), "{t}");
    assert!(t.contains("--allow-adopt"), "{t}");
    assert!(fx.changes().is_empty(), "{}", fx.log());
    let o = fx.run(&[
        "packages",
        "--root",
        fx.root_arg(),
        "--update",
        "--yes-plan",
        &digest_of(&preview),
        "--allow-adopt",
        SRC,
    ]);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    let changes = fx.changes();
    assert!(
        changes.contains(&format!("uv tool install token-auditor @ {ROLLING}")),
        "{changes:?}"
    );
    assert!(
        !changes.iter().any(|c| c.contains("upgrade token-auditor")),
        "{changes:?}"
    );
}

#[test]
fn a_ref_less_source_from_a_nested_source_does_not_roll_without_a_grant() {
    let fx = Fx::new();
    fx.with_source(ROLLING);
    fx.installed("uv", "nuv 0.5.2\ntoken-auditor 1.0.0\n");
    fx.uv_receipt(
        "token-auditor",
        "[tool]\nrequirements = [{ name = \"token-auditor\", git = \"https://github.com/o/r\" }]\n",
    );
    let module = fs::read_to_string(fx.root.join("base/modules/extra/module.toml")).unwrap();
    common::nest_extra(&fx.root, &module);
    let o = fx.preview(true);
    let t = format!("{}{}", text(&o.stdout), stderr(&o));
    assert_eq!(code(&o), 3, "{t}");
    assert!(
        t.contains("dfm sync --trust-origin 'https://github.com/o/r'"),
        "{t}"
    );
    assert!(fx.changes().is_empty(), "{}", fx.log());
}

#[test]
fn a_path_source_from_a_nested_source_is_refused() {
    let fx = Fx::new();
    fs::create_dir_all(fx.root.join("agent_reap")).unwrap();
    fx.with_source("path:agent_reap");
    let module = fs::read_to_string(fx.root.join("base/modules/extra/module.toml")).unwrap();
    common::nest_extra(&fx.root, &module);
    let o = fx.preview(false);
    let t = format!("{}{}", text(&o.stdout), stderr(&o));
    assert_eq!(code(&o), 3, "{t}");
    assert!(t.contains("E_MANIFEST_INVALID"), "{t}");
    assert!(
        t.contains("a path source must be declared in the bound checkout"),
        "{t}"
    );
    assert!(fx.changes().is_empty(), "{}", fx.log());
}

#[test]
fn a_git_source_with_a_branch_ref_is_refused() {
    let fx = Fx::new();
    fx.with_source("git+https://github.com/o/r@main");
    let o = fx.preview(false);
    let t = format!("{}{}", text(&o.stdout), stderr(&o));
    assert_eq!(code(&o), 3, "{t}");
    assert!(t.contains("E_MANIFEST_INVALID"), "{t}");
    assert!(t.contains("does not end in a tag"), "{t}");
    assert!(fx.changes().is_empty(), "{}", fx.log());
}

#[test]
fn a_git_source_at_another_rev_requires_approval_to_replace() {
    let fx = Fx::new();
    fx.with_source(GIT);
    let receipt = |rev: &str| {
        format!(
            "[tool]\nrequirements = [{{ name = \"token-auditor\", git = \"https://github.com/o/r?rev={rev}\" }}]\n"
        )
    };
    fx.installed("uv", "nuv 0.5.2\ntoken-auditor 2026.11.10\n");
    fx.uv_receipt("token-auditor", &receipt("2026.11.10"));
    let o = fx.preview(false);
    assert_eq!(code(&o), 3, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(
        text(&o.stdout).contains("replace token-auditor"),
        "{}",
        text(&o.stdout)
    );
    fx.uv_receipt(
        "token-auditor",
        &format!(
            "{}[tool.options]\ncompile-bytecode = true\n",
            receipt("2026.11.11")
        ),
    );
    let o = fx.apply(false);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(
        text(&o.stdout).contains(&format!("current {SRC}")),
        "{}",
        text(&o.stdout)
    );
    assert!(fx.changes().is_empty(), "{}", fx.log());
}

#[test]
fn a_path_source_installs_from_the_checkout() {
    let fx = Fx::new();
    fs::create_dir_all(fx.root.join("agent_reap")).unwrap();
    fx.with_source("path:agent_reap");
    let dir = fx.root.canonicalize().unwrap().join("agent_reap");
    let o = fx.apply(false);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(
        text(&o.stdout).contains(&format!("updated {SRC}")),
        "{}",
        text(&o.stdout)
    );
    assert_eq!(
        fx.changes(),
        [format!(
            "uv tool install token-auditor @ file://{}",
            dir.display()
        )]
    );
    let o = fx.apply(false);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(
        text(&o.stdout).contains(&format!("current {SRC}")),
        "{}",
        text(&o.stdout)
    );
    assert_eq!(fx.changes().len(), 1, "{}", fx.log());
}

#[test]
fn a_path_source_outside_the_checkout_is_refused() {
    let fx = Fx::new();
    fs::create_dir_all(fx.root.join("../x")).unwrap();
    std::os::unix::fs::symlink("/tmp", fx.root.join("link")).unwrap();
    for source in ["path:../x", "path:link"] {
        fx.with_source(source);
        let o = fx.preview(false);
        let t = format!("{}{}", text(&o.stdout), stderr(&o));
        assert_eq!(code(&o), 3, "{source}: {t}");
        assert!(t.contains("E_MANIFEST_INVALID"), "{source}: {t}");
        assert!(
            t.contains("is not a directory inside the checkout"),
            "{source}: {t}"
        );
    }
    assert!(fx.changes().is_empty(), "{}", fx.log());
}

#[test]
fn a_git_source_tool_is_held_under_the_update_when_installed_and_installed_when_missing() {
    let fx = Fx::new();
    fx.with_source(GIT);
    // Installed from the git source: held, so the other rolling updates still run.
    fx.installed("uv", "nuv 0.5.2\ntoken-auditor 2026.11.11\n");
    fx.uv_receipt(
        "token-auditor",
        "[tool]\nrequirements = [{ name = \"token-auditor\", git = \"https://github.com/o/r?rev=2026.11.11\" }]\n",
    );
    let o = fx.preview(true);
    let t = text(&o.stdout);
    assert_eq!(code(&o), 0, "{}\n{t}", stderr(&o));
    assert!(t.contains(&format!("held {SRC}")), "{t}");
    assert!(t.contains("installed from a git source"), "{t}");
    assert!(fx.changes().is_empty(), "{}", fx.log());
    // Missing: the update installs it from its source.
    fx.installed("uv", "nuv 0.5.2\n");
    fs::remove_dir_all(fx.home.path().join(".local/share/uv/tools/token-auditor")).unwrap();
    let o = fx.apply(true);
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(
        fx.changes()
            .contains(&format!("uv tool install token-auditor @ {GIT}")),
        "{}",
        fx.log()
    );
}

#[test]
fn the_update_refuses_a_git_source_with_a_branch_ref() {
    let fx = Fx::new();
    fx.with_source("git+https://github.com/o/r@main");
    // Installed, so the update would otherwise decide from the listing alone.
    fx.installed("uv", "nuv 0.5.2\ntoken-auditor 2026.11.11\n");
    fx.uv_receipt(
        "token-auditor",
        "[tool]\nrequirements = [{ name = \"token-auditor\", git = \"https://github.com/o/r?rev=main\" }]\n",
    );
    let o = fx.preview(true);
    let t = format!("{}{}", text(&o.stdout), stderr(&o));
    assert_eq!(code(&o), 3, "{t}");
    assert!(t.contains("E_MANIFEST_INVALID"), "{t}");
    assert!(t.contains("does not end in a tag"), "{t}");
    assert!(fx.changes().is_empty(), "{}", fx.log());
}

/// A tool installed from the package index although it declares a git source is not upgraded
/// from the index: the update plans the source install.
#[test]
fn the_update_installs_a_source_tool_from_its_source_when_the_index_copy_is_installed() {
    let fx = Fx::new();
    fx.with_source(GIT);
    fx.installed("uv", "nuv 0.5.2\ntoken-auditor 2026.11.11\n");
    fx.uv_receipt(
        "token-auditor",
        "[tool]\nrequirements = [{ name = \"token-auditor\" }]\n",
    );
    let preview = fx.preview(true);
    let t = text(&preview.stdout);
    assert_eq!(code(&preview), 3, "{t}");
    assert!(
        t.contains("package index (version 2026.11.11)") && t.contains(GIT),
        "{t}"
    );
    assert!(t.contains("--allow-adopt"), "{t}");
    let digest = digest_of(&preview);
    let unapproved = fx.packages(true, &digest);
    assert_eq!(code(&unapproved), 3, "{}", stderr(&unapproved));
    assert!(fx.changes().is_empty());
    let run = || {
        fx.run(&[
            "packages",
            "--root",
            fx.root_arg(),
            "--update",
            "--yes-plan",
            &digest,
            "--allow-adopt",
            SRC,
        ])
    };
    fx.installed("uv", "nuv 0.5.2\ntoken-auditor 2026.11.12\n");
    let stale = run();
    assert_eq!(code(&stale), 3, "{}", stderr(&stale));
    assert!(stderr(&stale).contains("E_PLAN_STALE"));
    assert!(fx.changes().is_empty());
    fx.installed("uv", "nuv 0.5.2\ntoken-auditor 2026.11.11\n");
    let o = run();
    assert_eq!(code(&o), 0, "{}\n{}", stderr(&o), text(&o.stdout));
    let changes = fx.changes();
    assert!(
        changes.contains(&format!("uv tool install token-auditor @ {GIT}")),
        "{changes:?}"
    );
    assert!(
        !changes.iter().any(|c| c.contains("upgrade token-auditor")),
        "{changes:?}"
    );
}

#[test]
fn an_existing_uv_tool_with_an_unknown_source_cannot_be_replaced() {
    let fx = Fx::new();
    fx.with_source(GIT);
    fx.installed("uv", "nuv 0.5.2\ntoken-auditor 1.0\n");
    for receipt in [
        "[",
        "[tool]\nrequirements = []",
        "[tool]\nrequirements = [{name='token-auditor', url='unclassified'}]",
    ] {
        fx.uv_receipt("token-auditor", receipt);
        for update in [false, true] {
            let o = fx.preview(update);
            assert_eq!(code(&o), 3, "{}", text(&o.stdout));
            assert!(stderr(&o).contains("E_PROBE_FAILED"), "{}", stderr(&o));
        }
        assert!(fx.changes().is_empty());
    }
}

/// The owner check also blocks a uv source replacement under the update.
#[test]
fn the_update_keeps_another_owner_for_a_source_tool_from_another_source() {
    let fx = Fx::new();
    fx.with_source(GIT);
    fx.installed("uv", "nuv 0.5.2\ntoken-auditor 2026.11.10\n");
    // From the git source at another rev, which the update holds before its owner check.
    fx.uv_receipt(
        "token-auditor",
        "[tool]\nrequirements = [{ name = \"token-auditor\", git = \"https://github.com/o/r?rev=2026.11.10\" }]\n",
    );
    let other = fx.other_copy("token-auditor");
    let o = fx.preview(true);
    let e = stderr(&o);
    assert_eq!(code(&o), 3, "{e}\n{}", text(&o.stdout));
    assert!(e.contains("E_CONFLICT"), "{e}");
    assert!(e.contains(&other.display().to_string()), "{e}");
    assert!(fx.changes().is_empty(), "{}", fx.log());
}

#[test]
fn a_source_that_builds_another_name_cannot_install_the_other_tool() {
    let fx = Fx::new();
    fs::create_dir_all(fx.root.join("agent_reap")).unwrap();
    fx.with_source("path:agent_reap");
    fx.marker("uv-builds", "agent-reap");
    let o = fx.apply(false);
    assert_eq!(code(&o), 1, "{}\n{}", stderr(&o), text(&o.stdout));
    assert!(
        stderr(&o).contains("E_IO_FAILED uv tool install token-auditor @ file://"),
        "{}",
        stderr(&o)
    );
    assert!(
        !fx.home
            .path()
            .join(".local/share/uv/tools/agent-reap")
            .exists()
    );
}
