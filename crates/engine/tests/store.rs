//! Storage behavior in an isolated HOME: topology, lock, atomic writes, journal, reconciliation.

mod common;

use common::*;
use dfm_engine::{Fail, Probe, Store, verify_identity};
use dfm_model::Code;
use dfm_model::state::{Class, Ledger, LedgerResource, OwnedOutput, Phase, Stamp};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

/// Every entry below `dir` with its bytes (a directory has none). The lock file is skipped: its
/// note is rewritten whenever a writer takes the lock.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    for p in files_below(dir) {
        if p.ends_with("dotfiles-manager.lock") {
            continue;
        }
        let m = fs::symlink_metadata(&p).unwrap();
        let bytes = if m.is_file() {
            fs::read(&p).unwrap()
        } else {
            vec![]
        };
        out.insert(p, bytes);
    }
    out
}

fn state_dir(h: &Home) -> PathBuf {
    h.0.join(".local/state/dotfiles-manager/state")
}

#[test]
fn init_builds_a_private_layout_once() {
    let h = Home::new();
    let (mut s, stamp) = init(&h);
    let state = h.0.join(".local/state/dotfiles-manager/state");
    for (p, mode) in [
        (state.clone(), 0o700),
        (state.join("receipts"), 0o700),
        (state.join("snapshots"), 0o700),
        (state.join("trials"), 0o700),
        (state.join("state.json"), 0o600),
        (state.join("ledger.json"), 0o600),
        (state.join("journal.jsonl"), 0o600),
    ] {
        assert_eq!(fs::metadata(&p).unwrap().mode() & 0o777, mode, "{p:?}");
    }
    assert_eq!(s.read_state().unwrap().binding, stamp);
    assert!(s.read_ledger().unwrap().resources.is_empty());
    assert_eq!(s.init(&stamp).unwrap_err().code, Code::StateInvalid);
}

#[test]
fn a_claim_below_a_file_or_a_link_loop_is_an_unsafe_parent() {
    let h = Home::new();
    let (s, _) = init(&h);
    fs::write(h.0.join("plain"), "x").unwrap();
    symlink("loop", h.0.join("loop")).unwrap();
    for parent in ["plain/sub", "loop/sub"] {
        let path = h.0.join(parent).join("leaf");
        let path = path.to_str().unwrap();
        let e = s.check_claim_for_plan(path).unwrap_err();
        assert_eq!(e.code, Code::ParentUnsafe, "{parent}: {e}");
        assert!(
            e.detail.contains("not a directory or is a link loop"),
            "{e}"
        );
        // Stored paths and writes keep one code.
        assert_eq!(
            s.check_claim(path).unwrap_err().code,
            Code::StateInvalid,
            "{parent}"
        );
    }
}

#[test]
fn damaged_or_lost_state_is_never_recreated() {
    let h = Home::new();
    let (mut s, stamp) = init(&h);
    let state = h.0.join(".local/state/dotfiles-manager/state");
    fs::remove_file(state.join("state.json")).unwrap();
    assert_eq!(s.init(&stamp).unwrap_err().code, Code::StateInvalid);
    assert_eq!(s.read_state().unwrap_err().code, Code::StateInvalid);
    assert!(!state.join("state.json").exists(), "nothing was rebuilt");
}

#[test]
fn the_writer_lock_is_exclusive_and_released_on_drop() {
    let h = Home::new();
    let first = open(&h);
    assert_eq!(
        code(Store::open_write(sys(&h), &h.layout(), Fail::none())),
        Code::Locked
    );
    // Readers take no lock.
    assert!(Store::open_read(sys(&h), &h.layout(), Fail::none()).is_ok());
    drop(first);
    open(&h);
}

#[test]
fn receipts_are_immutable_and_must_match_their_name() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    let r = receipt(&stamp, "run-1", vec![]);
    let name = s.write_receipt(&r).unwrap();
    assert_eq!(name, "20261010T000000.000000000Z-run-1.json");
    assert_eq!(code(s.write_receipt(&r)), Code::StorageInvalid);
    let loaded = s.load();
    assert_eq!(loaded.receipts.len(), 1);
    assert_eq!(loaded.receipts[0].1.as_ref().unwrap(), &r);

    let path =
        h.0.join(".local/state/dotfiles-manager/state/receipts")
            .join(&name);
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    fs::rename(
        &path,
        path.with_file_name("20261010T000000.000000000Z-other.json"),
    )
    .unwrap();
    let l = s.load();
    assert_eq!(
        l.receipts[0].1.as_ref().unwrap_err().code,
        Code::StateInvalid
    );
}

#[test]
fn claims_outside_home_or_inside_manager_storage_are_refused() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    let home = h.0.to_str().unwrap();
    for bad in [
        "/etc/hosts".to_string(),
        home.to_string(),
        format!("{home}/.local/state/dotfiles-manager/state/ledger.json"),
        format!("{home}/.config/dotfiles-manager/machine.toml"),
        format!("{home}/.local/state/dotfiles-manager.lock"),
    ] {
        let mut l = Ledger::empty(stamp.clone());
        l.resources.push(LedgerResource {
            resource: "r".into(),
            adapter: "a".into(),
            class: Class::Normal,
            op_id: "op1".into(),
            owned_outputs: vec![OwnedOutput {
                path: bad.clone(),
                mode: 0o600,
                fingerprint: Some("a".repeat(64)),
                coowned: None,
            }],
        });
        assert_eq!(code(s.write_ledger(&l)), Code::StateInvalid, "{bad}");
        assert_eq!(
            code(s.append_journal(&intent("op1", &bad))),
            Code::StateInvalid
        );
    }
    assert!(s.read_ledger().unwrap().resources.is_empty());
}

#[test]
fn snapshots_are_private_scoped_and_never_hold_sensitive_content() {
    let h = Home::new();
    let (s, _) = init(&h);
    s.write_snapshot("run-1", "core-x", b"old", Class::Normal)
        .unwrap();
    let p =
        h.0.join(".local/state/dotfiles-manager/state/snapshots/run-1");
    assert_eq!(fs::metadata(&p).unwrap().mode() & 0o777, 0o700);
    assert_eq!(
        fs::metadata(p.join("core-x")).unwrap().mode() & 0o777,
        0o600
    );
    assert_eq!(
        code(s.write_snapshot("run-1", "secret", b"hunter2", Class::Sensitive)),
        Code::StorageInvalid
    );
    assert_eq!(
        code(s.write_snapshot("../run-1", "x", b"x", Class::Normal)),
        Code::StorageInvalid
    );
    assert!(!p.join("secret").exists());
}

#[test]
fn an_interrupted_operation_is_reconciled_without_replay_or_ownership() {
    let h = Home::new();
    let (s, _) = init(&h);
    let out = h.0.join("out").to_str().unwrap().to_string();
    let ledger = s.read_ledger().unwrap();
    s.append_journal(&intent("op1", &out)).unwrap();
    s.append_journal(&intent("op2", &out)).unwrap();
    let home_before = tree(&h.0);
    let l = s.load();
    let findings = verify_identity(&l, &binding("/p/profile.toml", "m5"));
    assert_eq!(
        findings
            .iter()
            .filter(|f| f.code == Code::OpInterrupted)
            .count(),
        2
    );

    let done = s
        .reconcile(&|e| {
            if e.op == "op1" {
                Probe::Done
            } else {
                Probe::Unknown
            }
        })
        .unwrap();
    assert_eq!(
        done.iter().map(|d| (d.1.as_str(), d.2)).collect::<Vec<_>>(),
        [("op1", Phase::Done), ("op2", Phase::Unknown)]
    );
    assert!(
        s.reconcile(&|_| Probe::Done).unwrap().is_empty(),
        "nothing left to settle"
    );
    assert_eq!(
        s.read_ledger().unwrap(),
        ledger,
        "reconciliation never edits the ledger"
    );
    assert!(
        !s.read_ledger()
            .unwrap()
            .authorizes_delete("core.x", &out, &"a".repeat(64))
    );
    // Settling wrote journal entries only: no file appeared or changed anywhere else in HOME.
    let mut expected = home_before;
    let j =
        h.0.join(".local/state/dotfiles-manager/state/journal.jsonl");
    expected.insert(j.clone(), fs::read(&j).unwrap());
    assert_eq!(tree(&h.0), expected, "nothing was replayed");
    let phases: Vec<(String, Phase)> = s
        .read_journal()
        .unwrap()
        .into_iter()
        .map(|e| (e.op, e.phase))
        .collect();
    assert_eq!(
        phases,
        [
            ("op1".to_string(), Phase::Intent),
            ("op2".to_string(), Phase::Intent),
            ("op1".to_string(), Phase::Done),
            ("op2".to_string(), Phase::Unknown),
        ]
    );
}

