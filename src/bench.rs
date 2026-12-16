//! `kvault bench`: retrieval quality and latency over a query file.
//!
//! The file is JSON lines: `{"query": "...", "expected": ["path#heading", ...],
//! "note": "..."}`. A hit matches an expected entry when its path (as
//! printed by `search`, relative to its root, or absolute) equals or ends
//! with the path part, and, if a `#heading` is given, its heading path
//! contains the heading. Document-level metrics ignore headings; `sec@5`
//! counts only cases that name a heading. `tokens` is the mean size of
//! what `recall` prints for the same queries at its default budget.
//!
//! A case with an empty `expected` list is a question the corpus has no
//! note for. It is left out of the hit rates and scored on whether `recall`
//! stays quiet: no hits, or a weak match shown as references only. `weak`
//! is the opposite error, an answerable query treated as a weak match.
//!
//! The baseline is what an agent would do without kvault: case-insensitive
//! grep over every indexed file, ranking files by how many query words they
//! contain and then by total occurrences.
//!
//! A case whose `query` is a list is a paraphrase set: several wordings of
//! one question, searched together as `recall "a" "b" "c"` searches them.
//! Paraphrase sets are scored apart from the single queries, so the main
//! table keeps meaning what it meant, in three rows: each set searched
//! together (`together`); each set's first wording on its own (`first`),
//! what an agent sending only the user's words gets; and every wording of
//! every set on its own (`alone`). The grep baseline covers single queries
//! only.

use std::fmt::Write as _;
use std::path::Path;
use std::time::Instant;

use serde::Deserialize;

use crate::cli::RecallFormat;
use crate::error::{Error, Result};
use crate::recall::{self, RecallOptions};
use crate::search::{self, Query, SearchOptions, display_path};
use crate::store::Store;

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Case {
    pub query: CaseQuery,
    pub expected: Vec<String>,
    #[serde(default)]
    pub note: String,
}

/// One query, or several phrasings of one question.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum CaseQuery {
    One(String),
    Several(Vec<String>),
}

impl Case {
    /// The wordings to search, at least one.
    #[must_use]
    pub fn phrasings(&self) -> &[String] {
        match &self.query {
            CaseQuery::One(q) => std::slice::from_ref(q),
            CaseQuery::Several(qs) => qs,
        }
    }

    /// A paraphrase set rather than a single query.
    #[must_use]
    pub fn is_set(&self) -> bool {
        matches!(self.query, CaseQuery::Several(_))
    }

