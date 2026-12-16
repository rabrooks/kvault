//! Several phrasings of one question: fusion in `search::run_phrasings`,
//! packing and the weak signal in `recall`, the CLI, the query log, and
//! paraphrase sets in the bench.

#![allow(clippy::unwrap_used, clippy::too_many_lines)]

mod common;

use std::collections::HashSet;

use assert_cmd::Command;
use common::{Fixture, fixture};
use kvault::cli::RecallFormat;
use kvault::pack::{ByteHeuristic, TokenCounter};
use kvault::querylog::{self, Event};
use kvault::recall::{self, Recall, RecallOptions};
use kvault::search::{self, PHRASING_RRF_K, Query, SearchOptions};

fn opts() -> SearchOptions {
    SearchOptions {
        limit: 50,
        ..SearchOptions::default()
    }
}

fn queries(phrasings: &[&str]) -> Vec<Query> {
    phrasings.iter().map(|p| Query::parse(p)).collect()
}

fn recall_of(fx: &Fixture, phrasings: &[&str], budget: usize, format: RecallFormat) -> Recall {
    recall::run_phrasings(
        &fx.store,
        &queries(phrasings),
        &RecallOptions {
            budget,
            project: None,
            format,
            conditions: Vec::new(),
        },
    )
    .unwrap()
}

fn assert_within(r: &Recall) {
    assert!(
        r.tokens <= r.budget,
        "{} > {}\n{}",
        r.tokens,
        r.budget,
        r.text
    );
    assert_eq!(ByteHeuristic.count(&r.text), r.tokens);
}

#[test]
fn one_phrasing_is_exactly_a_plain_search() {
    let fx = fixture();
    for q in [
        "lambda cold start",
        "kubrenetes pods",
        "lex: sqlite OR kubernetes",
    ] {
        let plain = search::run(&fx.store, &Query::parse(q), &opts()).unwrap();
        let phrased = search::run_phrasings(&fx.store, &queries(&[q]), &opts()).unwrap();
        let hits: Vec<_> = phrased.hits.iter().map(|h| h.hit.clone()).collect();
        assert_eq!(hits, plain.hits, "{q}");
        assert!(phrased.hits.iter().all(|h| h.found_by == vec![0]));
        assert_eq!(phrased.corrections(), plain.corrections);
    }
    assert!(search::run_phrasings(&fx.store, &[], &opts()).is_err());
}

#[test]
fn phrasings_fuse_by_reciprocal_rank_with_each_note_once() {
    let fx = fixture();
    let phrasings = ["cold start", "lambda timeout", "warm function ping"];
    // Each phrasing's own ranking, by document.
    let alone: Vec<Vec<(i64, i64)>> = phrasings
        .iter()
        .map(|p| {
            search::run(&fx.store, &Query::parse(p), &opts())
                .unwrap()
                .hits
                .iter()
                .map(|h| (h.doc().doc_id, h.chunk.chunk_id))
                .collect()
        })
        .collect();
    let fused = search::run_phrasings(&fx.store, &queries(&phrasings), &opts()).unwrap();
    assert_eq!(fused.searches.len(), 3);
    assert!(fused.searches.iter().all(|s| s.hits.is_empty()));

    let docs: Vec<i64> = fused.hits.iter().map(|h| h.hit.doc().doc_id).collect();
    let distinct: HashSet<i64> = docs.iter().copied().collect();
    assert_eq!(distinct.len(), docs.len(), "each note once");
    let every: HashSet<i64> = alone.iter().flatten().map(|(d, _)| *d).collect();
    assert_eq!(distinct, every, "nothing any phrasing found is lost");

    for h in &fused.hits {
        let doc = h.hit.doc().doc_id;
        let ranks: Vec<(usize, usize)> = alone
            .iter()
            .enumerate()
            .filter_map(|(p, list)| list.iter().position(|(d, _)| *d == doc).map(|r| (p, r + 1)))
            .collect();
        #[allow(clippy::cast_precision_loss)]
        let expected: f64 = ranks
            .iter()
            .map(|&(_, r)| 1.0 / (PHRASING_RRF_K + r as f64))
            .sum();
        assert!((h.hit.score - expected).abs() < 1e-12, "{doc}: {h:?}");
        let near: Vec<usize> = ranks
            .iter()
            .filter(|&&(_, r)| r <= search::FOUND_BY_RANKS)
            .map(|&(p, _)| p)
            .collect();
        assert_eq!(
            h.found_by, near,
            "found_by lists the phrasings that ranked it near the top, in order"
        );
        // The chunk shown is the one from the phrasing that ranked it best.
        let &(best_p, best_r) = ranks.iter().min_by_key(|&&(_, r)| r).unwrap();
        assert_eq!(h.hit.chunk.chunk_id, alone[best_p][best_r - 1].1);
    }
    let scores: Vec<f64> = fused.hits.iter().map(|h| h.hit.score).collect();
    assert!(scores.windows(2).all(|w| w[0] >= w[1]), "{scores:?}");
    // The note every phrasing is about is found by all three and leads.
    assert!(
        fused.hits[0]
            .hit
            .display_path
            .ends_with("lambda-timeouts.md"),
        "{:?}",
        fused.hits[0].hit.display_path
    );
    assert_eq!(fused.hits[0].found_by, vec![0, 1, 2]);

    let few = search::run_phrasings(
        &fx.store,
        &queries(&phrasings),
        &SearchOptions { limit: 2, ..opts() },
    )
    .unwrap();
    assert_eq!(few.hits.len(), 2);
}