#[test]
fn a_torn_journal_line_is_reported_and_never_extended() {
    let h = Home::new();
    let (s, _) = init(&h);
    let out = h.0.join("out").to_str().unwrap().to_string();
    s.append_journal(&intent("op1", &out)).unwrap();
    let j =
        h.0.join(".local/state/dotfiles-manager/state/journal.jsonl");
    let mut bytes = fs::read(&j).unwrap();
    bytes.truncate(bytes.len() - 10);
    fs::write(&j, &bytes).unwrap();
    assert_eq!(code(s.read_journal()), Code::StateInvalid);
    assert_eq!(
        code(s.append_journal(&intent("op2", &out))),
        Code::StateInvalid
    );
    assert_eq!(
        fs::read(&j).unwrap(),
        bytes,
        "the damaged journal was not touched"
    );
}

#[test]
fn identity_mismatches_and_unreadable_documents_are_findings() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    s.write_receipt(&receipt(&stamp, "run-1", vec![])).unwrap();
    let other = Stamp::of(&binding("/p/other.toml", "m5"));
    let mut foreign = receipt(&other, "run-2", vec![]);
    foreign.started_at = "2026-10-11T00:00:00.000000000Z".into();
    // The store refuses to write a foreign receipt, so put one there by hand.
    let dir = h.0.join(".local/state/dotfiles-manager/state/receipts");
    let fpath = dir.join(foreign.file_name().unwrap());
    fs::write(&fpath, dfm_model::state::canonical(&foreign).unwrap()).unwrap();
    fs::set_permissions(&fpath, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(dir.join("bad.json"), "{").unwrap();
    fs::set_permissions(dir.join("bad.json"), fs::Permissions::from_mode(0o600)).unwrap();
    let findings = verify_identity(&s.load(), &binding("/p/profile.toml", "m5"));
    let by = |c| findings.iter().filter(|f| f.code == c).collect::<Vec<_>>();
    assert_eq!(by(Code::IdentityMismatch).len(), 1, "{findings:?}");
    assert!(by(Code::IdentityMismatch)[0].file.contains("run-2"));
    assert_eq!(by(Code::StateInvalid).len(), 1, "{findings:?}");
    assert_eq!(findings.len(), 2);
}

#[test]
fn redirected_roots_and_conflicting_types_are_refused_with_zero_foreign_writes() {
    let foreign = Home::new();
    for victim in [".local/state/dotfiles-manager", ".local/state", ".local"] {
        let h = Home::new();
        let link = h.0.join(victim);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        fs::set_permissions(link.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&foreign.0, &link).unwrap();
        let r = Store::open_write(sys(&h), &h.layout(), Fail::none());
        assert_eq!(code(r), Code::StorageInvalid, "{victim}");
        assert!(
            files_below(&foreign.0).is_empty(),
            "{victim}: foreign dir was written"
        );
    }
    // A file where a directory belongs, and a symlinked state or receipts directory.
    let h = Home::new();
    let root = h.0.join(".local/state/dotfiles-manager");
    fs::create_dir_all(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(root.join("state"), "file").unwrap();
    // A writer refuses a mistyped state path when it opens, before any init or effect.
    assert_eq!(
        code(Store::open_write(sys(&h), &h.layout(), Fail::none())),
        Code::StorageInvalid
    );
    fs::remove_file(root.join("state")).unwrap();
    let (s, _) = init(&h);
    drop(s);
    let rec = root.join("state/receipts");
    fs::remove_dir(&rec).unwrap();
    symlink(&foreign.0, &rec).unwrap();
    assert_eq!(
        code(Store::open_read(sys(&h), &h.layout(), Fail::none())),
        Code::StorageInvalid
    );
    // The writer refuses on open, so no receipt is ever written through the link.
    assert_eq!(
        code(Store::open_write(sys(&h), &h.layout(), Fail::none())),
        Code::StorageInvalid
    );
    assert!(files_below(&foreign.0).is_empty());
}

#[test]
fn permissions_and_owners_are_checked_not_repaired() {
    let h = Home::new();
    let (s, _) = init(&h);
    drop(s);
    let root = h.0.join(".local/state/dotfiles-manager");
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        code(Store::open_read(sys(&h), &h.layout(), Fail::none())),
        Code::StorageInvalid
    );
    assert_eq!(
        fs::metadata(&root).unwrap().mode() & 0o777,
        0o755,
        "not repaired"
    );
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let ledger = root.join("state/ledger.json");
    fs::set_permissions(&ledger, fs::Permissions::from_mode(0o644)).unwrap();
    let s = Store::open_read(sys(&h), &h.layout(), Fail::none())
        .unwrap()
        .unwrap();
    assert_eq!(code(s.read_ledger()), Code::StorageInvalid);
    // A wrong owner is a refusal too.
    let mut other = sys(&h);
    other.uid += 1;
    assert_eq!(
        code(Store::open_read(other, &h.layout(), Fail::none())),
        Code::StorageInvalid
    );
}

#[test]
fn a_macos_style_alias_of_home_is_recognized() {
    let h = Home::new();
    let alias_dir = Home::new();
    let alias = alias_dir.0.join("home-alias");
    symlink(&h.0, &alias).unwrap();
    let l = layout(&alias);
    let mut s = Store::open_write(sys(&h), &l, Fail::none()).unwrap();
    s.init(&Stamp::of(&binding("/p/profile.toml", "m5")))
        .unwrap();
    assert!(
        h.0.join(".local/state/dotfiles-manager/state/state.json")
            .exists()
    );
}

#[test]
fn a_ledger_for_another_identity_is_refused_on_read_and_write_and_stays_unchanged() {
    let h = Home::new();
    let (s, _) = init(&h);
    let other = Stamp::of(&binding("/p/other.toml", "m5"));
    let before = fs::read(h.0.join(".local/state/dotfiles-manager/state/ledger.json")).unwrap();
    let foreign = ledger_with(&other, &h, "core.x", "a", 'a');
    assert_eq!(code(s.write_ledger(&foreign)), Code::IdentityMismatch);
    let on_disk = h.0.join(".local/state/dotfiles-manager/state/ledger.json");
    assert_eq!(fs::read(&on_disk).unwrap(), before);
    // A foreign-stamped ledger put there by hand is refused on read, and gives no authority.
    fs::write(&on_disk, dfm_model::state::canonical(&foreign).unwrap()).unwrap();
    assert_eq!(code(s.read_ledger()), Code::IdentityMismatch);
    let findings = verify_identity(&s.load(), &binding("/p/profile.toml", "m5"));
    assert!(
        findings
            .iter()
            .any(|f| f.code == Code::IdentityMismatch && f.file == "ledger.json")
    );
    // Receipts and trials are held to the same rule.
    let r = receipt(&other, "run-9", vec![]);
    assert_eq!(code(s.write_receipt(&r)), Code::IdentityMismatch);
    assert!(
        fs::read_dir(h.0.join(".local/state/dotfiles-manager/state/receipts"))
            .unwrap()
            .next()
            .is_none()
    );
}

#[test]
fn a_hand_written_ledger_cannot_own_paths_outside_home_or_manager_storage() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    let on_disk = h.0.join(".local/state/dotfiles-manager/state/ledger.json");
    let home = h.0.to_str().unwrap().to_string();
    for bad in [
        "/etc/hosts".to_string(),
        format!("{home}/.local/state/dotfiles-manager/state/state.json"),
        format!("{home}/.LOCAL/state/Dotfiles-Manager/state/state.json"),
        format!("{home}/.local/share/dotfiles-manager/toolchains/1.98.1/bin/cargo"),
        format!("{home}/.cache/dotfiles-manager/build"),
        format!("{home}/.local/state"),
        format!("{home}/.config"),
    ] {
        let mut l = ledger_with(&stamp, &h, "core.x", "a", 'a');
        l.resources[0].owned_outputs[0].path = bad.clone();
        fs::write(&on_disk, dfm_model::state::canonical(&l).unwrap()).unwrap();
        fs::set_permissions(&on_disk, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(code(s.read_ledger()), Code::StateInvalid, "{bad}");
        let loaded = s.load();
        assert!(
            loaded.ledger.is_err(),
            "{bad}: no authority is read from it"
        );
        let findings = verify_identity(&loaded, &binding("/p/profile.toml", "m5"));
        assert!(findings.iter().any(|f| f.file == "ledger.json"), "{bad}");
    }
}

