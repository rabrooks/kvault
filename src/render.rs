//! Output formats for `kvault search`.

use std::fmt::Write as _;
use std::time::Duration;

use serde::Serialize;

use crate::cli::SearchFormat;
use crate::error::Result;
use crate::fuzzy::{self, Correction};
use crate::get;
use crate::pack::truncate;
use crate::search::{self, Hit, Query, SearchResult};
use crate::synonyms::{self, Expansion};

/// Longest snippet line printed, in characters.
const SNIPPET_CHARS: usize = 160;

/// The line of a hit's chunk that best shows why it matched: the first
/// line containing a query term, else the first non-empty body line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Snippet {
    pub line: u32,
    pub text: String,
    pub stale: bool,
}

/// Pick a snippet for a hit. A missing or unreadable file yields `None`.
#[must_use]
pub fn snippet(h: &Hit, needles: &Needles) -> Option<Snippet> {
    let text = get::read_chunk(&h.chunk).ok()?;
    let mut fallback: Option<(u32, &str)> = None;
    // A chunk that matched only by stem has no line with a literal needle:
    // the first line sharing a stem with the query, before the first line.
    let mut by_stem: Option<(u32, &str)> = None;
    for (i, line) in text.text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let n = text.first_line + u32::try_from(i).unwrap_or(u32::MAX);
        let is_heading = trimmed.starts_with('#');
        if fallback.is_none() && !is_heading {
            fallback = Some((n, trimmed));
        }
        if is_heading {
            continue;
        }
        let lower = trimmed.to_lowercase();
        if needles.literal.iter().any(|t| lower.contains(t.as_str())) {
            return Some(Snippet {
                line: n,
                text: truncate(trimmed, SNIPPET_CHARS),
                stale: text.stale,
            });
        }
        if by_stem.is_none()
            && !needles.stems.is_empty()
            && search::alnum_runs(trimmed)
                .iter()
                .any(|w| needles.stems.contains(&fuzzy::stem(w)))
        {
            by_stem = Some((n, trimmed));
        }
    }
    by_stem.or(fallback).map(|(line, t)| Snippet {
        line,
        text: truncate(t, SNIPPET_CHARS),
        stale: text.stale,
    })
}

/// What [`snippet`] looks for in a chunk's lines: the query's words and
/// phrases as substrings, then its words' stems.
pub struct Needles {
    pub literal: Vec<String>,
    pub stems: Vec<String>,
}

impl Needles {
    #[must_use]
    pub fn of(query: &Query) -> Self {
        Self {
            literal: query.needles(),
            stems: query.stems(),
        }
    }
}

/// Render a search result in the requested format.
///
/// # Errors
/// Returns an error only if JSON serialisation fails.
pub fn render(result: &SearchResult, format: SearchFormat, explain: bool) -> Result<String> {
    let needles = Needles::of(&result.searched);
    let out = match format {
        SearchFormat::Cli => cli(result, &needles, explain),
        SearchFormat::Md => md(result, &needles),
        SearchFormat::Json => json(result, &needles)?,
        SearchFormat::Paths => {
            let mut seen = Vec::new();
            for h in &result.hits {
                if !seen.contains(&h.display_path) {
                    seen.push(h.display_path.clone());
                }
            }
            lines(seen.iter().map(String::as_str))
        }
        SearchFormat::Ids => lines(result.hits.iter().map(|h| h.chunk.id.as_str())),
    };
    Ok(out)
}

/// One item per line; nothing at all for no items, so a pipe into `xargs`
/// sees no arguments rather than an empty one.
fn lines<'a>(items: impl Iterator<Item = &'a str>) -> String {
    items.fold(String::new(), |mut out, item| {
        out.push_str(item);
        out.push('\n');
        out
    })
}