#[test]
fn a_note_found_by_several_phrasings_outranks_one_found_by_one() {
    let fx = fixture();
    // `kubernetes` alone ranks the plan's kubernetes section; adding a
    // phrasing that only the autoscaler note answers lifts that note to
    // the top, since both phrasings now find it.
    let fused = search::run_phrasings(
        &fx.store,
        &queries(&["kubernetes pods", "horizontal autoscaler CPU pressure"]),
        &opts(),
    )
    .unwrap();
    assert!(
        fused.hits[0].hit.display_path.ends_with("other.md"),
        "{:?}",
        fused
            .hits
            .iter()
            .map(|h| (&h.hit.display_path, &h.found_by))
            .collect::<Vec<_>>()
    );
    assert_eq!(fused.hits[0].found_by, vec![0, 1]);
    assert!(fused.hits[1..].iter().all(|h| h.found_by.len() < 2));
}

#[test]
fn several_phrasings_pack_once_under_one_budget() {
    let fx = fixture();
    let phrasings = ["cold start", "lambda timeout", "sqlite storage"];
    let total = recall_of(&fx, &phrasings, 5000, RecallFormat::Md).total;
    assert!(total >= 4, "{total}");
    for budget in [0, 20, 60, 150, 400, 1000, 5000] {
        for format in [RecallFormat::Md, RecallFormat::Json] {
            let r = recall_of(&fx, &phrasings, budget, format);
            assert_within(&r);
            assert_eq!(r.entries.len() + r.omitted.len(), total, "every hit once");
            let ids: HashSet<&String> = r.entries.iter().map(|e| &e.id).chain(&r.omitted).collect();
            assert_eq!(ids.len(), total, "no hit twice");
            let paths: HashSet<&String> = r.entries.iter().map(|e| &e.path).collect();
            assert_eq!(paths.len(), r.entries.len(), "each note once");
        }
    }
    let r = recall_of(&fx, &phrasings, 5000, RecallFormat::Md);
    assert_eq!(r.phrasings, phrasings);
    assert_eq!(r.query, "cold start");
    assert!(
        r.text.starts_with(&format!(
            "## recall \"cold start\" / \"lambda timeout\" / \"sqlite storage\" ({total} of {total} hits)"
        )),
        "{}",
        r.text
    );
    assert!(r.entries.iter().all(|e| !e.found_by.is_empty()));

    let v: serde_json::Value =
        serde_json::from_str(&recall_of(&fx, &phrasings, 5000, RecallFormat::Json).text).unwrap();
    assert_eq!(v["query"], "cold start");
    assert_eq!(v["phrasings"], serde_json::json!(phrasings));
    for e in v["entries"].as_array().unwrap() {
        assert!(!e["found_by"].as_array().unwrap().is_empty(), "{e}");
    }
    // One phrasing keeps the single-query shape.
    let v: serde_json::Value =
        serde_json::from_str(&recall_of(&fx, &["cold start"], 5000, RecallFormat::Json).text)
            .unwrap();
    assert!(v.get("phrasings").is_none());
    assert!(v["entries"][0].get("found_by").is_none());
    let one = recall_of(&fx, &["cold start"], 5000, RecallFormat::Md);
    assert!(one.entries.iter().all(|e| e.found_by.is_empty()));
}

