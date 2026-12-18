//! `kvault recall`: search packed into a token budget. This is the command
//! agents call; `search` is for people.
//!
//! The top hits are rendered at three tiers (see [`crate::pack`]) and the
//! packer sheds detail from the bottom of the ranking until the whole
//! output, framing included, fits the budget. The budget applies to the
//! bytes actually printed, in whichever format was asked for. Every shown
//! chunk is complete and verbatim apart from [`pack::trim`], so an agent can
//! quote it; a chunk whose file changed since indexing is never shown in full
//! because its byte range no longer means anything.
//!
//! When none of the top hits contains much of the query, the note the agent
//! wants probably does not exist, and whole chunks about something else
//! would only spend its context. Such a weak match is shown as a few
//! one-line references and a notice instead. Nothing is hidden: a correct
//! answer worded differently from the query is still listed and one `get`
//! away.
//!
//! An agent may send several phrasings of one question (the user's words,
//! the technical term, a broader term), since search is lexical and a note
//! uses only one of the words for a thing. Each phrasing is searched on its
//! own and the rankings are fused (see [`search::run_phrasings`]), then
//! packed once under the one budget, each note shown once. The match is
//! weak when no top hit holds much of the question across its best two
//! phrasings.

use std::collections::HashMap;
use std::fmt::Write as _;

use serde::Serialize;

use crate::cli::RecallFormat;
use crate::error::{Error, Result};
use crate::fuzzy::{self, Correction};
use crate::get::{self, ChunkRef, Text};
use crate::pack::{self, ByteHeuristic, Limits, Packed, Tier};
use crate::search::{self, Hit, PhrasedHit, Query, SearchOptions, SearchResult};
use crate::store::Store;
use crate::synonyms::{self, Expansion};

/// Hits that can be shown with any text. Ranks past the preview band are
/// one-line references, so more than this is rarely worth its lines.
pub const PACK_LIMIT: usize = 20;
/// Hits counted so the omitted total is honest; past this it is reported as
/// a lower bound.
pub const COUNT_LIMIT: usize = 200;
/// Lines of a chunk shown at the preview tier.
const PREVIEW_LINES: usize = 2;
/// Top hits whose share of the query decides whether the match is weak.
pub const COVERAGE_RANKS: usize = 3;
/// Below this share of the query (see [`search::coverage`]) in every one of
/// the top hits, the results are probably about something else. Chosen on
/// a real corpus: queries with no relevant note peaked under it, and nearly
/// every correct answer, paraphrased ones included, sat above it.
pub const WEAK_COVERAGE: f64 = 0.45;
/// With several phrasings, how many of a hit's best shares are averaged
/// into its share of the question; see [`best_coverage`]. On paraphrase
/// sets over a real corpus, 1 (the best share) kept quiet on 1 of 4
/// questions with no note and the mean of all shares on 3 of 4, but the
/// mean flags a note that holds one wording and not its synonyms; 2 kept
/// quiet on 2 of 4, as one phrasing alone did, and flagged no answer weak.
pub const SHARES_AVERAGED: usize = 2;
/// References shown for a weak match.
pub const WEAK_SHOWN: usize = 5;

