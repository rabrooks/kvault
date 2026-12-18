//! Synonym groups and `aliases:`: a note is found by the other names people
//! give it, and by the words a team wrote down as meaning the same thing.

#![allow(clippy::unwrap_used)]

mod common;

use std::collections::HashSet;

use assert_cmd::Command;
use common::{Fixture, fixture, write};
use kvault::context::Loaded;
use kvault::index::{self, IndexOptions};
use kvault::prompt::{self, Session};
use kvault::search::{self, Hit, Query, SearchOptions};
use kvault::synonyms::Synonyms;
use predicates::prelude::*;

fn opts() -> SearchOptions {
    SearchOptions {
        limit: 10,
        ..SearchOptions::default()
    }
}

fn paths(hits: &[Hit]) -> Vec<String> {
    hits.iter()
        .map(|h| {
            std::path::Path::new(&h.chunk.doc.rel_path)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

fn reindex(fx: &mut Fixture) {
    index::run(&fx.config, &mut fx.store, &IndexOptions::default()).unwrap();
}

const PAD: &str = "with enough other words around it that the section stands as \
                   its own chunk of content and reads like an ordinary note.";

/// The fixture plus one timesheet note, two timecard notes (the notes
/// mostly say "timecard") and a synonyms note saying the two are the same
/// thing.
fn with_synonyms() -> Fixture {
    let mut fx = fixture();
    write(
        &fx.base.join("proj-b/notes/overtime.md"),
        &format!(
            "# Overtime

Overtime shows on the weekly timecard {PAD}\n"
        ),
    );
    write(
        &fx.base.join("proj-a/notes/timesheets.md"),
        &format!("# Timesheets\n\nApprove each timesheet by Friday {PAD}\n"),
    );
    write(
        &fx.base.join("proj-b/notes/timecards.md"),
        &format!("# Payroll\n\nThe timecard must be approved by Friday {PAD}\n"),
    );
    write(
        &fx.base.join("proj-a/notes/synonyms.md"),
        "---\nkind: synonyms\n---\n# Synonyms\n\nWords we use for the same thing.\n\n\
         - timesheet, timecard, time card\n\
         - object storage, s3\n",
    );
    reindex(&mut fx);
    fx
}

#[test]
fn a_synonym_finds_the_note_and_the_exact_word_ranks_first() {
    let fx = with_synonyms();
    let r = search::run(&fx.store, &Query::parse("timesheet approval"), &opts()).unwrap();
    let found = paths(&r.hits);
    assert_eq!(found.first().map(String::as_str), Some("timesheets.md"));
    assert!(found.contains(&"timecards.md".to_owned()), "{found:?}");
    let other = r
        .hits
        .iter()
        .find(|h| h.chunk.doc.rel_path.ends_with("timecards.md"))
        .unwrap();
    assert!(
        other.explain.streams.iter().any(|s| s.stream == "synonym"),
        "{:?}",
        other.explain
    );
    assert_eq!(r.synonyms().len(), 1);
    assert_eq!(r.synonyms()[0].synonyms, vec!["timecard", "time card"]);
    // By stem.
    let r = search::run(&fx.store, &Query::parse("timesheets"), &opts()).unwrap();
    assert_eq!(r.synonyms().len(), 1);
    assert!(paths(&r.hits).contains(&"timecards.md".to_owned()));
}

#[test]
fn a_word_the_notes_mostly_use_is_not_expanded() {
    let fx = with_synonyms();
    // Two notes say "timecard", one says "timesheet": searching for the
    // common word finds what there is to find without its synonyms.
    let r = search::run(&fx.store, &Query::parse("timecard"), &opts()).unwrap();
    assert!(r.synonyms().is_empty(), "{:?}", r.synonyms());
    assert!(!paths(&r.hits).contains(&"timesheets.md".to_owned()));
}

#[test]
fn quoted_words_are_not_expanded() {
    let fx = with_synonyms();
    let r = search::run(&fx.store, &Query::parse("\"timesheet\""), &opts()).unwrap();
    assert!(r.synonyms().is_empty());
    assert!(!paths(&r.hits).contains(&"timecards.md".to_owned()));
}

#[test]
fn a_word_with_synonyms_is_not_taken_for_a_typo() {
    let mut fx = fixture();
    write(
        &fx.base.join("proj-a/notes/storage.md"),
        &format!("# Buckets\n\nThe S3 bucket keeps the backups {PAD}\n"),
    );
    // `bucketz` is in no note and one edit from `bucket`, so it would be
    // corrected; as a synonym member it is searched as typed, with `s3`.
    write(
        &fx.base.join("proj-a/notes/synonyms.md"),
        "---\nkind: synonyms\n---\n- bucketz, s3\n",
    );
    reindex(&mut fx);
    let r = search::run(&fx.store, &Query::parse("bucketz"), &opts()).unwrap();
    assert!(r.corrections.is_empty(), "{:?}", r.corrections);
    assert_eq!(paths(&r.hits), vec!["storage.md"]);
}

#[test]
fn coverage_counts_a_synonym_as_the_word() {
    let fx = with_synonyms();
    let r = search::run(&fx.store, &Query::parse("timesheet friday"), &opts()).unwrap();
    let ids: Vec<i64> = r.hits.iter().map(|h| h.chunk.chunk_id).collect();
    let shares = search::coverage(&fx.store, &r.searched, &ids)
        .unwrap()
        .unwrap();
    let at = r
        .hits
        .iter()
        .position(|h| h.chunk.doc.rel_path.ends_with("timecards.md"))
        .unwrap();
    assert!((shares[at] - 1.0).abs() < 1e-9, "{shares:?}");
}

#[test]
fn a_multi_word_member_expands_as_a_phrase() {
    let mut fx = with_synonyms();
    write(
        &fx.base.join("proj-b/notes/buckets.md"),
        &format!("# Buckets\n\nKeep the backups in S3 {PAD}\n"),
    );
    reindex(&mut fx);
    let r = search::run(&fx.store, &Query::parse("object storage backups"), &opts()).unwrap();
    assert_eq!(r.synonyms()[0].typed, "object storage");
    let hit = r
        .hits
        .iter()
        .find(|h| h.chunk.doc.rel_path.ends_with("buckets.md"))
        .unwrap();
    assert!(
        hit.explain.streams.iter().any(|s| s.stream == "synonym"),
        "{:?}",
        hit.explain
    );
}

#[test]
fn a_synonyms_note_is_left_out_of_search_and_its_words_out_of_the_index() {
    let mut fx = with_synonyms();
    write(
        &fx.base.join("proj-a/notes/hpa.md"),
        "---\nkind: synonyms\n---\n- hpa, autoscaler\n",
    );
    reindex(&mut fx);
    let r = search::run(&fx.store, &Query::parse("timesheet"), &opts()).unwrap();
    assert!(!paths(&r.hits).contains(&"synonyms.md".to_owned()));
    // Its title still finds it when asked for by kind.
    let r = search::run(
        &fx.store,
        &Query::parse("synonyms"),
        &SearchOptions {
            kind: Some("synonyms".into()),
            ..opts()
        },
    )
    .unwrap();
    assert_eq!(paths(&r.hits), vec!["synonyms.md"]);
    // `hpa` is written only in a synonyms note: no word of the index, so
    // the prompt hook counts it by the notes holding "autoscaler", and typo
    // correction never offers a word only that note holds.
    assert_eq!(
        search::chunks_containing(&fx.store, "hpa")
            .unwrap()
            .map(|c| c.0),
        Some(0)
    );
    let terms = kvault::prompt::terms(
        &fx.store,
        &["hpa".to_owned(), "pods".to_owned(), "services".to_owned()],
        &mut kvault::fuzzy::Corrector::new(&fx.store),
        &Synonyms::load(&fx.store).unwrap(),
    )
    .unwrap();
    assert!(terms.words.contains(&"hpa".to_owned()), "{terms:?}");
}

#[test]
fn an_alias_in_the_links_own_root_beats_a_title_elsewhere() {
    let mut fx = fixture();
    write(
        &fx.base.join("proj-a/notes/deploy.md"),
        "---\naliases: [Deploy Guide]\n---\n# Shipping\n\nSteps.\n",
    );
    write(
        &fx.base.join("proj-b/notes/guide.md"),
        "# Deploy Guide\n\nOther project's steps.\n",
    );
    write(
        &fx.base.join("proj-a/notes/links.md"),
        "# Links\n\nSee [[Deploy Guide]].\n",
    );
    reindex(&mut fx);
    let target: String = fx
        .store
        .conn()
        .query_row(
            "SELECT t.rel_path FROM links l JOIN docs d ON d.id = l.from_doc_id
             JOIN docs t ON t.id = l.to_doc_id WHERE d.rel_path = 'links.md'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(target, "deploy.md");
}

#[test]
fn each_synonyms_note_is_listed_with_its_own_groups() {
    let mut fx = with_synonyms();
    write(
        &fx.base.join("proj-b/notes/synonyms.md"),
        "---\nkind: synonyms\n---\n- k8s, kubernetes\n",
    );
    reindex(&mut fx);
    let listed = kvault::synonyms::list(&fx.store).unwrap();
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert!(listed.iter().all(|l| l.groups.iter().all(|g| g.len() <= 3)));
}

#[test]
fn groups_load_from_every_synonyms_note_once() {
    let mut fx = with_synonyms();
    // The same group again elsewhere (a team copy, say) and a new one.
    write(
        &fx.base.join("proj-b/notes/words.md"),
        "---\nkind: synonyms\n---\n- Timecard, timesheet, time card\n- k8s, kubernetes\n\
         - not a group\n\n```\n- code, block\n```\n",
    );
    reindex(&mut fx);
    let groups = Synonyms::load(&fx.store).unwrap().groups();
    assert_eq!(groups.len(), 3, "{groups:?}");
    let listed = kvault::synonyms::list(&fx.store).unwrap();
    assert_eq!(listed.len(), 2);
    // Removing a note removes its groups.
    std::fs::remove_file(fx.base.join("proj-b/notes/words.md")).unwrap();
    reindex(&mut fx);
    assert_eq!(Synonyms::load(&fx.store).unwrap().groups().len(), 2);
}

#[test]
fn an_alias_finds_the_note_and_resolves_links() {
    let mut fx = fixture();
    write(
        &fx.base.join("proj-a/notes/budget.md"),
        &format!(
            "---\naliases: [gpu-fleet, rental budget]\n---\n# Monthly spend\n\nKeep it low {PAD}\n"
        ),
    );
    write(
        &fx.base.join("proj-a/notes/uses.md"),
        "# Uses\n\nSee [[rental budget]] before renting.\n",
    );
    reindex(&mut fx);
    let r = search::run(&fx.store, &Query::parse("rental budget"), &opts()).unwrap();
    let top = &r.hits[0];
    assert!(top.chunk.doc.rel_path.ends_with("budget.md"));
    assert!(
        top.explain.streams.iter().any(|s| s.stream == "title"),
        "{:?}",
        top.explain
    );
    let r = search::run(&fx.store, &Query::parse("gpu-fleet"), &opts()).unwrap();
    assert_eq!(paths(&r.hits), vec!["budget.md"]);
    let resolved: Option<i64> = fx
        .store
        .conn()
        .query_row(
            "SELECT l.to_doc_id FROM links l JOIN docs d ON d.id = l.from_doc_id
             WHERE d.rel_path = 'uses.md'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let budget: i64 = fx
        .store
        .conn()
        .query_row(
            "SELECT id FROM docs WHERE rel_path = 'budget.md'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(resolved, Some(budget));
}

#[test]
fn a_single_alias_string_is_accepted() {
    let mut fx = fixture();
    write(
        &fx.base.join("proj-a/notes/one.md"),
        "---\naliases: northwind\n---\n# One\n\nShort.\n",
    );
    reindex(&mut fx);
    let r = search::run(&fx.store, &Query::parse("northwind"), &opts()).unwrap();
    assert_eq!(paths(&r.hits), vec!["one.md"]);
}

#[test]
fn the_prompt_hook_counts_a_word_known_only_by_its_synonym() {
    let fx = with_synonyms();
    let briefed = HashSet::new();
    let loaded = Loaded::default();
    let session = Session {
        id: "",
        briefed: &briefed,
        loaded: &loaded,
    };
    // `timecard` alone is in one note, `time card` nowhere: what matters is
    // that the synonym word is searched, not corrected or dropped.
    let out = prompt::run(
        &fx.store,
        "how do we approve the timecard before friday payroll",
        &session,
    )
    .unwrap();
    assert!(out.skipped.is_none(), "{out:?}");
    assert!(out.terms.contains(&"timecard".to_owned()), "{out:?}");
    let found: Vec<&str> = out.hits.iter().map(|h| h.hit.path.as_str()).collect();
    assert!(
        found.iter().any(|p| p.ends_with("timesheets.md")),
        "{found:?}"
    );
}

#[test]
fn cli_names_the_synonyms_searched_and_lists_the_groups() {
    let fx = with_synonyms();
    let kvault = || {
        let mut cmd = Command::cargo_bin("kvault").unwrap();
        let config = fx.base.join("config.toml");
        std::fs::write(&config, fx.config.to_toml().unwrap()).unwrap();
        cmd.env("KVAULT_CONFIG", config);
        cmd.env("KVAULT_DB", fx.base.join("index.db"));
        cmd.env("KVAULT_QUERY_LOG", fx.base.join("query.log"));
        cmd
    };
    kvault()
        .args(["search", "timesheet"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Also searched for \"timecard\" or \"time card\" (synonyms of \"timesheet\").",
        ));
    kvault()
        .args(["recall", "timesheet", "--format", "json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"synonyms\""));
    kvault()
        .args(["synonyms"])
        .assert()
        .success()
        .stdout(predicate::str::contains("proj-a/notes/synonyms.md"))
        .stdout(predicate::str::contains("  timesheet, timecard, time card"));
}