#[test]
fn claims_cover_data_cache_ancestors_case_and_symlinked_parents() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    let home = h.0.to_str().unwrap().to_string();
    // A symlink inside HOME that points at the manager's own storage.
    symlink(
        h.0.join(".local/state/dotfiles-manager"),
        h.0.join("sneaky"),
    )
    .unwrap();
    let outside = Home::new();
    symlink(&outside.0, h.0.join("away")).unwrap();
    for bad in [
        format!("{home}/.local/share/dotfiles-manager/toolchains/x"),
        format!("{home}/.cache/dotfiles-manager"),
        format!("{home}/.CONFIG/dotfiles-manager/machine.toml"),
        format!("{home}/.local/state"),
        format!("{home}/sneaky/state/ledger.json"),
        format!("{home}/away/file"),
    ] {
        let mut l = ledger_with(&stamp, &h, "core.x", "a", 'a');
        l.resources[0].owned_outputs[0].path = bad.clone();
        assert_eq!(code(s.write_ledger(&l)), Code::StateInvalid, "{bad}");
        assert_eq!(
            code(s.append_journal(&intent("op1", &bad))),
            Code::StateInvalid,
            "{bad}"
        );
    }
    // The leaf itself may be a symlink: a link is a legitimate claim.
    symlink("/etc/hosts", h.0.join("link")).unwrap();
    let mut l = ledger_with(&stamp, &h, "core.x", "link", 'a');
    s.write_ledger(&l).unwrap();
    l.resources.clear();
    s.write_ledger(&l).unwrap();
    assert!(fs::read_dir(&outside.0).unwrap().next().is_none());
}

#[test]
fn the_holder_stops_when_its_lock_file_is_removed_or_replaced() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    let lock = h.0.join(".local/state/dotfiles-manager.lock");
    fs::remove_file(&lock).unwrap();
    // The old holder is fenced: it refuses every further write.
    assert_eq!(
        code(s.write_ledger(&ledger_with(&stamp, &h, "core.x", "a", 'a'))),
        Code::Locked
    );
    assert_eq!(
        code(s.append_journal(&intent("op1", h.0.join("o").to_str().unwrap()))),
        Code::Locked
    );
    drop(s);
    // A replaced file is caught the same way.
    let s = open(&h);
    fs::remove_file(&lock).unwrap();
    fs::write(&lock, "x").unwrap();
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        code(s.write_ledger(&ledger_with(&stamp, &h, "core.x", "a", 'a'))),
        Code::Locked
    );
}

#[test]
fn a_planted_fifo_or_loose_lock_file_cannot_hang_or_be_trusted() {
    let h = Home::new();
    let parent = h.0.join(".local/state");
    fs::create_dir_all(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    let lock = parent.join("dotfiles-manager.lock");
    assert!(
        std::process::Command::new("/usr/bin/mkfifo")
            .arg(&lock)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        code(Store::open_write(sys(&h), &h.layout(), Fail::none())),
        Code::StorageInvalid
    );
    fs::remove_file(&lock).unwrap();
    fs::write(&lock, "").unwrap();
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o666)).unwrap();
    assert_eq!(
        code(Store::open_write(sys(&h), &h.layout(), Fail::none())),
        Code::StorageInvalid
    );
}

#[test]
fn a_lock_file_that_is_a_second_name_for_a_user_file_is_refused_untouched() {
    let h = Home::new();
    let parent = h.0.join(".local/state");
    fs::create_dir_all(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    let other = h.0.join("precious");
    fs::write(&other, "keep me").unwrap();
    fs::set_permissions(&other, fs::Permissions::from_mode(0o600)).unwrap();
    fs::hard_link(&other, parent.join("dotfiles-manager.lock")).unwrap();
    assert_eq!(
        code(Store::open_write(sys(&h), &h.layout(), Fail::none())),
        Code::StorageInvalid
    );
    assert_eq!(fs::read_to_string(&other).unwrap(), "keep me");
}

#[test]
fn the_directory_chain_is_checked_again_just_before_each_write() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    let foreign = Home::new();
    let state = h.0.join(".local/state/dotfiles-manager/state");
    // Swap `receipts` for a link after the store was opened and validated.
    fs::remove_dir(state.join("receipts")).unwrap();
    symlink(&foreign.0, state.join("receipts")).unwrap();
    assert_eq!(
        code(s.write_receipt(&receipt(&stamp, "run-1", vec![]))),
        Code::StorageInvalid
    );
    assert!(fs::read_dir(&foreign.0).unwrap().next().is_none());
    // The same for the state root itself.
    let root = h.0.join(".local/state/dotfiles-manager");
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        code(s.write_ledger(&ledger_with(&stamp, &h, "core.x", "a", 'a'))),
        Code::StorageInvalid
    );
    assert_eq!(
        code(s.append_journal(&intent("op1", h.0.join("o").to_str().unwrap()))),
        Code::StorageInvalid
    );
}

#[test]
fn load_reports_listing_errors_odd_names_and_stray_snapshot_files() {
    let h = Home::new();
    let (s, _) = init(&h);
    let state = h.0.join(".local/state/dotfiles-manager/state");
    s.write_snapshot("run-1", "core-x", b"old", Class::Normal)
        .unwrap();
    fs::write(state.join("snapshots/run-1/.core-y.1.2.3.tmp"), "half").unwrap();
    let l = s.load();
    assert!(
        l.strays
            .iter()
            .any(|x| x.contains("snapshots/run-1/.core-y")),
        "{:?}",
        l.strays
    );
    // An unreadable directory is a finding, not an empty listing.
    fs::set_permissions(state.join("trials"), fs::Permissions::from_mode(0o000)).unwrap();
    let l = s.load();
    assert!(
        l.problems
            .iter()
            .any(|p| p.file == "trials" && p.detail.contains("cannot list")),
        "{:?}",
        l.problems
    );
    fs::set_permissions(state.join("trials"), fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn secrets_are_redacted_in_text_and_refused_in_names() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    let s = s.with_secrets(vec!["hunter2".into()]);
    let state = h.0.join(".local/state/dotfiles-manager/state");
    let out = h.0.join("out").to_str().unwrap().to_string();
    let mut e = intent("op1", &out);
    e.reason = Some("auth failed for hunter2".into());
    e.token = Some("tok-hunter2".into());
    s.append_journal(&e).unwrap();
    let mut r = receipt(&stamp, "run-1", vec![out.clone()]);
    r.command = "sync hunter2".into();
    r.operations[0].error = Some("bad hunter2".into());
    s.write_receipt(&r).unwrap();
    // Names cannot be redacted without breaking them, so they are refused, and not echoed.
    let named = h.0.join("tok-hunter2").to_str().unwrap().to_string();
    let bad = s.append_journal(&intent("op2", &named)).unwrap_err();
    assert_eq!(bad.code, Code::StateInvalid);
    assert!(!bad.detail.contains("hunter2"));
    let mut l = ledger_with(&stamp, &h, "core.x", "tok-hunter2", 'a');
    assert_eq!(code(s.write_ledger(&l)), Code::StateInvalid);
    l.resources.clear();
    s.write_ledger(&l).unwrap();
    let mut files = vec![state.join("journal.jsonl"), state.join("ledger.json")];
    files.extend(
        fs::read_dir(state.join("receipts"))
            .unwrap()
            .map(|e| e.unwrap().path()),
    );
    for f in files {
        let body = fs::read_to_string(&f).unwrap();
        assert!(!body.contains("hunter2"), "{f:?}");
    }
}

#[test]
fn reconcile_refuses_a_torn_journal_and_leaves_it_alone() {
    let h = Home::new();
    let (s, _) = init(&h);
    let out = h.0.join("out").to_str().unwrap().to_string();
    s.append_journal(&intent("op1", &out)).unwrap();
    s.append_journal(&intent("op2", &out)).unwrap();
    let j =
        h.0.join(".local/state/dotfiles-manager/state/journal.jsonl");
    let mut bytes = fs::read(&j).unwrap();
    bytes.truncate(bytes.len() - 7);
    fs::write(&j, &bytes).unwrap();
    assert_eq!(code(s.reconcile(&|_| Probe::Done)), Code::StateInvalid);
    assert_eq!(fs::read(&j).unwrap(), bytes);
}

#[test]
fn a_torn_final_journal_line_is_repaired_and_a_torn_middle_line_is_not() {
    let h = Home::new();
    let (s, _) = init(&h);
    let out = h.0.join("out").to_str().unwrap().to_string();
    s.append_journal(&intent("op1", &out)).unwrap();
    let j =
        h.0.join(".local/state/dotfiles-manager/state/journal.jsonl");
    let sound = fs::read(&j).unwrap();
    // Nothing torn: nothing changes.
    assert_eq!(s.repair_torn_journal().unwrap(), 0);
    assert_eq!(fs::read(&j).unwrap(), sound);
    // A partial line after the last newline is cut, and the repair is journaled first.
    let mut torn = sound.clone();
    torn.extend_from_slice(b"{\"schema\":2,\"op_");
    fs::write(&j, &torn).unwrap();
    assert_eq!(s.read_journal().unwrap_err().code, Code::StateInvalid);
    assert_eq!(s.repair_torn_journal().unwrap(), 16);
    let entries = s.read_journal().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].op, "repair");
    assert_eq!(entries[1].phase, Phase::Failed);
    assert!(
        entries[1]
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("torn line repaired") && r.contains("16 bytes"))
    );
    assert!(fs::read(&j).unwrap().starts_with(&sound));
    // Appending works again.
    s.append_journal(&intent("op2", &out)).unwrap();
    // A damaged line that is not the last one is a hard error and is left alone.
    let mut bytes = fs::read(&j).unwrap();
    bytes[3] = b'#';
    bytes.extend_from_slice(b"{\"torn");
    fs::write(&j, &bytes).unwrap();
    assert_eq!(code(s.repair_torn_journal()), Code::StateInvalid);
    assert_eq!(fs::read(&j).unwrap(), bytes);
}