/// The phrasings to search, as given: each trimmed, blank ones dropped, and
/// a repeat of an earlier one (ignoring case and spacing) dropped, since it
/// would only count that wording twice. Arguments that are all single words
/// are one unquoted query and are joined back into it.
///
/// # Errors
/// Returns an error for no phrasings or more than
/// [`search::MAX_PHRASINGS`] distinct ones.
pub fn phrasings(given: &[String]) -> Result<Vec<String>> {
    let key = |p: &str| {
        p.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let mut out: Vec<String> = Vec::new();
    for p in given {
        let p = p.trim();
        if !p.is_empty() && !out.iter().any(|o| key(o) == key(p)) {
            out.push(p.to_owned());
        }
    }
    if out.is_empty() {
        return Err(Error::Other(anyhow::anyhow!("empty query")));
    }
    // `recall lambda cold start`, unquoted, is one query split by the shell:
    // single words are no phrasings of a question.
    if out.len() > 1 && out.iter().all(|p| !p.contains(char::is_whitespace)) {
        return Ok(vec![out.join(" ")]);
    }
    if out.len() > search::MAX_PHRASINGS {
        return Err(Error::Other(anyhow::anyhow!(
            "{} phrasings given; at most {} are searched together",
            out.len(),
            search::MAX_PHRASINGS
        )));
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct RecallOptions {
    pub budget: usize,
    pub project: Option<String>,
    pub format: RecallFormat,
    /// Frontmatter conditions, all of which must hold.
    pub conditions: Vec<crate::fields::Condition>,
}

/// One hit as packed.
#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    pub id: String,
    pub path: String,
    pub lines: (u32, u32),
    pub title: String,
    pub heading: String,
    pub tier: Tier,
    pub stale: bool,
    /// Preview lines at `L1`, the trimmed chunk at `L2`, nothing at `L0`.
    pub text: Option<String>,
    /// With several phrasings: which of them found it, as indices into
    /// [`Recall::phrasings`]. Empty for a single phrasing.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub found_by: Vec<usize>,
    /// Where the file is, for callers; not part of the printed output.
    #[serde(skip)]
    pub abs_path: std::path::PathBuf,
}

/// The packed result.
#[derive(Debug, Clone, Serialize)]
pub struct Recall {
    /// The first phrasing as typed.
    pub query: String,
    /// Every phrasing as typed, the first included.
    pub phrasings: Vec<String>,
    pub budget: usize,
    /// Tokens of `text`, by the index's token counter.
    pub tokens: usize,
    /// Hits found, capped at [`COUNT_LIMIT`].
    pub total: usize,
    pub entries: Vec<Entry>,
    /// The largest share of the query any top hit contains, when that is
    /// meaningful; see [`search::coverage`]. With several phrasings, a
    /// hit's share is the mean of its best two shares among them.
    pub coverage: Option<f64>,
    /// The match was weak, so only references are shown.
    pub weak: bool,
    /// Hits that did not fit, best first, as short ids.
    pub omitted: Vec<String>,
    /// The output as printed.
    pub text: String,
}

/// A hit with its text read from disk, ready to render at any tier.
struct Prepared {
    hit: Hit,
    /// Which phrasings found it, when there were several.
    found_by: Vec<usize>,
    header: String,
    preview: String,
    full: Option<String>,
    stale: bool,
}

/// File contents by document, read once per `recall`.
#[derive(Default)]
struct Files(HashMap<i64, Option<(String, bool)>>);

impl Files {
    fn read(&mut self, chunk: &ChunkRef) -> Option<Text> {
        let entry = self.0.entry(chunk.doc.doc_id).or_insert_with(|| {
            let path = chunk.doc.abs_path();
            get::read_as_indexed(&path)
                .ok()
                .map(|file| (file, get::is_stale(&path, chunk.doc.mtime_ns)))
        });
        entry
            .as_ref()
            .map(|(file, stale)| get::slice_chunk(file, chunk, *stale))
    }
}

impl Prepared {
    /// `with_text` is false for ranks that can only ever be references, so
    /// their files are not read.
    fn new(phrased: PhrasedHit, multi: bool, files: &mut Files, with_text: bool) -> Self {
        let PhrasedHit { hit, found_by } = phrased;
        let found_by = if multi { found_by } else { Vec::new() };
        let text = if with_text {
            files.read(&hit.chunk)
        } else {
            None
        };
        let stale = text.as_ref().is_some_and(|t| t.stale);
        let trimmed = text
            .as_ref()
            .map(|t| pack::trim_from(&t.text, t.first_line));
        let c = &hit.chunk;
        let mut header = format!(
            "#{}  {}:{}-{}  \"{}\"",
            c.id,
            hit.display_path,
            c.start_line,
            c.end_line,
            label(&c.doc.title, &c.heading_path)
        );
        if stale {
            header.push_str("  [stale]");
        } else if with_text && text.is_none() {
            header.push_str("  [file unreadable]");
        }
        let preview = trimmed
            .as_deref()
            .map(|t| {
                pack::preview(t, PREVIEW_LINES)
                    .iter()
                    .fold(String::new(), |mut s, l| {
                        let _ = writeln!(s, "  {l}");
                        s
                    })
            })
            .unwrap_or_default();
        Self {
            hit,
            found_by,
            header,
            preview,
            // A stale byte range is a guess at the text, never quoted whole.
            full: trimmed.filter(|t| !t.is_empty() && !stale),
            stale,
        }
    }

    fn render_md(&self, tier: Tier, out: &mut String) {
        out.push_str(&self.header);
        out.push('\n');
        match tier {
            Tier::L0 => {}
            Tier::L1 => out.push_str(&self.preview),
            Tier::L2 => {
                if let Some(full) = &self.full {
                    out.push_str(full);
                }
                out.push('\n');
            }
        }
    }

    fn entry(&self, tier: Tier) -> Entry {
        let c = &self.hit.chunk;
        Entry {
            id: c.id.clone(),
            path: self.hit.display_path.clone(),
            lines: (c.start_line, c.end_line),
            title: c.doc.title.clone(),
            heading: c.heading_path.clone(),
            tier,
            stale: self.stale,
            text: match tier {
                Tier::L0 => None,
                Tier::L1 => Some(self.preview.clone()),
                Tier::L2 => self.full.clone(),
            },
            found_by: self.found_by.clone(),
            abs_path: c.doc.abs_path(),
        }
    }
}

/// Run a search and pack it.
///
/// # Errors
/// Returns the search's error for an empty query or bad syntax.
pub fn run(store: &Store, query: &Query, opts: &RecallOptions) -> Result<Recall> {
    run_phrasings(store, std::slice::from_ref(query), opts)
}

/// Search several phrasings of one question, fuse them and pack the result
/// under one budget. One phrasing is the same as [`run`].
///
/// # Errors
/// Returns the search's error for no phrasings, an empty phrasing or bad
/// syntax.
pub fn run_phrasings(store: &Store, queries: &[Query], opts: &RecallOptions) -> Result<Recall> {
    let result = search::run_phrasings(
        store,
        queries,
        &SearchOptions {
            limit: COUNT_LIMIT,
            project: opts.project.clone(),
            conditions: opts.conditions.clone(),
            ..SearchOptions::default()
        },
    )?;
    let multi = queries.len() > 1;
    let corrections = result.corrections();
    let expansions = result.synonyms();
    let total = result.hits.len();
    let mut hits = result.hits.into_iter();
    let mut files = Files::default();
    let prepared: Vec<Prepared> = hits
        .by_ref()
        .take(PACK_LIMIT)
        .enumerate()
        .map(|(i, h)| {
            Prepared::new(
                h,
                multi,
                &mut files,
                i < pack::FULL_RANKS + pack::PREVIEW_RANKS,
            )
        })
        .collect();
    let uncounted: Vec<String> = hits.map(|h| h.hit.chunk.id).collect();

    let coverage = best_coverage(store, &result.searches, &prepared)?;
    let weak = coverage.is_some_and(|c| c < WEAK_COVERAGE);
    let phrasings: Vec<String> = queries.iter().map(|q| q.raw.clone()).collect();
    let frame = Frame {
        phrasings: &phrasings,
        total,
        budget: opts.budget,
        weak: weak.then_some(coverage.unwrap_or(0.0)),
        corrections: &corrections,
        synonyms: &expansions,
    };
    let render = |tiers: &[Option<Tier>]| match opts.format {
        RecallFormat::Md => render_md(&frame, &prepared, tiers),
        RecallFormat::Json => render_json(&frame, &prepared, tiers),
    };
    let limits = Limits {
        tokens: opts.budget,
        bytes: None,
    };
    let packed: Packed = if weak {
        let tiers = (0..prepared.len())
            .map(|i| (i < WEAK_SHOWN).then_some(Tier::L0))
            .collect();
        pack::pack_from(tiers, limits, &ByteHeuristic, render)
    } else {
        pack::pack(
            prepared.len(),
            |i| prepared[i].full.is_some(),
            limits,
            &ByteHeuristic,
            render,
        )
    };
    let mut entries = Vec::new();
    let mut omitted = Vec::new();
    for (p, tier) in prepared.iter().zip(&packed.tiers) {
        match tier {
            Some(tier) => entries.push(p.entry(*tier)),
            None => omitted.push(p.hit.chunk.id.clone()),
        }
    }
    omitted.extend(uncounted);
    Ok(Recall {
        query: phrasings[0].clone(),
        phrasings,
        budget: opts.budget,
        tokens: packed.tokens,
        total,
        coverage,
        weak,
        entries,
        omitted,
        text: packed.text,
    })
}

/// How much of the question the best of the top hits contains; see
/// [`search::coverage`]. With several phrasings, a hit's share is the mean
/// of its [`SHARES_AVERAGED`] best shares among them. One share alone would
/// let a broad phrasing, which loosely matches many notes, vouch for a
/// corpus with no note on the question; the mean of all of them would call
/// a note weak for holding one wording in full and not the synonyms beside
/// it, which is the case several phrasings exist for. A phrasing with no
/// share to measure (a `lex:` expression, or only filters and exclusions)
/// is left out; `None` when no phrasing has one, or for a single phrasing
/// of one word.
fn best_coverage(
    store: &Store,
    searches: &[SearchResult],
    prepared: &[Prepared],
) -> Result<Option<f64>> {
    let ids: Vec<i64> = prepared
        .iter()
        .take(COVERAGE_RANKS)
        .map(|p| p.hit.chunk.chunk_id)
        .collect();
    if let [only] = searches {
        return Ok(search::coverage(store, &only.searched, &ids)?
            .map(|shares| shares.into_iter().fold(0.0, f64::max)));
    }
    // Each hit's shares, one per phrasing that has a share to measure.
    let mut per_hit: Vec<Vec<f64>> = vec![Vec::new(); ids.len()];
    for s in searches {
        if let Some(shares) = search::coverage_of_any(store, &s.searched, &ids)? {
            for (hit, share) in per_hit.iter_mut().zip(shares) {
                hit.push(share);
            }
        }
    }
    Ok(per_hit
        .into_iter()
        .filter(|shares| !shares.is_empty())
        .map(|mut shares| {
            shares.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
            shares.truncate(SHARES_AVERAGED);
            #[allow(clippy::cast_precision_loss)]
            let n = shares.len() as f64;
            shares.iter().sum::<f64>() / n
        })
        .reduce(f64::max))
}

/// `title › heading path`, except that a heading path already starting with
/// the document title (the usual case, since the H1 is the title) is shown
/// alone.
fn label(title: &str, heading_path: &str) -> String {
    if heading_path.is_empty() {
        title.to_owned()
    } else if heading_path == title || heading_path.starts_with(&format!("{title} / ")) {
        heading_path.to_owned()
    } else {
        format!("{title} › {heading_path}")
    }
}

/// `"12"` or `"180+"` when the count hit [`COUNT_LIMIT`].
fn omitted_label(total: usize, shown: usize) -> String {
    let n = total - shown;
    if total >= COUNT_LIMIT {
        format!("{n}+")
    } else {
        n.to_string()
    }
}

/// What every rendering of one recall shares.
struct Frame<'a> {
    /// Every phrasing as typed; at least one.
    phrasings: &'a [String],
    total: usize,
    budget: usize,
    /// The best share of the query found, when the match is weak.
    weak: Option<f64>,
    corrections: &'a [Correction],
    synonyms: &'a [Expansion],
}

impl Frame<'_> {
    /// `"a"`, or `"a" / "b" / "c"` for several phrasings.
    fn quoted(&self) -> String {
        self.phrasings
            .iter()
            .map(|p| format!("\"{p}\""))
            .collect::<Vec<_>>()
            .join(" / ")
    }
}