#[test]
fn the_match_is_weak_when_no_top_hit_holds_much_of_the_question() {
    let fx = fixture();
    let weak_a = "kubernetes quantum entanglement photon teleportation";
    let weak_b = "kubernetes sourdough starter hydration ratio";
    let strong = "lambda cold start tuning";
    for q in [weak_a, weak_b] {
        assert!(recall_of(&fx, &[q], 1500, RecallFormat::Md).weak, "{q}");
    }
    let both = recall_of(&fx, &[weak_a, weak_b], 1500, RecallFormat::Md);
    assert!(both.weak, "{:?}", both.coverage);
    assert!(both.text.contains("% of the phrasings"), "{}", both.text);
    let v: serde_json::Value =
        serde_json::from_str(&recall_of(&fx, &[weak_a, weak_b], 1500, RecallFormat::Json).text)
            .unwrap();
    assert!(v["weak_match"].as_f64().unwrap() < recall::WEAK_COVERAGE);

    // A share is the mean over phrasings: a note that answers one phrasing
    // in full and another in part holds enough of the question.
    let strong_alone = recall_of(&fx, &[strong], 1500, RecallFormat::Md);
    for order in [[weak_a, strong], [strong, weak_a]] {
        let r = recall_of(&fx, &order, 1500, RecallFormat::Md);
        assert!(!r.weak, "{order:?}: {:?}", r.coverage);
        assert!(r.coverage.unwrap() < strong_alone.coverage.unwrap());
        assert!(!r.text.contains("Weak match"));
    }
    // A note that holds every phrasing in full.
    let r = recall_of(
        &fx,
        &["lambda cold start", "provisioned concurrency"],
        1500,
        RecallFormat::Md,
    );
    assert!((r.coverage.unwrap() - 1.0).abs() < 1e-9, "{:?}", r.coverage);
    // One word is a share like any other once it sits beside other
    // phrasings: the top hit may come from another phrasing and lack it.
    let r = recall_of(&fx, &[strong, "autoscaler"], 1500, RecallFormat::Md);
    let c = r.coverage.unwrap();
    assert!(c > 0.0 && c < 1.0, "{c}");
    // A note that holds one wording in full and none of its synonyms is
    // what several phrasings are for: not weak, though the mean of all
    // three shares would be a third.
    let r = recall_of(
        &fx,
        &[
            "lambda cold start",
            "quantum entanglement photon",
            "sourdough hydration ratio",
        ],
        1500,
        RecallFormat::Md,
    );
    assert!(!r.weak, "{:?}", r.coverage);
    assert!((r.coverage.unwrap() - 0.5).abs() < 1e-9, "{:?}", r.coverage);
    // A `lex:` expression has no share and is left out; the others decide.
    let r = recall_of(
        &fx,
        &[weak_a, "lex: autoscaler OR lambda"],
        1500,
        RecallFormat::Md,
    );
    assert!(r.weak, "{:?}", r.coverage);
    let r = recall_of(
        &fx,
        &["lex: autoscaler", "lex: lambda"],
        1500,
        RecallFormat::Md,
    );
    assert_eq!((r.weak, r.coverage), (false, None));
}

#[test]
fn corrections_from_every_phrasing_are_named_once() {
    let fx = fixture();
    let r = recall_of(
        &fx,
        &["kubrenetes pods", "kubrenetes services", "sqlite storagge"],
        1500,
        RecallFormat::Md,
    );
    let line = r
        .text
        .lines()
        .find(|l| l.starts_with("Searched for "))
        .unwrap();
    assert_eq!(
        line.matches("in place of \"kubrenetes\"").count(),
        1,
        "{line}"
    );
    assert!(line.contains("in place of \"storagge\""), "{line}");
    assert_eq!(r.text.matches("Searched for ").count(), 1);
    let v: serde_json::Value = serde_json::from_str(
        &recall_of(
            &fx,
            &["kubrenetes pods", "kubrenetes services"],
            1500,
            RecallFormat::Json,
        )
        .text,
    )
    .unwrap();
    assert_eq!(v["corrections"].as_array().unwrap().len(), 1);
}

