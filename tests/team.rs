//! The team store end to end, with a shared-directory backend standing in
//! for the bucket: two people with their own configs and indexes share one
//! store.

#![allow(clippy::unwrap_used)]

mod common;

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use common::{Fixture, fixture, write};
use kvault::config::{TeamBackendKind, TeamConfig};
use predicates::prelude::*;

struct Person {
    fx: Fixture,
    config: PathBuf,
}

/// A person whose `[team]` is the directory `store`.
fn person(store: &Path) -> Person {
    let mut fx = fixture();
    fx.config.team = Some(TeamConfig {
        backend: TeamBackendKind::Dir,
        path: Some(store.to_string_lossy().into_owned()),
        mirror: Some(fx.base.join("team").to_string_lossy().into_owned()),
        ..TeamConfig::default()
    });
    let config = fx.base.join("config.toml");
    std::fs::write(&config, fx.config.to_toml().unwrap()).unwrap();
    let p = Person { fx, config };
    p.kvault().args(["index", "-q"]).assert().success();
    p
}

impl Person {
    fn kvault(&self) -> Command {
        let mut cmd = Command::cargo_bin("kvault").unwrap();
        cmd.env("KVAULT_CONFIG", &self.config);
        cmd.env("KVAULT_DB", self.fx.base.join("index.db"));
        cmd.env("GIT_CONFIG_GLOBAL", self.fx.base.join("gitconfig"));
        cmd.env("USER", "ann");
        cmd
    }

    fn note(&self, rel: &str) -> String {
        self.fx.base.join(rel).to_string_lossy().into_owned()
    }
}