#[test]
fn claims_are_judged_by_identity_so_aliases_and_links_cannot_reach_manager_paths() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    let home = h.0.to_str().unwrap().to_string();
    // A directory link into the state root, and a link chain through it.
    symlink(
        h.0.join(".local/state/dotfiles-manager"),
        h.0.join("sneaky"),
    )
    .unwrap();
    symlink(h.0.join("sneaky"), h.0.join("sneakier")).unwrap();
    let mut paths = vec![
        format!("{home}/sneaky/state/ledger.json"),
        format!("{home}/sneakier/state/state.json"),
    ];
    // APFS folds case and many Unicode characters, so another spelling can be the same
    // directory. Use whichever aliases this volume really resolves to the state root.
    for alias in [
        ".LOCAL/STATE/DOTFILES-MANAGER",
        ".local/state/dotfile\u{17f}-manager",
    ] {
        let probe = h.0.join(alias);
        if fs::metadata(&probe).is_ok_and(|m| {
            m.ino()
                == fs::metadata(h.0.join(".local/state/dotfiles-manager"))
                    .unwrap()
                    .ino()
        }) {
            paths.push(format!("{home}/{alias}/state/ledger.json"));
        }
    }
    for bad in paths {
        let mut l = ledger_with(&stamp, &h, "core.x", "a", 'a');
        l.resources[0].owned_outputs[0].path = bad.clone();
        assert_eq!(code(s.write_ledger(&l)), Code::StateInvalid, "{bad}");
        // The same hand-written ledger is refused on read, and gives no delete authority.
        let on_disk = h.0.join(".local/state/dotfiles-manager/state/ledger.json");
        fs::write(&on_disk, dfm_model::state::canonical(&l).unwrap()).unwrap();
        fs::set_permissions(&on_disk, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(code(s.read_ledger()), Code::StateInvalid, "{bad}");
        assert!(
            s.authorizes_delete("core.x", &bad, &"a".repeat(64))
                .is_err(),
            "{bad}"
        );
        fs::write(
            &on_disk,
            dfm_model::state::canonical(&Ledger::empty(stamp.clone())).unwrap(),
        )
        .unwrap();
    }
}

#[test]
fn delete_authority_is_decided_again_at_use_time() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    fs::create_dir_all(h.0.join("real")).unwrap();
    let file = h.0.join("real/owned").to_str().unwrap().to_string();
    let mut l = Ledger::empty(stamp.clone());
    l.record(LedgerResource {
        resource: "core.x".into(),
        adapter: "fs-link/v1".into(),
        class: Class::Normal,
        op_id: "op1".into(),
        owned_outputs: vec![OwnedOutput {
            path: file.clone(),
            mode: 0o600,
            fingerprint: Some("a".repeat(64)),
            coowned: None,
        }],
    })
    .unwrap();
    s.write_ledger(&l).unwrap();
    assert!(
        s.authorizes_delete("core.x", &file, &"a".repeat(64))
            .unwrap()
    );
    assert!(
        !s.authorizes_delete("core.x", &file, &"b".repeat(64))
            .unwrap(),
        "conflict"
    );
    // The owned directory is replaced by a link into the manager's storage after the ledger was
    // written. The ledger still lists the path, but the authority is refused now.
    fs::remove_dir_all(h.0.join("real")).unwrap();
    symlink(h.0.join(".local/state/dotfiles-manager"), h.0.join("real")).unwrap();
    assert!(
        s.authorizes_delete("core.x", &file, &"a".repeat(64))
            .is_err()
    );
}

#[test]
fn refusals_after_the_first_write_are_stamped_as_after_a_mutation() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    assert!(s.mutated(), "init changed the disk");
    let other = Stamp::of(&binding("/p/other.toml", "m5"));
    let e = s
        .write_ledger(&ledger_with(&other, &h, "core.x", "a", 'a'))
        .unwrap_err();
    assert!(e.mutated, "a refusal after init is after a mutation");
    drop(s);
    let s = open(&h);
    assert!(!s.mutated());
    let e = s
        .write_ledger(&ledger_with(&other, &h, "core.x", "a", 'a'))
        .unwrap_err();
    assert!(!e.mutated, "nothing was written yet");
    s.write_ledger(&ledger_with(&stamp, &h, "core.x", "a", 'a'))
        .unwrap();
    let e = s
        .write_ledger(&ledger_with(&other, &h, "core.x", "a", 'a'))
        .unwrap_err();
    assert!(e.mutated);
    assert_eq!(e.exit(), dfm_model::Exit::Failed);
}

#[test]
fn writes_over_the_size_caps_are_refused_before_anything_is_written() {
    use dfm_engine::{Dir, Fail as F, Sys as S};
    let h = Home::new();
    let (s, stamp) = init(&h);
    // A receipt with enough operations to pass the write cap.
    let mut r = receipt(&stamp, "run-big", vec![]);
    let one = r.operations[0].clone();
    r.operations = (0..20_000)
        .map(|i| {
            let mut o = one.clone();
            o.id = format!("op{i}");
            o.resource = "r".repeat(250);
            o.adapter = "a".repeat(250);
            o
        })
        .collect();
    r.result.counts = dfm_model::state::count_statuses(&r.operations);
    let err = s.write_receipt(&r).unwrap_err();
    assert_eq!(err.code, Code::LimitExceeded);
    assert!(
        err.detail.contains("the write cap is 4194304"),
        "{}",
        err.detail
    );
    assert!(
        fs::read_dir(h.0.join(".local/state/dotfiles-manager/state/receipts"))
            .unwrap()
            .next()
            .is_none()
    );
    // The journal cap, exercised on the file primitive with a small limit.
    let dir = Home::new();
    let f = dir.0.join("journal.jsonl");
    fs::write(&f, "").unwrap();
    fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
    let d = Dir::open_plain(&dir.0).unwrap();
    let sys = S {
        uid: fs::metadata(&dir.0).unwrap().uid(),
    };
    d.append_line(&sys, "journal.jsonl", b"0123456789\n", 20, &F::none(), "t")
        .unwrap();
    let err = d
        .append_line(&sys, "journal.jsonl", b"0123456789\n", 20, &F::none(), "t")
        .unwrap_err();
    assert_eq!(err.code, Code::LimitExceeded);
    assert_eq!(fs::read(&f).unwrap(), b"0123456789\n");
}

#[test]
fn many_concurrent_open_writers_only_ever_see_locked_or_success() {
    let h = Home::new();
    let results: Vec<_> = std::thread::scope(|sc| {
        let tasks: Vec<_> = (0..16)
            .map(|_| sc.spawn(|| Store::open_write(sys(&h), &h.layout(), Fail::none()).map(|_| ())))
            .collect();
        tasks.into_iter().map(|t| t.join().unwrap()).collect()
    });
    assert!(results.iter().any(Result::is_ok));
    for r in results {
        if let Err(e) = r {
            assert_eq!(e.code, Code::Locked, "{e}");
        }
    }
}

#[test]
fn a_receipt_with_an_operation_that_never_ran_is_written_and_read_back() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    let mut r = receipt(&stamp, "run-2", vec![]);
    let mut never = r.operations[0].clone();
    never.id = "op2".into();
    never.status = dfm_model::state::Status::NotStarted;
    never.started_at = None;
    never.finished_at = None;
    r.operations.push(never);
    r.result.counts = dfm_model::state::count_statuses(&r.operations);
    s.write_receipt(&r).unwrap();
    let loaded = s.load();
    assert_eq!(loaded.receipts.len(), 1);
    assert_eq!(loaded.receipts[0].1.as_ref().unwrap(), &r);
}