#[test]
fn phrasings_are_trimmed_deduplicated_and_bounded() {
    let given = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        recall::phrasings(&given(&[" cold start ", "Cold   START", "lambda"])).unwrap(),
        vec!["cold start", "lambda"]
    );
    assert!(recall::phrasings(&[]).is_err());
    assert!(recall::phrasings(&given(&["  "])).is_err());
    // Unquoted words split by the shell are one query.
    assert_eq!(
        recall::phrasings(&given(&["lambda", "cold", "start"])).unwrap(),
        vec!["lambda cold start"]
    );
    let many: Vec<String> = (0..=search::MAX_PHRASINGS)
        .map(|i| format!("question {i}"))
        .collect();
    let err = recall::phrasings(&many).unwrap_err().to_string();
    assert!(err.contains("at most"), "{err}");
    assert!(recall::phrasings(&many[..search::MAX_PHRASINGS]).is_ok());
}

fn cli(fx: &Fixture) -> Command {
    let cfg = fx.base.join("config.toml");
    std::fs::write(&cfg, fx.config.to_toml().unwrap()).unwrap();
    let mut cmd = Command::cargo_bin("kvault").unwrap();
    cmd.env("KVAULT_CONFIG", &cfg);
    cmd.env("KVAULT_DB", fx.base.join("index.db"));
    for (var, _) in querylog::SESSION_ENVS {
        cmd.env_remove(var);
    }
    cmd.env("KVAULT_SESSION_ID", "sess-p");
    cmd
}

fn logged_queries(fx: &Fixture) -> Vec<querylog::QueryEvent> {
    querylog::read(&fx.base.join("queries.jsonl"))
        .unwrap()
        .into_iter()
        .filter_map(|e| match e {
            Event::Query(q) => Some(q),
            _ => None,
        })
        .collect()
}

#[test]
fn cli_takes_phrasings_as_arguments_and_logs_which_found_each_note() {
    let fx = fixture();
    let out = cli(&fx)
        .args(["recall", "cold start", "lambda timeout", "--budget", "800"])
        .assert()
        .success();
    let text = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    assert!(
        text.starts_with("## recall \"cold start\" / \"lambda timeout\" ("),
        "{text}"
    );
    // The single form is unchanged.
    cli(&fx)
        .args(["recall", "cold start", "--budget", "800"])
        .assert()
        .success()
        .stdout(predicates::str::starts_with("## recall \"cold start\" ("));
    // A repeated phrasing is searched once.
    cli(&fx)
        .args(["recall", "cold start", "Cold Start"])
        .assert()
        .success()
        .stdout(predicates::str::starts_with("## recall \"cold start\" ("));
    cli(&fx)
        .args(["recall", "a b", "c d", "e f", "g h", "i j", "k l"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("at most 5"));
    // Unquoted, the shell's words are one query.
    cli(&fx)
        .args(["recall", "cold", "start"])
        .assert()
        .success()
        .stdout(predicates::str::starts_with("## recall \"cold start\" ("));
    cli(&fx).args(["recall"]).assert().failure();

    let logged = logged_queries(&fx);
    assert_eq!(logged.len(), 4, "{logged:?}");
    let multi = &logged[0];
    assert_eq!(multi.query, "cold start");
    assert_eq!(multi.phrasings, vec!["cold start", "lambda timeout"]);
    assert!(!multi.hits.is_empty());
    assert!(multi.hits.iter().all(|h| !h.found_by.is_empty()));
    let both = multi
        .hits
        .iter()
        .find(|h| h.path.ends_with("lambda-timeouts.md"))
        .unwrap();
    assert_eq!(both.found_by, vec![0, 1]);
    for single in &logged[1..] {
        assert!(single.phrasings.is_empty());
        assert!(single.hits.iter().all(|h| h.found_by.is_empty()));
    }
    // The line itself leaves the new fields out for one phrasing, so it
    // reads exactly as lines from older versions do.
    let raw = std::fs::read_to_string(fx.base.join("queries.jsonl")).unwrap();
    let lines: Vec<&str> = raw.lines().collect();
    assert!(lines[0].contains("\"phrasings\":[") && lines[0].contains("\"found_by\":["));
    assert!(!lines[1].contains("phrasings") && !lines[1].contains("found_by"));

    // A later read of the note is a use credited to the phrasings that
    // found it.
    let at = |offset: i64| {
        multi
            .at
            .parse::<jiff::Timestamp>()
            .unwrap()
            .checked_add(jiff::SignedDuration::from_secs(offset))
            .unwrap()
            .to_string()
    };
    let transcript = kvault::capture::Transcript {
        actions: vec![kvault::capture::Action {
            at: Some(at(1)),
            kind: kvault::capture::ActionKind::File,
            text: both.file.to_string_lossy().into_owned(),
        }],
        ..Default::default()
    };
    let log = fx.base.join("queries.jsonl");
    querylog::mark_used(&log, "sess-p", None, &transcript).unwrap();
    let uses: Vec<querylog::UseEvent> = querylog::read(&log)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e {
            Event::Use(u) => Some(u),
            _ => None,
        })
        .collect();
    let mine: Vec<_> = uses.iter().filter(|u| u.query_at == multi.at).collect();
    assert_eq!(mine.len(), 1, "{uses:?}");
    assert_eq!(mine[0].found_by, vec![0, 1]);
    let summary = kvault::report::summarize(&querylog::read(&log).unwrap(), 0);
    assert_eq!(summary.queries.phrased, 1);
    assert_eq!(summary.phrasing_uses.several, 1);
    assert!(
        summary
            .render()
            .contains("1 recalls sent several phrasings")
    );
}