    /// The case as printed: the query, or its phrasings joined by ` / `.
    #[must_use]
    pub fn label(&self) -> String {
        self.phrasings().join(" / ")
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BenchOptions {
    /// Results considered per query.
    pub limit: usize,
    /// Also run the grep baseline.
    pub baseline: bool,
}

impl Default for BenchOptions {
    fn default() -> Self {
        Self {
            limit: 10,
            baseline: false,
        }
    }
}

/// One query's outcome under one system.
#[derive(Debug, Clone, PartialEq)]
pub struct CaseResult {
    pub query: String,
    /// 1-based rank of the first hit matching an expected path.
    pub doc_rank: Option<usize>,
    /// 1-based rank of the first hit matching path and heading; `None` when
    /// the case names no heading.
    pub sec_rank: Option<Option<usize>>,
    /// Top three paths returned, for diagnosing misses.
    pub top: Vec<String>,
    pub millis: f64,
    /// The case expects an answer.
    pub answerable: bool,
    /// `recall` held back: it reported a weak match, or, for a case that
    /// expects no answer, found nothing. An answerable case with no hits is
    /// a miss, not a weak match.
    pub quiet: bool,
    /// Best share of the query in the top hits, when meaningful.
    pub coverage: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Metrics {
    pub n: usize,
    pub hit1: f64,
    pub hit3: f64,
    pub hit5: f64,
    /// Section-level hit@5 over cases with a heading, with that count.
    pub sec5: Option<(f64, usize)>,
    pub mrr: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    /// Mean tokens `recall` prints per query at [`RECALL_BUDGET`]: what a
    /// correct answer costs the agent's context. `None` for the baseline.
    pub recall_tokens: Option<f64>,
    /// Share of answerable cases `recall` treated as a weak match.
    pub weak: Option<f64>,
    /// Share of no-answer cases on which `recall` stayed quiet, with their
    /// count.
    pub quiet: Option<(f64, usize)>,
}

/// The budget `recall` is measured at, its default.
pub const RECALL_BUDGET: usize = 1500;

#[derive(Debug, Clone, PartialEq)]
pub struct System {
    pub name: &'static str,
    pub metrics: Metrics,
    pub cases: Vec<CaseResult>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    /// Single queries.
    pub kvault: System,
    pub baseline: Option<System>,
    /// Paraphrase sets, scored three ways; `None` when the file has none.
    pub paraphrase: Option<Paraphrase>,
}

/// Paraphrase sets scored three ways.
#[derive(Debug, Clone, PartialEq)]
pub struct Paraphrase {
    /// Each set's wordings searched together.
    pub together: System,
    /// Each set's first wording searched alone: what an agent that sends
    /// only the user's words gets.
    pub first: System,
    /// Every wording of every set searched alone.
    pub alone: System,
}

/// Parse a JSON-lines query file. Blank lines and `#` comments are skipped.
///
/// # Errors
/// Returns an error if the file cannot be read or a line is not a case.
pub fn load(path: &Path) -> Result<Vec<Case>> {
    let text = std::fs::read_to_string(path)?;
    let mut cases = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let case: Case = serde_json::from_str(line)
            .map_err(|e| Error::Other(anyhow::anyhow!("{}:{}: {e}", path.display(), i + 1)))?;
        if case.phrasings().is_empty() {
            return Err(Error::Other(anyhow::anyhow!(
                "{}:{}: a paraphrase set needs at least one phrasing",
                path.display(),
                i + 1
            )));
        }
        cases.push(case);
    }
    if cases.is_empty() {
        return Err(Error::Other(anyhow::anyhow!(
            "{}: no cases",
            path.display()
        )));
    }
    Ok(cases)
}

/// An `expected` entry split into its parts.
struct Expected<'a> {
    path: &'a str,
    heading: Option<String>,
}

impl<'a> Expected<'a> {
    fn parse(s: &'a str) -> Self {
        // The heading follows the file name; a `#` inside the name
        // (`c#-notes.md`) is part of the path.
        let lower = s.to_ascii_lowercase();
        let at = match lower.find(".md#") {
            Some(i) => Some(i + ".md".len()),
            None if std::path::Path::new(&lower)
                .extension()
                .is_some_and(|ext| ext == "md") =>
            {
                None
            }
            None => s.find('#'),
        };
        match at.map(|i| (&s[..i], &s[i + 1..])) {
            Some((p, "")) => Self {
                path: p.trim_end_matches('/'),
                heading: None,
            },
            Some((p, h)) => Self {
                path: p.trim_end_matches('/'),
                heading: Some(h.to_lowercase()),
            },
            _ => Self {
                path: s.trim_end_matches('/'),
                heading: None,
            },
        }
    }