fn render_md(frame: &Frame<'_>, prepared: &[Prepared], tiers: &[Option<Tier>]) -> String {
    let (quoted, total) = (frame.quoted(), frame.total);
    let shown = tiers.iter().flatten().count();
    let mut out = String::new();
    let corrected = fuzzy::describe(frame.corrections);
    let expanded = synonyms::describe(frame.synonyms);
    if total == 0 {
        let _ = writeln!(out, "No results for {quoted}.");
        for line in [corrected, expanded].into_iter().flatten() {
            let _ = writeln!(out, "{line}");
        }
        return out;
    }
    let total_label = if total >= COUNT_LIMIT {
        format!("{total}+")
    } else {
        total.to_string()
    };
    let _ = writeln!(out, "## recall {quoted} ({shown} of {total_label} hits)\n");
    for line in [corrected, expanded].into_iter().flatten() {
        let _ = writeln!(out, "{line}\n");
    }
    if let Some(share) = frame.weak {
        let of = if frame.phrasings.len() > 1 {
            "the phrasings"
        } else {
            "the query"
        };
        let _ = writeln!(
            out,
            "Weak match: the closest result has about {:.0}% of {of}, so there may be no \
             note on this. References only; rephrase, or `kvault get <id>` to check one.\n",
            share * 100.0
        );
    }
    for (p, tier) in prepared.iter().zip(tiers) {
        if let Some(tier) = tier {
            p.render_md(*tier, &mut out);
        }
    }
    if total > shown {
        let _ = writeln!(out, "\n{} more hits omitted.", omitted_label(total, shown));
    }
    out.push_str("Fetch more: `kvault get <id>`\n");
    out
}