#[test]
fn bench_scores_paraphrase_sets_together_first_and_alone() {
    let fx = fixture();
    let q = fx.base.join("queries.jsonl");
    std::fs::write(
        &q,
        concat!(
            "{\"query\": \"lambda cold start tuning\", \"expected\": [\"plan.md#phase one\"]}\n",
            "{\"query\": \"pod autoscaler\", \"expected\": [\"proj-b/notes/other.md\"]}\n",
            "{\"query\": [\"keep the function warm\", \"lambda timeout\", \"serverless latency on first request\"], ",
            "\"expected\": [\"lambda-timeouts.md\"]}\n",
            "{\"query\": [\"why one database\", \"sqlite instead of tantivy\"], \"expected\": [\"decision-one.md\"]}\n",
        ),
    )
    .unwrap();
    let cases = kvault::bench::load(&q).unwrap();
    assert_eq!(cases.len(), 4);
    assert_eq!(cases.iter().filter(|c| c.is_set()).count(), 2);
    let report = kvault::bench::run(
        &fx.store,
        &cases,
        &kvault::bench::BenchOptions {
            limit: 5,
            baseline: true,
        },
    )
    .unwrap();
    assert_eq!(
        report.kvault.metrics.n, 2,
        "sets stay out of the main table"
    );
    assert_eq!(report.baseline.as_ref().unwrap().metrics.n, 2);
    let p = report.paraphrase.as_ref().unwrap();
    let (together, first, alone) = (&p.together, &p.first, &p.alone);
    assert_eq!(together.metrics.n, 2);
    assert_eq!(first.metrics.n, 2, "each set's first wording");
    assert_eq!(alone.metrics.n, 5, "every wording of every set");
    assert!(
        (together.metrics.hit5 - 1.0).abs() < f64::EPSILON,
        "{together:?}"
    );
    assert!(together.cases.iter().all(|c| c.doc_rank.is_some()));
    assert!(together.cases[0].query.contains(" / "));
    let table = report.render(true);
    assert!(table.contains("paraphrase sets:"), "{table}");
    for row in ["together", "first", "alone"] {
        assert!(table.contains(row), "{table}");
    }

    // A file without sets reports none.
    std::fs::write(
        &q,
        "{\"query\": \"pod autoscaler\", \"expected\": [\"other.md\"]}\n",
    )
    .unwrap();
    let report = kvault::bench::run(
        &fx.store,
        &kvault::bench::load(&q).unwrap(),
        &kvault::bench::BenchOptions::default(),
    )
    .unwrap();
    assert!(report.paraphrase.is_none());
    assert!(!report.render(false).contains("paraphrase"));
    // A file of sets alone shows no empty single-query rows.
    std::fs::write(
        &q,
        "{\"query\": [\"pod autoscaler\", \"kubernetes scaling\"], \"expected\": [\"other.md\"]}\n",
    )
    .unwrap();
    let table = kvault::bench::run(
        &fx.store,
        &kvault::bench::load(&q).unwrap(),
        &kvault::bench::BenchOptions {
            limit: 5,
            baseline: true,
        },
    )
    .unwrap()
    .render(false);
    assert!(
        !table.contains("\nkvault ") && !table.contains("\ngrep "),
        "{table}"
    );
    assert!(table.contains("\ntogether "), "{table}");
    std::fs::write(&q, "{\"query\": [], \"expected\": [\"other.md\"]}\n").unwrap();
    assert!(kvault::bench::load(&q).is_err());
}