fn cli(result: &SearchResult, needles: &Needles, explain: bool) -> String {
    let mut out = String::new();
    if let Some(line) = fuzzy::describe(&result.corrections) {
        let _ = writeln!(out, "{line}");
    }
    if let Some(line) = synonyms::describe(result.synonyms()) {
        let _ = writeln!(out, "{line}");
    }
    if result.hits.is_empty() {
        out.push_str("no results\n");
    }
    for h in &result.hits {
        let c = &h.chunk;
        let _ = writeln!(
            out,
            "#{}  {:<9} {}:{}-{}  \"{}\"",
            c.id, h.root_kind, h.display_path, c.start_line, c.end_line, c.doc.title
        );
        if !c.heading_path.is_empty() {
            let _ = writeln!(out, "         {}", c.heading_path);
        }
        match snippet(h, needles) {
            Some(s) => {
                let stale = if s.stale { "  [stale]" } else { "" };
                let _ = writeln!(out, "         L{}: {}{stale}", s.line, s.text);
            }
            None => out.push_str("         [file unreadable; run `kvault index`]\n"),
        }
        if !h.siblings.is_empty() {
            let _ = writeln!(
                out,
                "         also: {}",
                h.siblings
                    .iter()
                    .map(|s| format!("#{s}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
        }
        if explain {
            let _ = writeln!(out, "         {}", explain_line(h));
        }
    }
    if explain {
        let _ = writeln!(
            out,
            "query: {}\nstreams: {}\ncandidates: {}",
            result
                .searched
                .fts_loose()
                .unwrap_or_else(|| result.searched.raw.clone()),
            result
                .timings
                .iter()
                .map(|(n, d)| format!("{n} {}", ms(*d)))
                .collect::<Vec<_>>()
                .join(", "),
            result.candidates
        );
    }
    out
}

fn explain_line(h: &Hit) -> String {
    let parts: Vec<String> = h
        .explain
        .streams
        .iter()
        .map(|s| format!("{}#{} ({:.2})", s.stream, s.rank, s.raw))
        .collect();
    let demoted = h
        .explain
        .demoted
        .map(|f| format!(" (demoted ×{f:.2})"))
        .unwrap_or_default();
    let capped = h
        .explain
        .index_cap
        .as_ref()
        .map(|c| {
            format!(
                " (index, capped from {:.4} below #{})",
                c.rrf_before, c.below
            )
        })
        .unwrap_or_default();
    format!(
        "{}  rrf {:.4}{capped} × auth {:.2}{demoted} = {:.4}",
        parts.join("  "),
        h.explain.rrf,
        h.explain.authority,
        h.score
    )
}

fn ms(d: Duration) -> String {
    format!("{:.1}ms", d.as_secs_f64() * 1000.0)
}

fn md(result: &SearchResult, needles: &Needles) -> String {
    let mut out = String::new();
    if let Some(line) = fuzzy::describe(&result.corrections) {
        let _ = writeln!(out, "{line}\n");
    }
    if let Some(line) = synonyms::describe(result.synonyms()) {
        let _ = writeln!(out, "{line}\n");
    }
    if result.hits.is_empty() {
        out.push_str("No results.\n");
    }
    for h in &result.hits {
        let c = &h.chunk;
        let heading = if c.heading_path.is_empty() {
            String::new()
        } else {
            format!(" › {}", c.heading_path)
        };
        let _ = writeln!(
            out,
            "- #{} `{}:{}-{}` **{}**{heading}",
            c.id, h.display_path, c.start_line, c.end_line, c.doc.title
        );
        if let Some(s) = snippet(h, needles) {
            let _ = writeln!(out, "  {}", s.text);
        }
    }
    out
}

#[derive(Serialize)]
struct JsonHit<'a> {
    #[serde(flatten)]
    hit: &'a Hit,
    snippet: Option<Snippet>,
}

#[derive(Serialize)]
struct JsonOut<'a> {
    query: &'a crate::search::Query,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    corrections: &'a [Correction],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    synonyms: &'a [Expansion],
    hits: Vec<JsonHit<'a>>,
    candidates: usize,
    timings_ms: Vec<(String, f64)>,
}

fn json(result: &SearchResult, needles: &Needles) -> Result<String> {
    let out = JsonOut {
        query: &result.query,
        corrections: &result.corrections,
        synonyms: result.synonyms(),
        hits: result
            .hits
            .iter()
            .map(|h| JsonHit {
                hit: h,
                snippet: snippet(h, needles),
            })
            .collect(),
        candidates: result.candidates,
        timings_ms: result
            .timings
            .iter()
            .map(|(n, d)| (n.clone(), d.as_secs_f64() * 1000.0))
            .collect(),
    };
    Ok(serde_json::to_string_pretty(&out).map_err(|e| anyhow::anyhow!(e))? + "\n")
}
