//! Frontmatter conditions (`--where`), `kvault fields`, and `list --show` /
//! `--json`, over the shared corpus plus a few question notes.

#![allow(clippy::unwrap_used)]

mod common;

use assert_cmd::Command;
use common::{Fixture, fixture, write};
use kvault::fields::{self, Condition};
use kvault::index::{self, IndexOptions};
use kvault::list::{self, ListFilter};
use kvault::search::{self, Query, SearchOptions};
use predicates::prelude::*;

/// The shared corpus plus three questions and an answer, with the names
/// spelled differently on purpose.
fn with_questions() -> Fixture {
    let mut fx = fixture();
    let notes = fx.base.join("proj-a/notes");
    write(
        &notes.join("q-loyalty.md"),
        "---\nkind: question\nfor: nic\ndue: 2026-12-20\n---\n\
         # Can the loyalty API return store-level redemptions?\n\n\
         Decides whether the per-store dashboard is worth building this quarter.\n",
    );
    write(
        &notes.join("q-menu.md"),
        "---\nkind: question\nfor: [Nic, karl-pm]\n---\n\
         # Who owns the menu feed after the migration?\n\n\
         The loyalty export and the menu feed share one nightly job.\n",
    );
    write(
        &notes.join("q-dropped.md"),
        "---\nkind: question\nfor: nic\nstatus: dropped\n\"source-project\": ops\n---\n\
         # Do we still need the legacy export?\n\nNo longer relevant.\n",
    );
    write(
        &notes.join("a-loyalty.md"),
        "---\nkind: answer\nfor: nic\nanswers: proj-a/q-loyalty.md\n---\n\
         # Loyalty API: store level via the v2 export\n\nNightly, from January.\n",
    );
    write(
        &notes.join("odd-keys.md"),
        "---\ntype: reference\ndate: 2026-12-01\npinned: false\nfor: Émile\n\
         \"app.version\": 2\nmetadata:\n  type: user\n---\n\
         # Odd keys\n\nA note whose keys are read under other names.\n",
    );
    index::run(&fx.config, &mut fx.store, &IndexOptions::default()).unwrap();
    fx
}

fn listed(fx: &Fixture, conditions: &[&str]) -> Vec<String> {
    let filter = ListFilter {
        conditions: conditions
            .iter()
            .map(|c| Condition::parse(c).unwrap())
            .collect(),
        ..ListFilter::default()
    };
    let mut paths: Vec<String> = list::run(&fx.store, &filter)
        .unwrap()
        .into_iter()
        .map(|d| d.rel_path)
        .collect();
    paths.sort();
    paths
}

#[test]
fn conditions_match_scalars_and_list_elements_ignoring_case() {
    let fx = with_questions();
    assert_eq!(
        listed(&fx, &["kind=question", "for=NIC"]),
        ["q-dropped.md", "q-loyalty.md", "q-menu.md"]
    );
    assert_eq!(listed(&fx, &["for=karl-pm"]), ["q-menu.md"]);
    // A missing key passes `!=`, so open questions need no status field.
    assert_eq!(
        listed(&fx, &["kind=question", "status!=dropped"]),
        ["q-loyalty.md", "q-menu.md"]
    );
    assert_eq!(listed(&fx, &["due"]), ["q-loyalty.md"]);
    assert_eq!(listed(&fx, &["metadata.type=project"]), ["decision-one.md"]);
    assert_eq!(listed(&fx, &["source-project=OPS"]), ["q-dropped.md"]);
    assert!(listed(&fx, &["for=nobody"]).is_empty());
}