#[test]
fn a_shared_note_reaches_a_teammate_and_can_be_unshared() {
    let shared = tempfile::tempdir().unwrap();
    let ann = person(shared.path());
    let bob = person(shared.path());

    ann.kvault()
        .args(["team", "share", &ann.note("proj-a/notes/sub/arch.md")])
        .assert()
        .success()
        .stdout(predicate::str::contains("shared  proj-a/arch.md (add)"));
    let uploaded = std::fs::read_to_string(shared.path().join("proj-a/arch.md")).unwrap();
    assert!(uploaded.contains("author: \"ann\""), "{uploaded}");
    assert!(
        uploaded.contains("source_project: \"proj-a\""),
        "{uploaded}"
    );

    bob.kvault()
        .args(["team", "sync"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1 fetched"));
    bob.kvault()
        .args(["list", "--kind", "team"])
        .assert()
        .success()
        .stdout(predicate::str::contains("arch.md"));

    // Ann shares it again from her (unchanged) copy: a replace of what she holds.
    ann.kvault()
        .args(["team", "share", &ann.note("proj-a/notes/sub/arch.md")])
        .assert()
        .success()
        .stdout(predicate::str::contains("(replace)"));

    // Bob's mirror is now stale, so his unshare is refused until he syncs.
    bob.kvault()
        .args(["team", "unshare", "proj-a/arch.md"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("kvault team sync"));
    bob.kvault().args(["team", "sync", "-q"]).assert().success();
    bob.kvault()
        .args(["team", "unshare", "proj-a/arch.md"])
        .assert()
        .success();
    assert!(!shared.path().join("proj-a/arch.md").exists());

    ann.kvault()
        .args(["team", "sync"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1 removed"));
}

#[test]
fn two_people_cannot_both_create_one_key() {
    let shared = tempfile::tempdir().unwrap();
    let ann = person(shared.path());
    let bob = person(shared.path());
    for p in [&ann, &bob] {
        write(
            &p.fx.base.join("proj-a/notes/deploy.md"),
            "# Deploy\n\nBlue-green with a ten minute bake before cutover.\n",
        );
        p.kvault().args(["index", "-q"]).assert().success();
    }
    ann.kvault()
        .args(["team", "share", &ann.note("proj-a/notes/deploy.md")])
        .assert()
        .success();
    bob.kvault()
        .args(["team", "share", &bob.note("proj-a/notes/deploy.md")])
        .assert()
        .failure()
        .stderr(predicate::str::contains("changed in the team store"));
}

#[test]
fn a_different_note_with_the_same_file_name_is_not_replaced() {
    let shared = tempfile::tempdir().unwrap();
    let ann = person(shared.path());
    let bob = person(shared.path());
    write(
        &ann.fx.base.join("proj-a/notes/2025/plan.md"),
        "# Ann's plan\n\nMove the queue to the new cluster.\n",
    );
    ann.kvault().args(["index", "-q"]).assert().success();
    ann.kvault()
        .args(["team", "share", &ann.note("proj-a/notes/2025/plan.md")])
        .assert()
        .success();
    bob.kvault().args(["team", "sync", "-q"]).assert().success();
    // Bob's own proj-a/notes/plan.md maps to the same key, proj-a/plan.md.
    bob.kvault()
        .args(["team", "share", &bob.note("proj-a/notes/plan.md")])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "is a different note (proj-a/2025/plan.md",
        ));
    let stored = std::fs::read_to_string(shared.path().join("proj-a/plan.md")).unwrap();
    assert!(stored.contains("Ann's plan"));
}

#[test]
fn a_teammates_project_name_does_not_claim_a_local_directory() {
    let shared = tempfile::tempdir().unwrap();
    let ann = person(shared.path());
    let bob = person(shared.path());
    // Ann shares under project `src`, which is also a directory in Bob's proj-a.
    ann.kvault()
        .args([
            "team",
            "share",
            "--project",
            "src",
            &ann.note("proj-a/notes/readme.md"),
        ])
        .assert()
        .success();
    bob.kvault().args(["team", "sync", "-q"]).assert().success();
    let cwd = bob.fx.base.join("proj-a/src");
    std::fs::create_dir_all(&cwd).unwrap();
    bob.kvault()
        .args(["brief", "--cwd", cwd.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("# kvault: proj-a "));
}

#[test]
fn propose_uploads_nothing_and_secrets_are_refused() {
    let shared = tempfile::tempdir().unwrap();
    let ann = person(shared.path());
    ann.kvault()
        .args([
            "team",
            "share",
            "--global",
            "--propose",
            &ann.note("proj-a/notes/readme.md"),
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Proposed: add team note _global/readme.md",
        ))
        .stdout(predicate::str::contains(
            "Run `kvault team share --global /",
        ))
        .stdout(predicate::str::contains("Short note in project a."));
    assert!(std::fs::read_dir(shared.path()).unwrap().next().is_none());

    write(
        &ann.fx.base.join("proj-a/notes/creds.md"),
        "# Creds\n\nkey AKIAABCDEFGHIJKLMNOP\n",
    );
    ann.kvault().args(["index", "-q"]).assert().success();
    ann.kvault()
        .args(["team", "share", &ann.note("proj-a/notes/creds.md")])
        .assert()
        .failure()
        .stderr(predicate::str::contains("line 3: AWS access key id"));
}

#[test]
fn session_start_syncs_in_the_background_once_per_window() {
    let shared = tempfile::tempdir().unwrap();
    let ann = person(shared.path());
    let bob = person(shared.path());
    ann.kvault()
        .args(["team", "share", &ann.note("proj-a/notes/sub/arch.md")])
        .assert()
        .success();

    let start = || {
        bob.kvault()
            .env("KVAULT_LOG", bob.fx.base.join("hooks.log"))
            .env("KVAULT_NO_UPDATE_CHECK", "1")
            .args(["hook", "session-start"])
            .write_stdin(
                serde_json::json!({"session_id": "s1", "cwd": bob.fx.base.join("proj-a"), "source": "startup"})
                    .to_string(),
            )
            .assert()
            .success();
    };
    start();
    // Wait for the detached sync to finish its work, index included, so it
    // is not still writing when the test goes on or its tempdir goes.
    let indexed = || {
        let out = bob
            .kvault()
            .args(["list", "--kind", "team"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains("arch.md")
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !indexed() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(
        indexed(),
        "the background sync never fetched and indexed the note"
    );
    std::thread::sleep(std::time::Duration::from_millis(300));

    // Within the window a second session does not sync again.
    ann.kvault()
        .args([
            "team",
            "share",
            "--global",
            &ann.note("proj-a/notes/readme.md"),
        ])
        .assert()
        .success();
    start();
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(!bob.fx.base.join("team/_global/readme.md").exists());
}

#[test]
fn the_sharer_sees_one_hit_until_the_source_changes() {
    let shared = tempfile::tempdir().unwrap();
    let ann = person(shared.path());
    let bob = person(shared.path());
    ann.kvault()
        .args(["team", "share", &ann.note("proj-a/notes/sub/arch.md")])
        .assert()
        .success();
    bob.kvault().args(["team", "sync", "-q"]).assert().success();

    let hits = |p: &Person| {
        let out = p
            .kvault()
            .args(["search", "sqlite single writer WAL", "--format", "json"])
            .output()
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
        v["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["root_kind"].as_str().unwrap().to_owned())
            .filter(|k| k == "notes" || k == "team")
            .collect::<Vec<_>>()
    };
    assert_eq!(
        hits(&ann),
        vec!["notes"],
        "the team copy duplicates the source"
    );
    // Bob indexes the same fixture, so he also has the source: one hit too.
    assert_eq!(hits(&bob), vec!["notes"]);

    // Ann edits her source: the shared version is now different, so both show.
    write(
        &ann.fx.base.join("proj-a/notes/sub/arch.md"),
        "---\ntitle: Architecture\n---\n# Architecture\n\nThe storage layer is sqlite with a \
         single writer and WAL mode, now with a read replica.\n",
    );
    ann.kvault().args(["index", "-q"]).assert().success();
    let mut kinds = hits(&ann);
    kinds.sort();
    assert_eq!(kinds, vec!["notes", "team"]);
}

#[test]
fn a_field_only_the_team_copy_has_still_finds_it() {
    // The copy is stamped with `author`; the source is not. Filtering on
    // `author` drops the source, and the copy must then survive as the one
    // match rather than be dropped as its duplicate.
    let shared = tempfile::tempdir().unwrap();
    let ann = person(shared.path());
    ann.kvault()
        .args(["team", "share", &ann.note("proj-a/notes/sub/arch.md")])
        .assert()
        .success();
    ann.kvault()
        .args(["search", "sqlite single writer WAL", "--where", "author"])
        .args(["--format", "paths"])
        .assert()
        .success()
        .stdout(predicate::str::contains("arch.md"));
}

#[test]
fn a_teammates_question_shows_once_until_a_shared_answer_closes_it() {
    let shared = tempfile::tempdir().unwrap();
    let ann = person(shared.path());
    let bob = person(shared.path());
    write(
        &ann.fx.base.join("proj-a/notes/2026-12-12-loyalty.md"),
        "---\nkind: question\nfor: nic\n---\n\nStore-level redemptions?\n",
    );
    ann.kvault().args(["index", "-q"]).assert().success();
    ann.kvault()
        .args([
            "team",
            "share",
            &ann.note("proj-a/notes/2026-12-12-loyalty.md"),
        ])
        .assert()
        .success();
    bob.kvault().args(["team", "sync", "-q"]).assert().success();
    let brief = |p: &Person| {
        let out = p
            .kvault()
            .args(["brief", "--cwd", p.note("proj-a").as_str()])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    // Ann's own note and her team copy are one question, even once she
    // edits hers without sharing it again.
    assert!(brief(&ann).contains("Open questions: 1 for nic."));
    write(
        &ann.fx.base.join("proj-a/notes/2026-12-12-loyalty.md"),
        "---\nkind: question\nfor: nic\n---\n\nStore-level redemptions? Or chain totals?\n",
    );
    ann.kvault().args(["index", "-q"]).assert().success();
    assert!(brief(&ann).contains("Open questions: 1 for nic."));
    assert!(brief(&bob).contains("Open questions: 1 for nic."));

    write(
        &bob.fx
            .base
            .join("proj-a/notes/2026-12-16-loyalty-answer.md"),
        "---\nkind: answer\nanswers: proj-a/2026-12-12-loyalty.md\n---\n\nStore-level, nightly.\n",
    );
    bob.kvault().args(["index", "-q"]).assert().success();
    bob.kvault()
        .args([
            "team",
            "share",
            &bob.note("proj-a/notes/2026-12-16-loyalty-answer.md"),
        ])
        .assert()
        .success();
    ann.kvault().args(["team", "sync", "-q"]).assert().success();
    for p in [&ann, &bob] {
        let text = brief(p);
        assert!(text.starts_with("# kvault: proj-a "), "{text}");
        assert!(!text.contains("Open questions"), "{text}");
    }
}

#[test]
fn a_teammates_note_with_bad_frontmatter_is_not_reported_from_the_mirror() {
    let shared = tempfile::tempdir().unwrap();
    let bob = person(shared.path());
    write(
        &shared.path().join("proj-a/bad.md"),
        "---\ndescription: Step 2): next\n---\nbody\n",
    );
    bob.kvault()
        .args(["team", "sync"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1 fetched"));
    bob.kvault()
        .args(["list", "--kind", "team"])
        .assert()
        .success()
        .stdout(predicate::str::contains("bad.md"));
    bob.kvault()
        .args(["index"])
        .assert()
        .success()
        .stdout(predicate::str::contains("frontmatter").not())
        .stderr(predicate::str::contains("bad.md").not());
    bob.kvault()
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::contains("frontmatter").not());
}

#[test]
fn shared_synonym_groups_expand_a_teammates_searches() {
    let shared = tempfile::tempdir().unwrap();
    let ann = person(shared.path());
    let bob = person(shared.path());
    write(
        &ann.fx.base.join("proj-a/notes/words.md"),
        "---\nkind: synonyms\n---\n- autoscaler, elastic scaling\n",
    );
    ann.kvault().args(["index", "-q"]).assert().success();
    ann.kvault()
        .args([
            "team",
            "share",
            "--global",
            &ann.note("proj-a/notes/words.md"),
        ])
        .assert()
        .success();
    bob.kvault().args(["team", "sync", "-q"]).assert().success();
    bob.kvault()
        .args(["synonyms"])
        .assert()
        .success()
        .stdout(predicate::str::contains("_global/words.md"))
        .stdout(predicate::str::contains("autoscaler, elastic scaling"));
    // Bob's notes never say "elastic scaling"; the shared group finds the
    // autoscaler note.
    bob.kvault()
        .args(["search", "elastic scaling"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "(a synonym of \"elastic scaling\")",
        ))
        .stdout(predicate::str::contains("other.md"));
}