#[test]
fn claims_under_a_missing_reserved_parent_are_refused_even_by_unicode_alias() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    let home = h.0.to_str().unwrap().to_string();
    // Fresh HOME: .local/share and the data directory do not exist at all.
    assert!(!h.0.join(".local/share").exists());
    for bad in [
        format!("{home}/.local/\u{17f}hare/dotfiles-manager/new"),
        format!("{home}/.local/share/dotfiles-manager/new"),
        format!("{home}/.CACHE/DOTFILE\u{17f}-MANAGER/build"),
    ] {
        let mut l = ledger_with(&stamp, &h, "core.x", "a", 'a');
        l.resources[0].owned_outputs[0].path = bad.clone();
        assert_eq!(code(s.write_ledger(&l)), Code::StateInvalid, "{bad}");
    }
    // The same when only the parent exists.
    fs::create_dir_all(h.0.join(".local/share")).unwrap();
    let bad = format!("{home}/.local/\u{17f}hare/dotfiles-manager/new");
    let mut l = ledger_with(&stamp, &h, "core.x", "a", 'a');
    l.resources[0].owned_outputs[0].path = bad.clone();
    assert_eq!(code(s.write_ledger(&l)), Code::StateInvalid, "{bad}");
}

#[test]
fn a_hand_written_trial_with_foreign_paths_is_a_finding_not_a_trial() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    let dir = h.0.join(".local/state/dotfiles-manager/state/trials");
    for (n, bad) in [
        ("t1", "/etc/hosts".to_string()),
        (
            "t2",
            h.0.join(".local/state/dotfiles-manager/state/state.json")
                .to_str()
                .unwrap()
                .to_string(),
        ),
    ] {
        let t = dfm_model::state::TrialRecord {
            schema: dfm_model::state::SCHEMA,
            binding: stamp.clone(),
            trial_id: n.into(),
            tool: "atuin".into(),
            created_unix_ns: 1,
            baseline: dfm_model::state::Baseline {
                data: vec![],
                tool_preexisting: false,
                paths: vec![dfm_model::state::BaselinePath {
                    path: bad,
                    existed: false,
                    sha256: None,
                }],
                owners: vec![],
            },
            owned_outputs: vec![],
            package: None,
            unknown: vec![],
            adopted: None,
            script: None,
        };
        let f = dir.join(format!("{n}.json"));
        fs::write(&f, dfm_model::state::canonical(&t).unwrap()).unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let loaded = s.load();
    assert_eq!(loaded.trials.len(), 2);
    assert!(
        loaded
            .trials
            .iter()
            .all(|(_, t)| t.as_ref().is_err_and(|e| e.code == Code::StateInvalid))
    );
}

#[test]
fn a_trial_path_under_a_link_parent_is_a_finding() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    let outside = Home::new();
    symlink(&outside.0, h.0.join("away")).unwrap();
    let dir = h.0.join(".local/state/dotfiles-manager/state/trials");
    for (n, baseline, owned) in [("t1", true, false), ("t2", false, true)] {
        let path = h.0.join("away/x").to_str().unwrap().to_string();
        let t = dfm_model::state::TrialRecord {
            schema: dfm_model::state::SCHEMA,
            binding: stamp.clone(),
            trial_id: n.into(),
            tool: "atuin".into(),
            created_unix_ns: 1,
            baseline: dfm_model::state::Baseline {
                data: vec![],
                tool_preexisting: false,
                paths: if baseline {
                    vec![dfm_model::state::BaselinePath {
                        path: path.clone(),
                        existed: false,
                        sha256: None,
                    }]
                } else {
                    vec![]
                },
                owners: vec![],
            },
            owned_outputs: if owned { vec![path] } else { vec![] },
            package: None,
            unknown: vec![],
            adopted: None,
            script: None,
        };
        let f = dir.join(format!("{n}.json"));
        fs::write(&f, dfm_model::state::canonical(&t).unwrap()).unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let loaded = s.load();
    assert_eq!(loaded.trials.len(), 2);
    assert!(
        loaded
            .trials
            .iter()
            .all(|(_, t)| t.as_ref().is_err_and(|e| e.code == Code::StateInvalid)),
        "{:?}",
        loaded.trials
    );
}