#[test]
fn keys_read_under_other_names_stay_filterable() {
    let fx = with_questions();
    // `type` is also read as the kind, and the dates and `pinned` are
    // normalised; each stays filterable under the name the author wrote.
    assert_eq!(listed(&fx, &["type=reference"]), ["odd-keys.md"]);
    assert_eq!(listed(&fx, &["date=2026-12-01"]), ["odd-keys.md"]);
    assert_eq!(listed(&fx, &["pinned=false"]), ["odd-keys.md"]);
    assert_eq!(listed(&fx, &["pinned=true"]), ["sub/arch.md"]);
    // Case folds beyond ASCII.
    assert_eq!(listed(&fx, &["for=émile"]), ["odd-keys.md"]);
    // A dotted label is quoted; an object is not a value of its key.
    assert_eq!(listed(&fx, &[r#""app.version"=2"#]), ["odd-keys.md"]);
    assert!(listed(&fx, &["metadata=user"]).is_empty());
    assert!(listed(&fx, &["metadata"]).is_empty());
    assert_eq!(listed(&fx, &["metadata.type=USER"]), ["odd-keys.md"]);
}

#[test]
fn search_honours_conditions() {
    let fx = with_questions();
    let opts = SearchOptions {
        limit: 10,
        conditions: vec![Condition::parse("kind=answer").unwrap()],
        ..SearchOptions::default()
    };
    let hits = search::run(&fx.store, &Query::parse("loyalty"), &opts)
        .unwrap()
        .hits;
    let paths: Vec<&str> = hits.iter().map(|h| h.chunk.doc.rel_path.as_str()).collect();
    assert_eq!(paths, ["a-loyalty.md"]);
}

#[test]
fn fields_count_keys_and_values_as_written() {
    let fx = with_questions();
    let keys = list::fields(&fx.store, &ListFilter::default(), None).unwrap();
    let key = |k: &str| keys.rows.iter().find(|(n, _)| n == k).map(|(_, c)| *c);
    assert_eq!(key("for"), Some(5));
    assert_eq!(key("metadata.type"), Some(2));
    assert_eq!(key("\"app.version\""), Some(1));
    assert_eq!(key("type"), Some(1));
    assert_eq!(key("metadata"), None, "an object has keys, not a value");

    let questions = ListFilter {
        kind: Some("question".into()),
        ..ListFilter::default()
    };
    let who = list::fields(&fx.store, &questions, Some(&["for".to_owned()])).unwrap();
    assert_eq!(
        who.rows,
        [
            ("nic".to_owned(), 2),
            ("Nic".to_owned(), 1),
            ("karl-pm".to_owned(), 1)
        ]
    );
    assert_eq!((who.with_any, who.docs), (3, 3));
}

#[test]
fn show_reads_nested_and_list_values() {
    let fx = with_questions();
    let docs = list::run(&fx.store, &ListFilter::default()).unwrap();
    let menu = docs.iter().find(|d| d.rel_path == "q-menu.md").unwrap();
    assert_eq!(
        fields::values_at(&menu.frontmatter, &["for".into()]),
        ["Nic", "karl-pm"]
    );
    let plain = docs.iter().find(|d| d.rel_path == "plan.md").unwrap();
    assert!(plain.frontmatter.is_null());
}

fn cli(fx: &Fixture) -> Command {
    let cfg = fx.base.join("config.toml");
    std::fs::write(&cfg, fx.config.to_toml().unwrap()).unwrap();
    let mut cmd = Command::cargo_bin("kvault").unwrap();
    cmd.env("KVAULT_CONFIG", &cfg);
    cmd.env("KVAULT_DB", fx.base.join("index.db"));
    cmd
}

#[test]
fn cli_fields_list_and_search() {
    let fx = with_questions();
    cli(&fx)
        .args(["fields", "for", "--kind", "question"])
        .assert()
        .success()
        .stdout(predicate::str::contains("2  nic"))
        .stdout(predicate::str::contains("1  Nic"))
        .stdout(predicate::str::contains("3 values, in 3 of 3 documents"));

    cli(&fx)
        .args(["list", "--where", "for=nic", "--where", "status!=dropped"])
        .args(["--show", "for,due"])
        .assert()
        .success()
        .stdout(predicate::str::contains("for=nic  due=2026-12-20"))
        .stdout(predicate::str::contains("for=Nic,karl-pm  due=-"))
        .stdout(predicate::str::contains("q-dropped.md").not())
        .stdout(predicate::str::contains("3 documents"));

    let out = cli(&fx)
        .args(["list", "--json", "--where", "kind=answer"])
        .assert()
        .success();
    let text = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    let rows: Vec<serde_json::Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["frontmatter"]["answers"], "proj-a/q-loyalty.md");

    cli(&fx)
        .args([
            "search",
            "loyalty",
            "--where",
            "kind=question",
            "--format",
            "paths",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("q-loyalty.md"))
        .stdout(predicate::str::contains("a-loyalty.md").not());

    cli(&fx)
        .args(["list", "--where", "a..b=x"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("bad frontmatter key"));
}

#[test]
fn cli_recall_honours_conditions_across_phrasings() {
    let fx = with_questions();
    let paths = |args: &[&str]| {
        let out = cli(&fx)
            .arg("recall")
            .args(args)
            .args(["--format", "json"])
            .output()
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
        v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["path"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let unfiltered = paths(&["loyalty"]);
    assert!(
        unfiltered.iter().any(|p| p.ends_with("q-loyalty.md")),
        "{unfiltered:?}"
    );
    let answers = paths(&["loyalty", "--where", "kind=answer"]);
    assert!(!answers.is_empty());
    assert!(
        answers.iter().all(|p| p.ends_with("a-loyalty.md")),
        "{answers:?}"
    );
    let open = paths(&["loyalty", "menu feed", "--where", "kind=question"]);
    assert!(open.iter().any(|p| p.ends_with("q-menu.md")), "{open:?}");
    assert!(
        !open.iter().any(|p| p.ends_with("a-loyalty.md")),
        "{open:?}"
    );
}