#[derive(Serialize)]
struct JsonOut<'a> {
    /// The first phrasing.
    query: &'a str,
    /// Every phrasing, when there are several.
    #[serde(skip_serializing_if = "Option::is_none")]
    phrasings: Option<&'a [String]>,
    budget: usize,
    total: usize,
    /// Present on a weak match: the best share of the query found.
    #[serde(skip_serializing_if = "Option::is_none")]
    weak_match: Option<f64>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    corrections: &'a [Correction],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    synonyms: &'a [Expansion],
    entries: Vec<Entry>,
    omitted: usize,
}

fn render_json(frame: &Frame<'_>, prepared: &[Prepared], tiers: &[Option<Tier>]) -> String {
    let total = frame.total;
    let entries: Vec<Entry> = prepared
        .iter()
        .zip(tiers)
        .filter_map(|(p, t)| t.map(|t| p.entry(t)))
        .collect();
    let out = JsonOut {
        query: &frame.phrasings[0],
        phrasings: (frame.phrasings.len() > 1).then_some(frame.phrasings),
        budget: frame.budget,
        total,
        weak_match: frame.weak.map(|w| (w * 100.0).round() / 100.0),
        corrections: frame.corrections,
        synonyms: frame.synonyms,
        omitted: total - entries.len(),
        entries,
    };
    serde_json::to_string_pretty(&out).map_or_else(|_| String::new(), |s| s + "\n")
}