    fn path_matches(&self, candidates: &[String]) -> bool {
        let want = self.path.to_lowercase();
        let suffix = format!("/{want}");
        candidates.iter().any(|c| {
            let c = c.to_lowercase();
            c == want || c.ends_with(&suffix)
        })
    }
}

/// Paths a hit can be referred to by.
fn hit_paths(root_path: &str, project: Option<&str>, rel_path: &str) -> Vec<String> {
    vec![
        display_path(root_path, project, rel_path),
        rel_path.to_owned(),
        Path::new(root_path)
            .join(rel_path)
            .to_string_lossy()
            .into_owned(),
    ]
}

/// A returned result in the shape both systems produce.
struct Returned {
    paths: Vec<String>,
    heading_path: String,
}

fn score_case(query: &str, expected: &[String], returned: &[Returned], millis: f64) -> CaseResult {
    let expected: Vec<Expected<'_>> = expected.iter().map(|s| Expected::parse(s)).collect();
    let doc_rank = returned
        .iter()
        .position(|r| expected.iter().any(|e| e.path_matches(&r.paths)))
        .map(|i| i + 1);
    let has_heading = expected.iter().any(|e| e.heading.is_some());
    let sec_rank = has_heading.then(|| {
        returned
            .iter()
            .position(|r| {
                expected.iter().any(|e| {
                    e.path_matches(&r.paths)
                        && e.heading
                            .as_ref()
                            .is_none_or(|h| r.heading_path.to_lowercase().contains(h.as_str()))
                })
            })
            .map(|i| i + 1)
    });
    CaseResult {
        query: query.to_owned(),
        doc_rank,
        sec_rank,
        top: returned
            .iter()
            .take(3)
            .filter_map(|r| r.paths.first().cloned())
            .collect(),
        millis,
        answerable: !expected.is_empty(),
        quiet: false,
        coverage: None,
    }
}

#[allow(clippy::cast_precision_loss)]
fn metrics(all: &[CaseResult]) -> Metrics {
    let cases: Vec<&CaseResult> = all.iter().filter(|c| c.answerable).collect();
    let unanswerable: Vec<&CaseResult> = all.iter().filter(|c| !c.answerable).collect();
    let n = cases.len().max(1) as f64;
    let hit_at = |k: usize| {
        cases
            .iter()
            .filter(|c| c.doc_rank.is_some_and(|r| r <= k))
            .count() as f64
            / n
    };
    let mrr = cases
        .iter()
        .filter_map(|c| c.doc_rank)
        .map(|r| 1.0 / r as f64)
        .sum::<f64>()
        / n;
    let with_heading: Vec<&CaseResult> = cases
        .iter()
        .copied()
        .filter(|c| c.sec_rank.is_some())
        .collect();
    let sec5 = (!with_heading.is_empty()).then(|| {
        let hits = with_heading
            .iter()
            .filter(|c| c.sec_rank.flatten().is_some_and(|r| r <= 5))
            .count();
        (hits as f64 / with_heading.len() as f64, with_heading.len())
    });
    let mut times: Vec<f64> = cases.iter().map(|c| c.millis).collect();
    times.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let pct = |p: f64| -> f64 {
        if times.is_empty() {
            return 0.0;
        }
        // nearest-rank percentile; p is in [0, 1] so the cast is exact enough
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let idx = ((times.len() - 1) as f64 * p).round() as usize;
        times[idx.min(times.len() - 1)]
    };
    Metrics {
        n: cases.len(),
        hit1: hit_at(1),
        hit3: hit_at(3),
        hit5: hit_at(5),
        sec5,
        mrr,
        p50_ms: pct(0.5),
        p95_ms: pct(0.95),
        recall_tokens: None,
        weak: None,
        quiet: (!unanswerable.is_empty()).then(|| {
            let quiet = unanswerable.iter().filter(|c| c.quiet).count();
            (quiet as f64 / unanswerable.len() as f64, unanswerable.len())
        }),
    }
}

/// Run every case through `search` and, optionally, the grep baseline.
///
/// # Errors
/// Returns an error if a search fails.
pub fn run(store: &Store, cases: &[Case], opts: &BenchOptions) -> Result<Report> {
    let (sets, singles): (Vec<&Case>, Vec<&Case>) = cases.iter().partition(|c| c.is_set());
    let kvault = score_system(store, "kvault", &singles, opts)?;
    let baseline = if opts.baseline {
        Some(grep_baseline(store, &singles, opts.limit)?)
    } else {
        None
    };
    let paraphrase = if sets.is_empty() {
        None
    } else {
        let single = |c: &Case, p: &String| Case {
            query: CaseQuery::One(p.clone()),
            expected: c.expected.clone(),
            note: c.note.clone(),
        };
        let first: Vec<Case> = sets.iter().map(|c| single(c, &c.phrasings()[0])).collect();
        let alone: Vec<Case> = sets
            .iter()
            .flat_map(|c| c.phrasings().iter().map(|p| single(c, p)))
            .collect();
        Some(Paraphrase {
            together: score_system(store, "together", &sets, opts)?,
            first: score_system(store, "first", &first.iter().collect::<Vec<_>>(), opts)?,
            alone: score_system(store, "alone", &alone.iter().collect::<Vec<_>>(), opts)?,
        })
    };
    Ok(Report {
        kvault,
        baseline,
        paraphrase,
    })
}

/// Rank each case with `search` (several phrasings fused, as `recall`
/// fuses them) and check what `recall` prints for it.
fn score_system(
    store: &Store,
    name: &'static str,
    cases: &[&Case],
    opts: &BenchOptions,
) -> Result<System> {
    let mut results = Vec::with_capacity(cases.len());
    let mut recall_tokens = 0usize;
    for case in cases {
        let queries: Vec<Query> = case.phrasings().iter().map(|p| Query::parse(p)).collect();
        // Several phrasings are fused over as many hits each as `recall`
        // fuses, since how deep each list goes changes the fused order.
        let search_opts = SearchOptions {
            limit: if queries.len() > 1 {
                recall::COUNT_LIMIT
            } else {
                opts.limit
            },
            ..SearchOptions::default()
        };
        let start = Instant::now();
        let res = search::run_phrasings(store, &queries, &search_opts)?;
        let millis = start.elapsed().as_secs_f64() * 1000.0;
        let returned: Vec<Returned> = res
            .hits
            .iter()
            .take(opts.limit)
            .map(|h| &h.hit)
            .map(|h| Returned {
                paths: hit_paths(
                    &h.doc().root_path,
                    h.doc().project.as_deref(),
                    &h.doc().rel_path,
                ),
                heading_path: h.chunk.heading_path.clone(),
            })
            .collect();
        let mut result = score_case(&case.label(), &case.expected, &returned, millis);
        // Outside the timed region: latency is the search's alone.
        let packed = recall::run_phrasings(
            store,
            &queries,
            &RecallOptions {
                budget: RECALL_BUDGET,
                project: None,
                format: RecallFormat::Md,
                conditions: Vec::new(),
            },
        )?;
        result.quiet = packed.weak || (!result.answerable && packed.total == 0);
        result.coverage = packed.coverage;
        if result.answerable {
            recall_tokens += packed.tokens;
        }
        results.push(result);
    }
    let answerable = results.iter().filter(|c| c.answerable).count();
    #[allow(clippy::cast_precision_loss)]
    let (mean_tokens, weak) = (
        recall_tokens as f64 / answerable.max(1) as f64,
        results.iter().filter(|c| c.answerable && c.quiet).count() as f64
            / answerable.max(1) as f64,
    );
    Ok(System {
        name,
        metrics: Metrics {
            recall_tokens: Some(mean_tokens),
            weak: Some(weak),
            ..metrics(&results)
        },
        cases: results,
    })
}

struct GrepFile {
    abs_path: std::path::PathBuf,
    paths: Vec<String>,
}

fn grep_corpus(store: &Store) -> Result<Vec<GrepFile>> {
    let mut stmt = store.conn().prepare(
        "SELECT r.path, r.project, d.rel_path FROM docs d JOIN roots r ON r.id = d.root_id
         WHERE d.active = 1 AND r.present = 1",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut files = Vec::new();
    for row in rows {
        let (root_path, project, rel_path) = row?;
        files.push(GrepFile {
            abs_path: Path::new(&root_path).join(&rel_path),
            paths: hit_paths(&root_path, project.as_deref(), &rel_path),
        });
    }
    Ok(files)
}

/// Rank files by distinct query words present, then total occurrences:
/// what `rg -i` plus a sort by match count gives. Files are read inside the
/// timed region, as `rg` would read them, so the latency is comparable to
/// kvault's, which includes its index reads.
fn grep_baseline(store: &Store, cases: &[&Case], limit: usize) -> Result<System> {
    let corpus = grep_corpus(store)?;
    let mut results = Vec::with_capacity(cases.len());
    for case in cases {
        let words = Query::parse(&case.label()).words();
        let start = Instant::now();
        let mut scored: Vec<(usize, usize, &GrepFile)> = corpus
            .iter()
            .filter_map(|f| {
                let lower = std::fs::read_to_string(&f.abs_path).ok()?.to_lowercase();
                let mut distinct = 0;
                let mut total = 0;
                for w in &words {
                    let n = lower.matches(w.as_str()).count();
                    if n > 0 {
                        distinct += 1;
                        total += n;
                    }
                }
                (distinct > 0).then_some((distinct, total, f))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then(b.1.cmp(&a.1))
                .then(a.2.paths.cmp(&b.2.paths))
        });
        let millis = start.elapsed().as_secs_f64() * 1000.0;
        let returned: Vec<Returned> = scored
            .iter()
            .take(limit)
            .map(|(_, _, f)| Returned {
                paths: f.paths.clone(),
                heading_path: String::new(),
            })
            .collect();
        results.push(score_case(&case.label(), &case.expected, &returned, millis));
    }
    Ok(System {
        name: "grep",
        metrics: Metrics {
            quiet: None,
            ..metrics(&results)
        },
        cases: results,
    })
}

impl Report {
    /// The summary table, plus per-case misses when `verbose`.
    #[must_use]
    pub fn render(&self, verbose: bool) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{:<8} {:>4} {:>6} {:>6} {:>6} {:>12} {:>6} {:>8} {:>8} {:>7} {:>5} {:>12}",
            "system",
            "n",
            "hit@1",
            "hit@3",
            "hit@5",
            "sec@5",
            "MRR",
            "p50",
            "p95",
            "tokens",
            "weak",
            "quiet"
        );
        let sets = self
            .paraphrase
            .as_ref()
            .map(|p| [&p.together, &p.first, &p.alone]);
        // A file of paraphrase sets alone has no single queries to show.
        let singles = std::iter::once(&self.kvault)
            .chain(self.baseline.as_ref())
            .filter(|s| !s.cases.is_empty() || sets.is_none());
        let shown = singles.clone().count();
        for (i, sys) in singles
            .clone()
            .chain(sets.into_iter().flatten())
            .enumerate()
        {
            if i == shown {
                let _ = writeln!(out, "paraphrase sets:");
            }
            let m = &sys.metrics;
            let sec5 = m
                .sec5
                .map_or("-".to_owned(), |(v, n)| format!("{v:.2} (n={n})"));
            let _ = writeln!(
                out,
                "{:<8} {:>4} {:>6.2} {:>6.2} {:>6.2} {:>12} {:>6.2} {:>7.1}ms {:>7.1}ms {:>7} {:>5} {:>12}",
                sys.name,
                m.n,
                m.hit1,
                m.hit3,
                m.hit5,
                sec5,
                m.mrr,
                m.p50_ms,
                m.p95_ms,
                m.recall_tokens
                    .map_or("-".to_owned(), |t| format!("{t:.0}")),
                m.weak.map_or("-".to_owned(), |w| format!("{w:.2}")),
                m.quiet
                    .map_or("-".to_owned(), |(v, n)| format!("{v:.2} (n={n})"))
            );
        }
        if verbose {
            for sys in singles.chain(sets.into_iter().flatten()) {
                for c in &sys.cases {
                    let share = c
                        .coverage
                        .map_or("-".to_owned(), |v| format!("{:.0}%", v * 100.0));
                    if !c.answerable {
                        if sys.name != "grep" && !c.quiet {
                            let _ = writeln!(
                                out,
                                "{:<9} {:<8} {:?}  has {share} of the query  top: {}",
                                "NOT-QUIET",
                                sys.name,
                                c.query,
                                c.top.join(", ")
                            );
                        }
                        continue;
                    }
                    if c.quiet {
                        let _ = writeln!(
                            out,
                            "{:<9} {:<8} {:?}  has {share} of the query",
                            "WEAK", sys.name, c.query
                        );
                    }
                    let doc_ok = c.doc_rank.is_some_and(|r| r <= 5);
                    let sec_ok = c.sec_rank.is_none_or(|s| s.is_some_and(|r| r <= 5));
                    if doc_ok && sec_ok {
                        continue;
                    }
                    let what = if doc_ok { "SEC-MISS" } else { "MISS" };
                    let _ = writeln!(
                        out,
                        "{what:<9} {:<8} {:?}  rank {}  top: {}",
                        sys.name,
                        c.query,
                        c.doc_rank.map_or("-".to_owned(), |r| r.to_string()),
                        c.top.join(", ")
                    );
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ret(path: &str, heading: &str) -> Returned {
        Returned {
            paths: vec![path.to_owned()],
            heading_path: heading.to_owned(),
        }
    }

    #[test]
    fn expected_matches_suffixes_case_insensitively() {
        let e = Expected::parse("Notes/Plan.md#phase one");
        assert!(e.path_matches(&["proj/notes/plan.md".into()]));
        assert!(!e.path_matches(&["proj/notes/myplan.md".into()]));
        assert_eq!(e.heading.as_deref(), Some("phase one"));
        let bare = Expected::parse("plan.md#");
        assert_eq!((bare.path, bare.heading), ("plan.md", None));
        // A `#` in the file name is not a heading separator.
        let sharp = Expected::parse("notes/c#-notes.md");
        assert_eq!(
            (sharp.path, sharp.heading.as_deref()),
            ("notes/c#-notes.md", None)
        );
        let sharp = Expected::parse("notes/C#-notes.MD#Generics");
        assert_eq!(
            (sharp.path, sharp.heading.as_deref()),
            ("notes/C#-notes.MD", Some("generics"))
        );
        // No file name: the old reading, a directory and a heading.
        assert_eq!(
            Expected::parse("notes#intro").heading.as_deref(),
            Some("intro")
        );
    }

    #[test]
    fn ranks_and_metrics() {
        let returned = vec![ret("a/x.md", "Intro"), ret("a/plan.md", "Plan / Phase two")];
        let c = score_case("q", &["plan.md#phase two".into()], &returned, 1.0);
        assert_eq!(c.doc_rank, Some(2));
        assert_eq!(c.sec_rank, Some(Some(2)));
        let miss = score_case("q", &["plan.md#phase nine".into()], &returned, 3.0);
        assert_eq!(miss.doc_rank, Some(2));
        assert_eq!(miss.sec_rank, Some(None));
        let none = score_case("q", &["zzz.md".into()], &returned, 2.0);
        assert_eq!(none.doc_rank, None);
        assert_eq!(none.sec_rank, None);

        let m = metrics(&[c, miss, none]);
        assert_eq!(m.n, 3);
        assert!((m.hit1 - 0.0).abs() < f64::EPSILON);
        assert!((m.hit3 - 2.0 / 3.0).abs() < 1e-9);
        assert!((m.mrr - (0.5 + 0.5) / 3.0).abs() < 1e-9);
        assert_eq!(m.sec5, Some((0.5, 2)));
        assert!((m.p50_ms - 2.0).abs() < f64::EPSILON);
        assert!((m.p95_ms - 3.0).abs() < f64::EPSILON);
    }

    #[test]
    fn load_rejects_bad_lines() {
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let p = tmp.path().join("q.jsonl");
        std::fs::write(
            &p,
            "# comment\n\n{\"query\":\"a\",\"expected\":[\"x.md\"]}\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(load(&p).map(|c| c.len()).ok(), Some(1));
        // An empty list is a case with no answer in the corpus.
        std::fs::write(&p, "{\"query\":\"a\",\"expected\":[]}\n").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(load(&p).map(|c| c.len()).ok(), Some(1));
        std::fs::write(&p, "not json\n").unwrap_or_else(|e| panic!("{e}"));
        assert!(load(&p).is_err());
    }
}