#[test]
fn a_snapshot_symlink_directory_wrong_mode_or_bad_name_is_a_finding() {
    let h = Home::new();
    let (s, _) = init(&h);
    let snaps = h.0.join(".local/state/dotfiles-manager/state/snapshots");
    s.write_snapshot("run-1", "good", b"old", Class::Normal)
        .unwrap();
    assert!(s.load().problems.is_empty(), "{:?}", s.load().problems);
    let run = snaps.join("run-1");
    fs::write(h.0.join("target"), "x").unwrap();
    symlink(h.0.join("target"), run.join("link")).unwrap();
    fs::create_dir(run.join("dir")).unwrap();
    s.write_snapshot("run-1", "loose", b"old", Class::Normal)
        .unwrap();
    fs::set_permissions(run.join("loose"), fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(run.join("bad name"), "x").unwrap();
    let files: Vec<String> = s.load().problems.into_iter().map(|p| p.file).collect();
    for n in ["link", "dir", "loose", "bad name"] {
        assert!(
            files.contains(&format!("snapshots/run-1/{n}")),
            "{n}: {files:?}"
        );
    }
    assert!(!files.iter().any(|f| f.ends_with("/good")), "{files:?}");
}

#[test]
fn an_empty_snapshot_directory_with_an_invalid_name_is_a_finding() {
    let h = Home::new();
    let (s, _) = init(&h);
    let snaps = h.0.join(".local/state/dotfiles-manager/state/snapshots");
    fs::create_dir(snaps.join("run-1")).unwrap();
    fs::set_permissions(snaps.join("run-1"), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(s.load().problems.is_empty(), "{:?}", s.load().problems);
    assert!(s.load().strays.is_empty(), "{:?}", s.load().strays);
    fs::create_dir(snaps.join("bad name")).unwrap();
    fs::set_permissions(snaps.join("bad name"), fs::Permissions::from_mode(0o700)).unwrap();
    symlink(h.0.join("nowhere"), snaps.join("link")).unwrap();
    fs::write(snaps.join("file"), "x").unwrap();
    let loaded = s.load();
    let files: Vec<&str> = loaded.problems.iter().map(|p| p.file.as_str()).collect();
    assert!(files.contains(&"snapshots/bad name"), "{files:?}");
    for n in ["link", "file"] {
        assert!(
            loaded
                .strays
                .iter()
                .any(|f| f.starts_with(&format!("snapshots/{n} "))),
            "{n}: {:?}",
            loaded.strays
        );
    }
}

#[test]
fn every_write_cap_is_enforced_before_anything_is_written() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    let state = h.0.join(".local/state/dotfiles-manager/state");
    let home = h.0.to_str().unwrap();
    // Ledger: many resources, each with a path.
    let mut l = Ledger::empty(stamp.clone());
    l.resources = (0..30_000)
        .map(|i| LedgerResource {
            resource: format!("core.{i}"),
            adapter: "fs-link/v1".into(),
            class: Class::Normal,
            op_id: "op1".into(),
            owned_outputs: vec![OwnedOutput {
                path: format!("{home}/f{i}-{}", "x".repeat(150)),
                mode: 0o600,
                fingerprint: Some("a".repeat(64)),
                coowned: None,
            }],
        })
        .collect();
    let before = fs::read(state.join("ledger.json")).unwrap();
    let e = s.write_ledger(&l).unwrap_err();
    assert_eq!(e.code, Code::LimitExceeded, "{e}");
    assert_eq!(fs::read(state.join("ledger.json")).unwrap(), before);
    // Trial: a baseline with many long paths.
    let t = dfm_model::state::TrialRecord {
        schema: dfm_model::state::SCHEMA,
        binding: stamp.clone(),
        trial_id: "big".into(),
        tool: "atuin".into(),
        created_unix_ns: 1,
        baseline: dfm_model::state::Baseline {
            data: vec![],
            tool_preexisting: false,
            paths: (0..2_000)
                .map(|i| dfm_model::state::BaselinePath {
                    path: format!("{home}/{i}-{}", "y".repeat(2_100)),
                    existed: false,
                    sha256: None,
                })
                .collect(),
            owners: vec![],
        },
        owned_outputs: vec![],
        package: None,
        unknown: vec![],
        adopted: None,
        script: None,
    };
    assert_eq!(code(s.write_trial(&t)), Code::LimitExceeded);
    assert!(!state.join("trials/big.json").exists());
    // Snapshot.
    let big = vec![0u8; dfm_model::state::MAX_WRITE_BYTES + 1];
    assert_eq!(
        code(s.write_snapshot("run-1", "big", &big, Class::Normal)),
        Code::LimitExceeded
    );
    assert!(!state.join("snapshots/run-1").exists());
    // Journal: fill the file to the cap, then append through the real entry point.
    let j = state.join("journal.jsonl");
    let fill = vec![b'\n'; usize::try_from(dfm_model::state::MAX_JOURNAL_BYTES).unwrap() - 10];
    fs::write(&j, &fill).unwrap();
    fs::set_permissions(&j, fs::Permissions::from_mode(0o600)).unwrap();
    let out = h.0.join("o").to_str().unwrap().to_string();
    let e = s.append_journal(&intent("op1", &out)).unwrap_err();
    assert_eq!(e.code, Code::LimitExceeded, "{e}");
    assert_eq!(fs::read(&j).unwrap(), fill, "a full journal is left alone");
}

// ---- DFM-57 WP-B ----------------------------------------------------------------------------

#[test]
fn a_writer_refuses_a_state_directory_that_lacks_a_subdirectory_and_changes_nothing() {
    for missing in ["receipts", "snapshots", "trials"] {
        let h = Home::new();
        let (s, _) = init(&h);
        drop(s);
        fs::remove_dir(state_dir(&h).join(missing)).unwrap();
        let before = tree(&h.0);
        let e = Store::open_write(sys(&h), &h.layout(), Fail::none()).unwrap_err();
        assert_eq!(e.code, Code::StorageInvalid, "{missing}: {e}");
        assert!(e.detail.contains(missing), "{missing}: {e}");
        assert_eq!(
            tree(&h.0),
            before,
            "{missing}: HOME and the state store are unchanged"
        );
        // The reader still opens it, and `state check` reports the directory as a finding.
        let r = Store::open_read(sys(&h), &h.layout(), Fail::none())
            .unwrap()
            .unwrap();
        assert!(
            r.load()
                .problems
                .iter()
                .any(|p| p.file == missing && p.detail.contains("missing")),
            "{missing}"
        );
    }
}

fn two_output_intent(h: &Home) -> dfm_model::state::JournalEntry {
    let mut e = intent("create-file", h.0.join("one").to_str().unwrap());
    // Recovery compares the domain-separated file fingerprint, not a plain digest.
    let sha = dfm_model::plan::file_fingerprint(b"x");
    let outs = &mut e.recovery.as_mut().unwrap().outputs;
    outs[0].expected_sha256 = Some(sha.clone());
    outs.push(dfm_model::state::RecoveryOutput {
        path: h.0.join("two").to_str().unwrap().into(),
        existed_before: false,
        expected_sha256: Some(sha),
    });
    e
}

#[test]
fn an_intent_with_more_than_one_output_is_never_probed_by_its_first_output() {
    let h = Home::new();
    let (s, _) = init(&h);
    // The first output holds exactly the expected content, the second does not exist.
    fs::write(h.0.join("one"), "x").unwrap();
    s.append_journal(&two_output_intent(&h)).unwrap();
    let home = dfm_engine::Dir::open_home(&sys(&h), &h.0).unwrap();
    let w = (&sys(&h), &home, h.0.as_path());

    let st = dfm_engine::recover(&s, w).unwrap();
    assert!(st.closed.is_empty(), "{:?}", st.closed);
    assert_eq!(st.open.len(), 1);
    assert_eq!(
        st.open[0].paths.len(),
        2,
        "both recorded paths stay blocked"
    );
    let last = s.read_journal().unwrap().pop().unwrap();
    assert_eq!(last.phase, Phase::Unknown);

    // The operator cannot resolve it as done either: nothing can be checked.
    let before = tree(&h.0);
    let e = dfm_engine::resolve(&s, w, "run-1", true).unwrap_err();
    assert_eq!(e.code, Code::Conflict);
    assert_eq!(tree(&h.0), before, "a refused resolve writes nothing");
    // `failed` stays available.
    dfm_engine::resolve(&s, w, "run-1", false).unwrap();
    assert!(dfm_engine::recover(&s, w).unwrap().open.is_empty());
}

#[cfg(feature = "failpoints")]
#[test]
fn a_repair_record_that_cannot_be_written_keeps_the_cut_text_in_the_error() {
    use dfm_engine::Action;
    let h = Home::new();
    let (s, _) = init(&h);
    let out = h.0.join("out").to_str().unwrap().to_string();
    s.append_journal(&intent("op1", &out)).unwrap();
    drop(s);
    let j = state_dir(&h).join("journal.jsonl");
    let sound = fs::read(&j).unwrap();
    let mut torn = sound.clone();
    torn.extend_from_slice(b"{\"schema\":2,\"op_id\":\"half-written\\\"\x07");
    fs::write(&j, &torn).unwrap();

    let s = Store::open_write(
        sys(&h),
        &h.layout(),
        Fail::at("journal-before-write", Action::Error),
    )
    .unwrap();
    let e = s.repair_torn_journal().unwrap_err();
    assert_eq!(e.code, Code::IoFailed);
    assert!(e.mutated, "the journal was cut");
    assert_eq!(e.exit(), dfm_model::Exit::Failed);
    assert!(
        e.detail.contains("already cut off") && e.detail.ends_with("half-written\\\"\x07"),
        "{}",
        e.detail
    );
    assert_eq!(fs::read(&j).unwrap(), sound, "the cut is not undone");
    // The whole cut text survives, and `state check` reports the leftover file.
    let kept = state_dir(&h).join("journal.torn");
    assert_eq!(
        fs::read(&kept).unwrap(),
        b"{\"schema\":2,\"op_id\":\"half-written\\\"\x07"
    );
    assert!(e.detail.contains("state/journal.torn"), "{}", e.detail);
    assert!(
        s.load()
            .strays
            .iter()
            .any(|n| n.starts_with("journal.torn")),
        "{:?}",
        s.load().strays
    );
    // A later torn line with other text does not overwrite the kept text and does not cut. The
    // refusal wrote nothing, so a fresh store is not marked as mutated by it.
    drop(s);
    let mut other = sound.clone();
    other.extend_from_slice(b"{\"schema\":2,\"op_id\":\"other");
    fs::write(&j, &other).unwrap();
    let s = open(&h);
    let e = s.repair_torn_journal().unwrap_err();
    assert_eq!(e.code, Code::StorageInvalid);
    assert!(e.detail.contains("nothing was cut"), "{}", e.detail);
    assert!(!e.mutated && !s.mutated(), "nothing was written");
    assert_eq!(e.exit(), dfm_model::Exit::Blocked);
    assert_eq!(fs::read(&j).unwrap(), other);
    assert_eq!(
        fs::read(&kept).unwrap(),
        b"{\"schema\":2,\"op_id\":\"half-written\\\"\x07"
    );
}

#[cfg(feature = "failpoints")]
#[test]
fn a_cut_that_fails_can_be_repaired_by_the_next_run() {
    use dfm_engine::Action;
    let h = Home::new();
    let (s, _) = init(&h);
    s.append_journal(&intent("op1", h.0.join("out").to_str().unwrap()))
        .unwrap();
    drop(s);
    let j = state_dir(&h).join("journal.jsonl");
    let mut torn = fs::read(&j).unwrap();
    torn.extend_from_slice(b"{\"schema\":2,\"op_id\":\"half");
    fs::write(&j, &torn).unwrap();

    let s = Store::open_write(sys(&h), &h.layout(), Fail::at("repair-cut", Action::Error)).unwrap();
    let e = s.repair_torn_journal().unwrap_err();
    assert_eq!(e.code, Code::IoFailed);
    assert_eq!(fs::read(&j).unwrap(), torn, "nothing was cut");
    let kept = state_dir(&h).join("journal.torn");
    assert_eq!(fs::read(&kept).unwrap(), b"{\"schema\":2,\"op_id\":\"half");
    drop(s);

    // The leftover copy holds the same text: the next run resumes the cut and clears the copy.
    let s = open(&h);
    assert_eq!(s.repair_torn_journal().unwrap(), 25);
    assert!(!kept.exists());
    assert!(s.read_journal().unwrap().iter().any(|e| e.op == "repair"));
    assert!(s.load().strays.is_empty(), "{:?}", s.load().strays);
}

#[cfg(feature = "failpoints")]
#[test]
fn a_kept_copy_that_cannot_be_removed_does_not_fail_a_finished_repair() {
    use dfm_engine::Action;
    let h = Home::new();
    let (s, _) = init(&h);
    s.append_journal(&intent("op1", h.0.join("out").to_str().unwrap()))
        .unwrap();
    drop(s);
    let j = state_dir(&h).join("journal.jsonl");
    let mut torn = fs::read(&j).unwrap();
    torn.extend_from_slice(b"{\"schema\":2,\"op_id\":\"half");
    fs::write(&j, &torn).unwrap();

    let s = Store::open_write(
        sys(&h),
        &h.layout(),
        Fail::at("remove-after-unlink", Action::Error),
    )
    .unwrap();
    assert_eq!(s.repair_torn_journal().unwrap(), 25);
    assert!(s.mutated());
    assert!(s.read_journal().unwrap().iter().any(|e| e.op == "repair"));
}

#[test]
fn a_repaired_torn_journal_leaves_no_kept_copy_behind() {
    let h = Home::new();
    let (s, _) = init(&h);
    s.append_journal(&intent("op1", h.0.join("out").to_str().unwrap()))
        .unwrap();
    let j = state_dir(&h).join("journal.jsonl");
    let mut torn = fs::read(&j).unwrap();
    torn.extend_from_slice(b"{\"schema\":2,\"op_id\":\"half");
    fs::write(&j, &torn).unwrap();
    assert_eq!(s.repair_torn_journal().unwrap(), 25);
    assert!(!state_dir(&h).join("journal.torn").exists());
    assert!(s.load().strays.is_empty(), "{:?}", s.load().strays);
}

#[test]
fn an_unreadable_ledger_is_not_reported_as_holding_no_salted_hash() {
    let h = Home::new();
    let (s, _) = init(&h);
    let state = state_dir(&h);
    let salt = state.join("salt");
    // A bad salt over a good ledger: the advice may say a new salt is created.
    fs::write(&salt, b"short").unwrap();
    fs::set_permissions(&salt, fs::Permissions::from_mode(0o600)).unwrap();
    let e = s.salt().unwrap_err();
    assert_eq!(e.code, Code::StorageInvalid);
    assert!(e.detail.contains("records no salted hash"), "{}", e.detail);

    // The same salt over a ledger that cannot be read: the answer is "unknown".
    let ledger = state.join("ledger.json");
    fs::write(&ledger, b"{not json").unwrap();
    let e = s.salt().unwrap_err();
    assert!(!e.detail.contains("records no salted hash"), "{}", e.detail);
    assert!(
        e.detail.contains("cannot be read") && e.detail.contains("unknown"),
        "{}",
        e.detail
    );

    // A missing salt over that ledger is a finding too, beside the ledger finding.
    fs::remove_file(&salt).unwrap();
    let l = s.load();
    assert!(l.ledger.is_err());
    assert!(
        l.problems
            .iter()
            .any(|p| p.file == "salt" && p.detail.contains("unknown")),
        "{:?}",
        l.problems
    );
    // With a readable ledger and no salted hash, a missing salt is still not a finding.
    fs::write(
        &ledger,
        dfm_model::state::canonical(&Ledger::empty(Stamp::of(&binding("/p/profile.toml", "m5"))))
            .unwrap(),
    )
    .unwrap();
    assert!(s.load().problems.is_empty(), "{:?}", s.load().problems);
}

type LedgerEdit = fn(&mut Ledger);

fn handwritten_ledger(h: &Home, stamp: &Stamp, f: impl FnOnce(&mut Ledger)) {
    let mut l = ledger_with(stamp, h, "core.x", "a", 'a');
    f(&mut l);
    let p = state_dir(h).join("ledger.json");
    fs::write(&p, dfm_model::state::canonical(&l).unwrap()).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn every_malformed_ledger_shape_is_refused_on_read_and_load() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    let dup = |l: &mut Ledger| {
        let again = l.resources[0].clone();
        l.resources.push(again);
    };
    let cases: [(&str, LedgerEdit, Code); 7] = [
        (
            "binding digest that is not a SHA-256",
            |l| l.binding.binding_digest = "xyz".into(),
            Code::StateInvalid,
        ),
        (
            "malformed resource: empty name",
            |l| l.resources[0].resource = String::new(),
            Code::StateInvalid,
        ),
        (
            "malformed resource: empty adapter",
            |l| l.resources[0].adapter = String::new(),
            Code::StateInvalid,
        ),
        (
            "malformed resource: bad op id",
            |l| l.resources[0].op_id = "not an id".into(),
            Code::StateInvalid,
        ),
        ("duplicate resource", dup, Code::StateInvalid),
        (
            "non-normalized path",
            |l| {
                let o = &mut l.resources[0].owned_outputs[0];
                o.path = format!("{}/sub/../x", o.path.rsplit_once('/').unwrap().0);
            },
            Code::StateInvalid,
        ),
        (
            "newer schema",
            |l| l.schema = dfm_model::state::SCHEMA + 1,
            Code::StateNewer,
        ),
    ];
    for (what, f, want) in cases {
        handwritten_ledger(&h, &stamp, f);
        let e = s.read_ledger().unwrap_err();
        assert_eq!(e.code, want, "{what}");
        // The resource arm names itself, so a different failure cannot satisfy the case.
        assert_eq!(
            e.detail.contains("is malformed"),
            what.starts_with("malformed resource"),
            "{what}: {}",
            e.detail
        );
        assert_eq!(s.load().ledger.unwrap_err().code, want, "{what}");
    }
}

#[test]
fn a_store_cannot_be_rooted_at_home_or_use_home_as_its_lock_file() {
    let h = Home::new();
    let mut l = h.layout();
    l.state_root = h.0.clone();
    let before = tree(&h.0);
    let e = Store::open_read(sys(&h), &l, Fail::none()).unwrap_err();
    assert_eq!(e.code, Code::StorageInvalid);
    assert!(e.detail.contains("HOME itself"), "{}", e.detail);
    assert_eq!(tree(&h.0), before, "a reader creates nothing");
    // A writer creates the lock directory and the lock file before it looks for the root, as for
    // any layout, and nothing else: no state root and no state files.
    let e = Store::open_write(sys(&h), &l, Fail::none()).unwrap_err();
    assert_eq!(e.code, Code::StorageInvalid);
    assert!(e.detail.contains("HOME itself"), "{}", e.detail);
    let mut made = files_below(&h.0);
    made.sort();
    assert_eq!(
        made,
        [
            h.0.join(".local"),
            h.0.join(".local/state"),
            h.0.join(".local/state/dotfiles-manager.lock"),
        ]
    );

    // A lock file that is HOME itself is refused before anything is created.
    let h = Home::new();
    let before = tree(&h.0);
    let mut l = h.layout();
    l.lock_file = h.0.clone();
    let e = Store::open_write(sys(&h), &l, Fail::none()).unwrap_err();
    assert_eq!(e.code, Code::StorageInvalid);
    assert!(
        e.detail.contains("lock file is HOME itself"),
        "{}",
        e.detail
    );
    assert_eq!(tree(&h.0), before, "nothing was created");
    assert!(files_below(&h.0).is_empty());
}

/// Moves the state root aside and puts a new, empty, private directory at its name.
fn swap_state_root(h: &Home) -> PathBuf {
    let root = h.0.join(".local/state/dotfiles-manager");
    fs::rename(&root, h.0.join(".local/state/dotfiles-manager.aside")).unwrap();
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    root
}

#[test]
fn a_state_root_swapped_after_open_stops_init_and_every_write() {
    // Before init: the store holds the old root descriptor; the name now leads elsewhere.
    let h = Home::new();
    let mut s = open(&h);
    let stamp = Stamp::of(&binding("/p/profile.toml", "m5"));
    let new_root = swap_state_root(&h);
    let e = s.init(&stamp).unwrap_err();
    assert_eq!(e.code, Code::StorageInvalid);
    assert!(
        e.detail.contains("replaced or removed; init stops"),
        "{}",
        e.detail
    );
    assert!(
        files_below(&new_root).is_empty(),
        "nothing was built in the new root"
    );
    drop(s);

    // After init: every write path re-checks the root.
    let h = Home::new();
    let (s, stamp) = init(&h);
    let new_root = swap_state_root(&h);
    let e = s
        .write_ledger(&ledger_with(&stamp, &h, "core.x", "a", 'a'))
        .unwrap_err();
    assert_eq!(e.code, Code::StorageInvalid);
    assert!(e.detail.contains("state root was replaced"), "{}", e.detail);
    assert_eq!(
        code(s.append_journal(&intent("op1", h.0.join("o").to_str().unwrap()))),
        Code::StorageInvalid
    );
    assert!(
        files_below(&new_root).is_empty(),
        "no write reached the new root"
    );
}

#[cfg(feature = "failpoints")]
#[test]
fn a_staging_directory_replaced_while_init_waits_is_not_renamed_into_place() {
    use dfm_engine::Action;
    let h = Home::new();
    let gate = h.0.join("gate");
    let stamp = Stamp::of(&binding("/p/profile.toml", "m5"));
    let root = h.0.join(".local/state/dotfiles-manager");
    let result = std::thread::scope(|sc| {
        let task = sc.spawn(|| {
            let mut s = Store::open_write(
                sys(&h),
                &h.layout(),
                Fail::at("init-before-rename", Action::Wait(gate.clone())),
            )
            .unwrap();
            s.init(&stamp)
        });
        let reached = gate.with_extension("reached");
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !reached.exists() {
            assert!(
                std::time::Instant::now() < end,
                "init never reached the rename"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Swap the staging directory for another one of the same name.
        fs::rename(root.join("state.next"), root.join("elsewhere")).unwrap();
        fs::create_dir(root.join("state.next")).unwrap();
        fs::set_permissions(root.join("state.next"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&gate, "").unwrap();
        task.join().unwrap()
    });
    let e = result.unwrap_err();
    assert_eq!(e.code, Code::StorageInvalid);
    assert!(
        e.detail.contains("staging directory was replaced"),
        "{}",
        e.detail
    );
    assert!(
        !root.join("state").exists(),
        "the impostor was not renamed to state"
    );
}

#[test]
fn a_snapshot_that_already_exists_is_never_overwritten() {
    let h = Home::new();
    let (s, _) = init(&h);
    s.write_snapshot("run-1", "core-x", b"old", Class::Normal)
        .unwrap();
    let e = s
        .write_snapshot("run-1", "core-x", b"new", Class::Normal)
        .unwrap_err();
    assert_eq!(e.code, Code::StorageInvalid);
    assert!(e.detail.contains("already exists"), "{}", e.detail);
    assert_eq!(
        fs::read(state_dir(&h).join("snapshots/run-1/core-x")).unwrap(),
        b"old"
    );
}

#[test]
fn a_claim_that_is_a_hard_link_of_a_manager_file_or_reaches_state_through_a_link_is_refused() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    let home = h.0.to_str().unwrap().to_string();
    let lock = h.0.join(".local/state/dotfiles-manager.lock");
    // A second name for the lock file has the lock file's identity, whatever its spelling.
    fs::hard_link(&lock, h.0.join("lockcopy")).unwrap();
    // A link to `state/` has no reserved identity of its own (only the state root is a
    // reserved directory), so the text check on the resolved path refuses it.
    symlink(state_dir(&h), h.0.join("viastate")).unwrap();
    for bad in [
        format!("{home}/lockcopy"),
        format!("{home}/viastate/ledger.json"),
    ] {
        let mut l = ledger_with(&stamp, &h, "core.x", "a", 'a');
        l.resources[0].owned_outputs[0].path = bad.clone();
        assert_eq!(code(s.write_ledger(&l)), Code::StateInvalid, "{bad}");
        assert_eq!(
            code(s.append_journal(&intent("op1", &bad))),
            Code::StateInvalid,
            "{bad}"
        );
    }
    assert!(s.read_ledger().unwrap().resources.is_empty());
}

#[test]
fn an_empty_state_directory_is_replaced_by_init_for_bind_and_refused_for_other_writers() {
    let h = Home::new();
    let (s, _) = init(&h);
    drop(s);
    let state = state_dir(&h);
    fs::remove_dir_all(&state).unwrap();
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

    // Apply, resolve and recover open without `create_root`: an empty `state/` is damage.
    let before = tree(&h.0);
    let e = Store::open_write_with(sys(&h), &h.layout(), Fail::none(), false).unwrap_err();
    assert_eq!(e.code, Code::StorageInvalid, "{e}");
    assert_eq!(tree(&h.0), before, "the refusal changed nothing");

    // Bind opens with `create_root` and runs `init`, which allows an empty directory.
    let mut s = open(&h);
    let stamp = Stamp::of(&binding("/p/profile.toml", "m5"));
    s.init(&stamp).unwrap();
    assert!(s.load().problems.is_empty(), "{:?}", s.load().problems);
    assert!(state.join("receipts").is_dir() && state.join("ledger.json").is_file());
}

#[test]
fn one_output_under_an_unsafe_link_does_not_hide_a_recorded_salted_hash() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    let state = state_dir(&h);
    let elsewhere = Home::new();
    symlink(&elsewhere.0, h.0.join("escape")).unwrap();
    let mut l = ledger_with(&stamp, &h, "claude.settings", "settings.json", 'a');
    l.resources[0].class = Class::Sensitive;
    let o = &mut l.resources[0].owned_outputs[0];
    o.fingerprint = None;
    o.coowned = Some(dfm_model::state::CoOwned {
        managed_hash: "b".repeat(64),
        entries: vec![],
        appended: vec![],
        leaves: BTreeMap::new(),
    });
    l.record(LedgerResource {
        resource: "core.y".into(),
        adapter: "fs-link/v1".into(),
        class: Class::Normal,
        op_id: "op2".into(),
        owned_outputs: vec![OwnedOutput {
            path: h.0.join("escape/y").to_str().unwrap().into(),
            mode: 0o777,
            fingerprint: Some("c".repeat(64)),
            coowned: None,
        }],
    })
    .unwrap();
    let ledger = state.join("ledger.json");
    fs::write(&ledger, dfm_model::state::canonical(&l).unwrap()).unwrap();
    fs::set_permissions(&ledger, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(
        s.read_ledger().is_err(),
        "the strict read refuses the unsafe output"
    );
    let salt = state.join("salt");
    fs::write(&salt, b"short").unwrap();
    fs::set_permissions(&salt, fs::Permissions::from_mode(0o600)).unwrap();
    let e = s.salt().unwrap_err();
    assert!(e.detail.contains("records a salted hash"), "{}", e.detail);
    assert!(!e.detail.contains("unknown"), "{}", e.detail);
    fs::remove_file(&salt).unwrap();
    assert!(
        s.load()
            .problems
            .iter()
            .any(|p| p.file == "salt" && !p.detail.contains("unknown")),
        "a missing salt over a recorded hash is a definite finding: {:?}",
        s.load().problems
    );
}

fn plain_trial(stamp: &Stamp, id: &str) -> dfm_model::state::TrialRecord {
    dfm_model::state::TrialRecord {
        schema: dfm_model::state::SCHEMA,
        binding: stamp.clone(),
        trial_id: id.into(),
        tool: "atuin".into(),
        created_unix_ns: 1,
        baseline: dfm_model::state::Baseline {
            data: vec![],
            tool_preexisting: false,
            paths: vec![],
            owners: vec![],
        },
        owned_outputs: vec![],
        package: None,
        unknown: vec![],
        adopted: None,
        script: None,
    }
}

#[test]
fn a_script_record_without_data_keeps_its_schema_when_adopted() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    let mut t = plain_trial(&stamp, "t1");
    t.schema = dfm_model::state::TRIAL_SCHEMA_FENCE;
    t.script = Some(dfm_model::state::TrialScript {
        url: "https://boat.dev/install".into(),
        effective_url: "https://boat.dev/install".into(),
        sha256: "c".repeat(64),
        bytes: 1,
        shell: "sh".into(),
        args: vec![],
        env_from: Vec::new(),
        env: vec![],
        tty: false,
        before: vec![],
        exit: None,
        window: None,
        binary: None,
        fence: Some(dfm_model::state::InodeFence { dev: 1, ino: 2 }),
    });
    assert!(s.create_trial(&t).unwrap());
    s.mark_trial_adopted(
        "t1",
        dfm_model::state::TrialAdopted {
            op_id: "adopt-1-2".into(),
            module: "shell".into(),
            at_unix_ns: 9,
        },
    )
    .unwrap();
    let loaded = s.load();
    let (_, t) = loaded.trials.iter().find(|(n, _)| n == "t1.json").unwrap();
    let t = t.as_ref().unwrap();
    assert!(!t.is_active());
    assert_eq!(t.schema, dfm_model::state::TRIAL_SCHEMA_FENCE);
}

#[test]
fn marking_a_trial_adopted_replaces_only_that_record() {
    let h = Home::new();
    let (s, stamp) = init(&h);
    assert!(s.create_trial(&plain_trial(&stamp, "t1")).unwrap());
    assert!(s.create_trial(&plain_trial(&stamp, "t2")).unwrap());
    let dir = state_dir(&h).join("trials");
    let other = fs::read(dir.join("t2.json")).unwrap();
    let adopted = || dfm_model::state::TrialAdopted {
        op_id: "adopt-1-2".into(),
        module: "shell".into(),
        at_unix_ns: 9,
    };

    s.mark_trial_adopted("t1", adopted()).unwrap();
    let loaded = s.load();
    let state_of = |id: &str| {
        let (_, t) = loaded
            .trials
            .iter()
            .find(|(n, _)| *n == format!("{id}.json"))
            .unwrap();
        t.as_ref().unwrap().clone()
    };
    assert_eq!(state_of("t1").adopted, Some(adopted()));
    assert_eq!(
        state_of("t1").schema,
        dfm_model::state::TRIAL_SCHEMA_ADOPTED
    );
    assert!(state_of("t2").is_active());
    assert_eq!(fs::read(dir.join("t2.json")).unwrap(), other);
    assert_eq!(
        fs::metadata(dir.join("t1.json")).unwrap().mode() & 0o777,
        0o600
    );

    let before = fs::read(dir.join("t1.json")).unwrap();
    let again = dfm_model::state::TrialAdopted {
        module: "other".into(),
        ..adopted()
    };
    assert_eq!(code(s.mark_trial_adopted("t1", again)), Code::Conflict);
    assert_eq!(fs::read(dir.join("t1.json")).unwrap(), before);
    assert_eq!(
        code(s.mark_trial_adopted("nope", adopted())),
        Code::StateInvalid
    );
    assert_eq!(
        code(s.mark_trial_adopted("../t2", adopted())),
        Code::StateInvalid
    );
    assert_eq!(fs::read(dir.join("t2.json")).unwrap(), other);
}
