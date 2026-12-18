//! Search: query parsing, retrieval streams, reciprocal rank fusion, explain.
//!
//! The agent writes the query; the only expansion is by stems, typo
//! corrections and synonym groups people wrote (see [`crate::fuzzy`] and
//! [`crate::synonyms`]). Bare words are
//! OR-joined and prefix-matched, `"quoted"` words are a phrase, `-word`
//! excludes, `tag:x` filters, and `lex: ...` passes raw `FTS5` syntax through.
//!
//! Streams run independently and each may return nothing:
//!
//! | stream | source | weight |
//! |---|---|---|
//! | `strict` | `FTS5` bm25, every positive unit required | 2.0 |
//! | `fts` | `FTS5` bm25, any positive unit | 1.0 |
//! | `stem` | `FTS5` bm25 over word stems, every positive unit required | 1.0 |
//! | `synonym` | `FTS5` bm25 over stems (literal when a word is quoted), every positive unit required, at least one through a synonym | 0.25 |
//! | `title` | every positive unit appears in `docs.title` or an alias | 1.0 |
//! | `tags` | query words that equal a tag | 1.0 |
//! | `browse` | filter-only queries (`tag:x` alone): newest documents first | 1.0 |
//!
//! Exclusions (`-word`, `-tag:x`, `NOT` in a `lex:` query) apply to every
//! stream: a chunk matching an excluded unit is never a candidate, and an
//! excluded tag removes the document.
//!
//! Fusion is reciprocal rank fusion (`k = 60`). A chunk of a memory root's
//! `MEMORY.md` is then capped just below the best fact file it links to
//! that is also a candidate (see [`INDEX_FILE`]). Then comes a bounded authority
//! multiplier from the root weight, `pinned` frontmatter, and the root's
//! demotion globs (`archive/` by default). Results are one
//! chunk per document unless `per_chunk` is set.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{ToSql, params_from_iter};
use serde::Serialize;

use crate::error::{Error, Result};
use crate::fuzzy::{Correction, Corrector};
use crate::get::{CHUNK_REF_COLUMNS, ChunkRef, DocRef, chunk_ref_from_row};
use crate::store::Store;
use crate::synonyms::Synonyms;

/// Reciprocal rank fusion constant.
pub const RRF_K: f64 = 60.0;
/// Rows fetched from each stream before fusion.
const CANDIDATES: usize = 200;
/// `bm25()` column weights: title, `heading_path`, body, path.
const BM25_WEIGHTS: &str = "4.0, 2.5, 1.0, 1.5";
/// Weight of the stem stream, equal to the any-term literal stream. On the
/// bench 0.75 and 0.5 each moved one inflected query off the top place, and
/// the literal streams' own contributions already favour the literal words.
const STEM_WEIGHT: f64 = 1.0;
/// The same weights for `chunks_stem`, which has no path column.
const STEM_BM25_WEIGHTS: &str = "4.0, 2.5, 1.0";
/// Authority multiplier bounds. Under RRF with `k = 60`, rank 1 and rank 10
/// differ by about 15%, so a multiplier band wider than that lets a root's
/// weight outvote the text ranking entirely (measured on the bench: a 1.5x
/// band pushed a bm25 #1 hit to position 7). The band is kept to a few ranks.
const AUTHORITY_MIN: f64 = 0.85;
const AUTHORITY_MAX: f64 = 1.15;
/// How much of `roots.weight - 1` reaches the multiplier.
const AUTHORITY_DAMPING: f64 = 0.25;
const PINNED_BONUS: f64 = 1.05;
/// A memory root's index file: one pointer line per fact file, each with a
/// hook that repeats the fact's vocabulary. A chunk of it holds the union of
/// a dozen facts' terms, so it matches nearly any query (often every term,
/// which earns the 2.0-weighted strict stream) while the answer is in the
/// linked file. A ranking signal that large cannot be corrected inside the
/// authority band, so the rule is structural instead: a pointer line never
/// outranks its target. Only links on lines that contain a query term
/// count, since one chunk points at a dozen facts and an unrelated one can
/// be a weak candidate. A chunk whose matching lines link to a candidate is
/// capped just below the best of them; otherwise it keeps its score,
/// because it may be the only route to the fact.
pub const INDEX_FILE: &str = "MEMORY.md";
/// A capped pointer's fused score as a fraction of its target's. Pointer
/// and target share a root and so an authority, so any ratio below 1 keeps
/// the pointer directly beneath the target.
const INDEX_CAP_RATIO: f64 = 0.99;
/// Weight of the synonym stream, a quarter of the any-term literal stream.
/// The stream ranks only notes that hold the query through a synonym, which
/// then compete with notes holding some of the words as typed. On a real
/// corpus with two dozen groups, 0.25 and 0.1 did best; 0.5 and 1.0 let
/// notes matching a broad group outrank the right note. See
/// [`crate::synonyms`].
const SYNONYM_WEIGHT: f64 = 0.25;
/// Words at least this long are prefix-matched (`word*`).
pub(crate) const PREFIX_MIN_LEN: usize = 3;
/// Sibling chunk ids listed per document hit.
const MAX_SIBLINGS: usize = 5;
/// Hex digits of the chunk hash printed as its id. Eight digits are 32
/// bits: two chunks share an id with about 1% probability at 10k chunks and
/// more likely than not past 80k, so `get` reports an ambiguous id instead
/// of guessing (see [`crate::get::chunk_by_id`]).
const SHORT_ID_LEN: usize = 8;

/// Common English words dropped from bare queries. Kept when quoted, when
/// part of a phrase, or when nothing else remains.
const STOPWORDS: &[&str] = &[
    "a", "about", "an", "and", "are", "as", "at", "be", "but", "by", "can", "did", "do", "does",
    "for", "from", "had", "has", "have", "he", "her", "his", "how", "i", "if", "in", "into", "is",
    "it", "its", "just", "me", "my", "no", "nor", "not", "of", "on", "or", "our", "she", "so",
    "some", "than", "that", "the", "their", "them", "then", "there", "these", "they", "this", "to",
    "too", "up", "us", "was", "we", "were", "what", "when", "where", "which", "who", "why", "will",
    "with", "would", "you", "your",
];

/// Filters applied to every stream.
#[derive(Debug, Clone, Default)]
pub struct SearchOptions {
    pub limit: usize,
    pub project: Option<String>,
    pub root: Option<PathBuf>,
    /// Root kind or frontmatter kind.
    pub kind: Option<String>,
    /// Every listed tag must be present on the document.
    pub tags: Vec<String>,
    /// Glob over the relative path or the absolute path.
    pub path: Option<String>,
    /// `30d`, `2w`, `12h`, or a date.
    pub since: Option<String>,
    /// Frontmatter conditions, all of which must hold.
    pub conditions: Vec<crate::fields::Condition>,
    /// Return every matching chunk instead of the best chunk per document.
    pub per_chunk: bool,
}

/// One positive or negative search unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Unit {
    /// A single word; `prefix` means `word*`. `quoted` records that it was
    /// typed in quotes (or, in a `lex:` query, without a `*`): exact by
    /// request, never stemmed or expanded.
    Term {
        word: String,
        prefix: bool,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        quoted: bool,
    },
    /// Consecutive words, from quotes (`quoted`) or a compound token like
    /// `src/lib.rs`.
    Phrase { words: Vec<String>, quoted: bool },
    /// A typed word that matched nothing, replaced by the indexed words
    /// nearest to it (see [`crate::fuzzy`]); any of them matches.
    AnyOf { typed: String, words: Vec<String> },
}

impl Unit {
    fn fts(&self) -> String {
        match self {
            Self::Term {
                word, prefix: true, ..
            } => format!("\"{word}\"*"),
            Self::Term {
                word,
                prefix: false,
                ..
            } => format!("\"{word}\""),
            Self::Phrase { words, .. } => format!("\"{}\"", words.join(" ")),
            Self::AnyOf { words, .. } => any_of(words.iter().map(|w| format!("\"{w}\""))),
        }
    }

    /// Quoted text: exact by request.
    pub(crate) fn is_quoted(&self) -> bool {
        match self {
            Self::Term { quoted, .. } | Self::Phrase { quoted, .. } => *quoted,
            Self::AnyOf { .. } => false,
        }
    }

    /// The unit with each word reduced to its stem and never prefix-matched
    /// (the stem already stands for every ending), to test against stems.
    /// `None` for quoted text, which must match as typed.
    fn stemmed(&self) -> Option<Self> {
        if self.is_quoted() {
            return None;
        }
        let stem_all = |words: &[String]| words.iter().map(|w| crate::fuzzy::stem(w)).collect();
        Some(match self {
            Self::Term { word, .. } => Self::Term {
                word: crate::fuzzy::stem(word),
                prefix: false,
                quoted: false,
            },
            Self::Phrase { words, .. } => Self::Phrase {
                words: stem_all(words),
                quoted: false,
            },
            Self::AnyOf { typed, words } => Self::AnyOf {
                typed: typed.clone(),
                words: stem_all(words),
            },
        })
    }

    /// The unit as an expression over `chunks_stem`; `None` for quoted text.
    fn stem_fts(&self) -> Option<String> {
        self.stemmed().map(|u| u.fts())
    }

    /// Whether the unit occurs in `runs`, literally or by stem: `stems` are
    /// the stems of `runs`. What the literal and stem streams together match.
    fn in_runs_or_stems(&self, runs: &[String], stems: &[String]) -> bool {
        self.in_runs(runs) || self.stemmed().is_some_and(|u| u.in_runs(stems))
    }

    /// Whether the unit occurs in `runs`, the lowercase alphanumeric runs of
    /// some text: a term as a whole run (or the start of one when `prefix`),
    /// a phrase as consecutive runs. The same test `FTS5` applies.
    fn in_runs(&self, runs: &[String]) -> bool {
        match self {
            Self::Term { word, prefix, .. } => runs
                .iter()
                .any(|r| r == word || (*prefix && r.starts_with(word.as_str()))),
            Self::Phrase { words, .. } => {
                !words.is_empty()
                    && runs
                        .windows(words.len())
                        .any(|w| w.iter().zip(words).all(|(a, b)| a == b))
            }
            Self::AnyOf { words, .. } => runs.iter().any(|r| words.contains(r)),
        }
    }

    /// The unit as a case-insensitive substring to look for in text.
    fn needle(&self) -> String {
        match self {
            Self::Term { word, .. } => word.clone(),
            Self::Phrase { words, .. } => words.join(" "),
            Self::AnyOf { words, .. } => words.first().cloned().unwrap_or_default(),
        }
    }
}

/// `FTS5` alternatives: one bare, several as a parenthesised `OR`.
fn any_of(alternatives: impl Iterator<Item = String>) -> String {
    let parts: Vec<String> = alternatives.collect();
    if parts.len() == 1 {
        parts.into_iter().next().unwrap_or_default()
    } else {
        format!("({})", parts.join(" OR "))
    }
}

/// A parsed query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Query {
    pub raw: String,
    pub positive: Vec<Unit>,
    pub negative: Vec<Unit>,
    /// Inline `tag:x` filters.
    pub tags: Vec<String>,
    /// Inline `-tag:x` filters.
    pub excluded_tags: Vec<String>,
    /// Raw `FTS5` expression from a `lex:` query, passed through untouched.
    pub lexical: Option<String>,
    /// Runs of positive units that name a synonym group, set by the search
    /// (never by [`Query::parse`]); see [`crate::synonyms`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub synonyms: Vec<crate::synonyms::Expansion>,
}

impl Query {
    /// Parse the agent-authored query string.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        let mut q = Self {
            raw: raw.to_owned(),
            ..Self::default()
        };
        let trimmed = raw.trim();
        if let Some(rest) = strip_prefix_ci(trimmed, "lex:") {
            q.lexical = Some(rest.trim().to_owned());
            // Units for highlighting, the title/tag streams, and exclusion.
            (q.positive, q.negative) = lex_units(rest);
            return q;
        }

        let mut dropped: Vec<Unit> = Vec::new();
        for tok in scan(trimmed) {
            if !tok.quoted
                && let Some(tag) = strip_prefix_ci(&tok.text, "tag:")
            {
                let tag = tag.trim().to_lowercase();
                if !tag.is_empty() {
                    if tok.negated {
                        q.excluded_tags.push(tag);
                    } else {
                        q.tags.push(tag);
                    }
                }
                continue;
            }
            let words = alnum_runs(&tok.text);
            let unit = match words.len() {
                0 => continue,
                1 => {
                    let word = words.into_iter().next().unwrap_or_default();
                    if !tok.quoted && !tok.negated && is_stopword(&word) {
                        // Searched only when nothing else remains, and
                        // then exactly: a stopword's stem matches too much.
                        dropped.push(Unit::Term {
                            quoted: word.chars().count() >= PREFIX_MIN_LEN,
                            word,
                            prefix: false,
                        });
                        continue;
                    }
                    Unit::Term {
                        prefix: !tok.quoted && word.chars().count() >= PREFIX_MIN_LEN,
                        word,
                        quoted: tok.quoted,
                    }
                }
                _ => Unit::Phrase {
                    words,
                    quoted: tok.quoted,
                },
            };
            if tok.negated {
                q.negative.push(unit);
            } else {
                q.positive.push(unit);
            }
        }
        if q.positive.is_empty() {
            q.positive = dropped;
        }
        q
    }

    /// True when nothing can be searched for or filtered on.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.filter_only() && self.tags.is_empty() && self.excluded_tags.is_empty()
    }

    /// True when the query has filters but no text to rank by.
    #[must_use]
    pub fn filter_only(&self) -> bool {
        self.lexical.as_deref().is_none_or(str::is_empty) && self.positive.is_empty()
    }

    /// Lowercase words of every positive unit, for highlighting.
    #[must_use]
    pub fn words(&self) -> Vec<String> {
        let mut out = Vec::new();
        for u in &self.positive {
            match u {
                Unit::Term { word, .. } => out.push(word.clone()),
                Unit::Phrase { words: ws, .. } | Unit::AnyOf { words: ws, .. } => {
                    out.extend(ws.iter().cloned());
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Words to look up as tags: as [`Query::words`], but a correction
    /// contributes only its nearest word. Documents are ranked by how many
    /// tags match, and one typed word must not count as several.
    #[must_use]
    pub fn tag_words(&self) -> Vec<String> {
        let mut out = Vec::new();
        for u in &self.positive {
            match u {
                Unit::Term { word, .. } => out.push(word.clone()),
                Unit::Phrase { words, .. } => out.extend(words.iter().cloned()),
                Unit::AnyOf { words, .. } => out.extend(words.first().cloned()),
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Stems of the words of every positive unit not quoted, for picking a
    /// snippet line in a chunk that matched only by stem.
    #[must_use]
    pub fn stems(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for u in self.positive.iter().filter_map(Unit::stemmed) {
            match u {
                Unit::Term { word, .. } => out.push(word),
                Unit::Phrase { words, .. } | Unit::AnyOf { words, .. } => out.extend(words),
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Substrings to look for when picking a snippet line.
    #[must_use]
    pub fn needles(&self) -> Vec<String> {
        let mut seen: HashSet<String> = HashSet::new();
        self.positive
            .iter()
            .map(Unit::needle)
            .chain(self.words())
            .filter(|n| !n.is_empty() && seen.insert(n.clone()))
            .collect()
    }

    /// `FTS5` expression matching any negative unit, for excluding chunks
    /// from the streams that do not run through `FTS5` themselves.
    #[must_use]
    pub fn fts_exclude(&self) -> Option<String> {
        if self.negative.is_empty() {
            return None;
        }
        let neg: Vec<String> = self.negative.iter().map(Unit::fts).collect();
        Some(format!("({})", neg.join(" OR ")))
    }

    /// `FTS5` expression matching any positive unit.
    #[must_use]
    pub fn fts_loose(&self) -> Option<String> {
        if let Some(lex) = &self.lexical {
            return Some(lex.clone());
        }
        self.join_fts(" OR ")
    }

    /// `FTS5` expression requiring every positive unit; `None` unless there
    /// are at least two, since it would equal the loose query.
    #[must_use]
    pub fn fts_strict(&self) -> Option<String> {
        if self.lexical.is_some() || self.positive.len() < 2 {
            return None;
        }
        self.join_fts(" AND ")
    }

    /// Expression over `chunks_stem` requiring every positive unit's stems.
    /// Exclusions are left to the caller: they name literal words, which the
    /// stem table does not hold. `None` for a `lex:` query or one with a
    /// quoted word, both exact by request.
    #[must_use]
    pub fn fts_stem(&self) -> Option<String> {
        if self.lexical.is_some() || self.positive.is_empty() {
            return None;
        }
        let pos: Vec<String> = self
            .positive
            .iter()
            .map(Unit::stem_fts)
            .collect::<Option<_>>()?;
        Some(format!("({})", pos.join(" AND ")))
    }

    /// Expression for chunks that hold the query only through a synonym:
    /// every positive unit required, at least one run naming a synonym
    /// group matched by another member, and the other runs by any member,
    /// the typed one included. A chunk holding every word as typed is left
    /// to the literal and stem streams, so this stream adds notes rather
    /// than counting those again. Over `chunks_stem` (`stems`), every word
    /// as its stem, so `approval` still finds "approved" beside a synonym;
    /// `None` there when a unit is quoted, which only the literal form can
    /// match. Exclusions are left to the caller in the stem form, as for
    /// [`Query::fts_stem`]. `None` when nothing was expanded.
    #[must_use]
    pub fn fts_synonym(&self, stems: bool) -> Option<String> {
        if self.synonyms.is_empty() || self.lexical.is_some() {
            return None;
        }
        let unit_fts = |u: &Unit| if stems { u.stem_fts() } else { Some(u.fts()) };
        let mut alternatives = Vec::new();
        for through in &self.synonyms {
            let mut parts = Vec::new();
            let mut i = 0;
            while i < self.positive.len() {
                if let Some(e) = self.synonyms.iter().find(|e| e.start == i) {
                    let synonyms = e.fts(stems).into_iter();
                    if std::ptr::eq(e, through) {
                        parts.push(any_of(synonyms));
                    } else {
                        let run: Vec<String> = self.positive
                            [e.start..e.end.min(self.positive.len())]
                            .iter()
                            .map(unit_fts)
                            .collect::<Option<_>>()?;
                        let typed = if run.len() == 1 {
                            run.join("")
                        } else {
                            format!("({})", run.join(" AND "))
                        };
                        parts.push(any_of(std::iter::once(typed).chain(synonyms)));
                    }
                    i = e.end.max(i + 1);
                } else {
                    parts.push(unit_fts(&self.positive[i])?);
                    i += 1;
                }
            }
            alternatives.push(format!("({})", parts.join(" AND ")));
        }
        let mut expr = any_of(alternatives.into_iter());
        if !stems && let Some(neg) = self.fts_exclude() {
            expr = format!("{expr} NOT {neg}");
        }
        Some(expr)
    }

    /// The expansion positive unit `i` belongs to, if any.
    fn expansion_of(&self, i: usize) -> Option<&crate::synonyms::Expansion> {
        self.synonyms.iter().find(|e| (e.start..e.end).contains(&i))
    }

    fn join_fts(&self, op: &str) -> Option<String> {
        if self.positive.is_empty() {
            return None;
        }
        let pos: Vec<String> = self.positive.iter().map(Unit::fts).collect();
        let mut expr = format!("({})", pos.join(op));
        if !self.negative.is_empty() {
            let neg: Vec<String> = self.negative.iter().map(Unit::fts).collect();
            expr = format!("{expr} NOT ({})", neg.join(" OR "));
        }
        Some(expr)
    }
}

struct RawToken {
    text: String,
    quoted: bool,
    negated: bool,
}

/// Split on whitespace, honouring double quotes and a leading `-`.
///
/// A `-` excludes only when a word of two or more letters or digits, or a
/// quoted phrase, follows it directly. Queries are often pasted commands, and
/// `--release`, `-s` or `-1` name the thing asked about: they stay positive.
fn scan(s: &str) -> Vec<RawToken> {
    let mut out = Vec::new();
    let mut chars = s.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        let mut negated = false;
        if c == '-' {
            let mut ahead = chars.clone();
            ahead.next();
            match ahead.peek() {
                Some(&n) if n == '"' || n.is_alphanumeric() => {
                    chars.next();
                    negated = true;
                }
                // `--flag`: punctuation in front of a positive word.
                Some(n) if !n.is_whitespace() => {}
                // A dash on its own.
                _ => {
                    chars.next();
                    continue;
                }
            }
        }
        let mut quoted = false;
        let mut text = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            quoted = true;
            for n in chars.by_ref() {
                if n == '"' {
                    break;
                }
                text.push(n);
            }
        } else {
            while let Some(&n) = chars.peek() {
                if n.is_whitespace() {
                    break;
                }
                text.push(n);
                chars.next();
            }
        }
        // `-s`, `-1`: a flag or a number, not an exclusion.
        if negated && !quoted && text.chars().filter(|c| c.is_alphanumeric()).count() < 2 {
            negated = false;
        }
        out.push(RawToken {
            text,
            quoted,
            negated,
        });
    }
    out
}

/// Lowercase alphanumeric runs, the same units the `unicode61` tokenizer
/// produces, so `DEC-0054` and `src/lib.rs` become phrases of their parts.
pub(crate) fn alnum_runs(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|p| !p.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Positive and negative units of a raw `FTS5` expression: operators, column
/// filters and `NEAR` distances are syntax, not words, and the unit after a
/// `NOT` is an exclusion. Approximate on purpose; the expression itself is
/// what `FTS5` evaluates.
fn lex_units(expr: &str) -> (Vec<Unit>, Vec<Unit>) {
    let mut positive = Vec::new();
    let mut negative = Vec::new();
    let mut negate_next = false;
    let mut in_column_set = false;
    for tok in scan(expr) {
        if !tok.quoted {
            match tok.text.trim_matches(|c| c == '(' || c == ')') {
                "AND" | "OR" => continue,
                "NOT" => {
                    negate_next = true;
                    continue;
                }
                _ => {}
            }
        }
        let text = if tok.quoted {
            tok.text.as_str()
        } else {
            // `col:word`, `{col col}:word`, `NEAR(a b, 3)`, `^first`.
            let t = tok.text.as_str();
            if t.starts_with('{') {
                in_column_set = true;
            }
            let t = if in_column_set {
                let Some((_, w)) = t.split_once("}:") else {
                    continue;
                };
                in_column_set = false;
                w
            } else {
                t.rsplit_once(':').map_or(t, |(_, w)| w)
            };
            t.strip_prefix("NEAR(").unwrap_or(t)
        };
        let prefix = !tok.quoted && text.ends_with('*');
        let words = alnum_runs(text);
        let unit = match words.len() {
            0 => continue,
            1 if words[0].chars().all(|c| c.is_ascii_digit()) => continue,
            1 => {
                let word = words.into_iter().next().unwrap_or_default();
                Unit::Term {
                    quoted: tok.quoted || (!prefix && word.chars().count() >= PREFIX_MIN_LEN),
                    word,
                    prefix,
                }
            }
            _ => Unit::Phrase {
                words,
                quoted: tok.quoted,
            },
        };
        if std::mem::take(&mut negate_next) {
            negative.push(unit);
        } else {
            positive.push(unit);
        }
    }
    (positive, negative)
}

/// Whether a query drops `w` (lowercase) as a stopword.
#[must_use]
pub fn is_stopword(w: &str) -> bool {
    STOPWORDS.contains(&w)
}

/// How many chunks contain `word`, matched the way a bare query word is
/// (prefix-matched from [`PREFIX_MIN_LEN`] characters, or by its stem), and
/// how many chunks there are. `None` for a word a query would not search for.
///
/// # Errors
/// Returns an error if the index cannot be queried.
pub fn chunks_containing(store: &Store, word: &str) -> Result<Option<(i64, i64)>> {
    let query = Query::parse(word);
    let [unit] = query.positive.as_slice() else {
        return Ok(None);
    };
    let conn = store.conn();
    let total = conn
        .prepare_cached("SELECT COUNT(*) FROM chunks")?
        .query_row([], |r| r.get::<_, i64>(0))?;
    Ok(Some((chunks_matching(store, unit)?, total)))
}

/// How many chunks contain `unit`, literally or by its stems, the way a
/// search matches it.
///
/// # Errors
/// Returns an error if the index cannot be queried.
pub fn chunks_matching(store: &Store, unit: &Unit) -> Result<i64> {
    let (matching, exprs) = unit_matching(unit, false);
    store
        .conn()
        .prepare_cached(&format!("SELECT COUNT(*) FROM ({matching})"))
        .map_err(fts_error)?
        .query_row(params_from_iter(&exprs), |r| r.get::<_, i64>(0))
        .map_err(fts_error)
}

/// How many chunks contain any synonym of an expansion, literally or by
/// stem.
///
/// # Errors
/// Returns an error if the index cannot be queried.
pub fn chunks_with_synonyms(store: &Store, expansion: &crate::synonyms::Expansion) -> Result<i64> {
    let (matching, exprs) = synonym_matching(expansion, 1);
    store
        .conn()
        .prepare_cached(&format!("SELECT COUNT(*) FROM ({matching})"))
        .map_err(fts_error)?
        .query_row(params_from_iter(&exprs), |r| r.get::<_, i64>(0))
        .map_err(fts_error)
}

/// SQL selecting the rowids of chunks holding any synonym of `expansion`,
/// literally or by stem, its parameters numbered from `first`, with the
/// expressions to bind.
fn synonym_matching(expansion: &crate::synonyms::Expansion, first: usize) -> (String, Vec<String>) {
    (
        format!(
            "SELECT rowid FROM chunks_fts WHERE chunks_fts MATCH ?{first}
             UNION SELECT rowid FROM chunks_stem WHERE chunks_stem MATCH ?{}",
            first + 1
        ),
        vec![
            any_of(expansion.fts(false).into_iter()),
            any_of(expansion.fts(true).into_iter()),
        ],
    )
}

/// SQL selecting the rowids of chunks that contain `unit`, literally or by
/// its stems, with the expressions to bind. Quoted text, and every unit of
/// a `lex:` query (`exact`), matches literally only.
fn unit_matching(unit: &Unit, exact: bool) -> (&'static str, Vec<String>) {
    match unit.stem_fts().filter(|_| !exact) {
        Some(stem) => (
            "SELECT rowid FROM chunks_fts WHERE chunks_fts MATCH ?1
             UNION SELECT rowid FROM chunks_stem WHERE chunks_stem MATCH ?2",
            vec![unit.fts(), stem],
        ),
        None => (
            "SELECT rowid FROM chunks_fts WHERE chunks_fts MATCH ?1",
            vec![unit.fts()],
        ),
    }
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

/// Where a hit ranked in one stream.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StreamRank {
    pub stream: &'static str,
    /// 1-based rank within the stream.
    pub rank: usize,
    /// Stream-native score (`bm25` for the FTS streams, match count otherwise).
    pub raw: f64,
    /// Contribution to the fused score: `weight / (k + rank)`.
    pub contribution: f64,
}

/// Why a hit scored what it did.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Explain {
    pub streams: Vec<StreamRank>,
    pub rrf: f64,
    pub authority: f64,
    /// The demotion factor folded into `authority`, when a root's `demote`
    /// glob matched this document.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub demoted: Option<f64>,
    /// Set when this is an index (`MEMORY.md`) chunk capped below a linked
    /// candidate; `rrf` is the capped value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_cap: Option<IndexCap>,
}

/// Why an index chunk scored below its own stream ranks.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct IndexCap {
    /// Short id of the linked chunk it was capped below.
    pub below: String,
    /// The fused score before the cap.
    pub rrf_before: f64,
}

/// A ranked hit at chunk granularity, with enough document context to print.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Hit {
    #[serde(flatten)]
    pub chunk: ChunkRef,
    pub root_kind: String,
    /// `[project/]<root dir name>/<rel_path>`, what the CLI prints.
    pub display_path: String,
    pub tokens: i64,
    pub updated: Option<String>,
    pub score: f64,
    /// Other chunks of the same document that also matched, best first.
    pub siblings: Vec<String>,
    pub explain: Explain,
}

impl Hit {
    /// The document this chunk belongs to.
    #[must_use]
    pub fn doc(&self) -> &DocRef {
        &self.chunk.doc
    }
}

/// Everything a search produced.
#[derive(Debug, Clone, Serialize)]
pub struct SearchResult {
    /// The query as typed.
    pub query: Query,
    /// The query as searched: typed words that matched nothing replaced by
    /// their corrections. Score and highlight hits against this one.
    pub searched: Query,
    /// Typed words that matched nothing and what was searched instead.
    pub corrections: Vec<Correction>,
    pub hits: Vec<Hit>,
    /// Per-stream wall time, in the order the streams ran.
    pub timings: Vec<(String, Duration)>,
    /// Distinct chunks seen across all streams before cutting to `limit`.
    pub candidates: usize,
}

/// For each chunk, the share of the query it contains: its positive units
/// (words and phrases) found anywhere in the chunk's indexed text, each
/// weighted by how rare it is, so missing `the` costs little and missing
/// the one distinctive word costs a lot. In `[0, 1]`.
///
/// `None` when the share says nothing: fewer than two units (one word is
/// either there or the chunk would not have matched) or a raw `lex:`
/// expression.
///
/// # Errors
/// Returns an error if the index cannot be queried.
pub fn coverage(store: &Store, query: &Query, chunk_ids: &[i64]) -> Result<Option<Vec<f64>>> {
    if query.positive.len() < 2 {
        return Ok(None);
    }
    coverage_of_any(store, query, chunk_ids)
}

/// [`coverage`] for chunks another query may have found, where even one
/// word is a fair share to measure: the chunk may not contain it. `None`
/// only for a raw `lex:` expression, no positive units, or no chunks.
///
/// # Errors
/// Returns an error if the index cannot be queried.
pub fn coverage_of_any(
    store: &Store,
    query: &Query,
    chunk_ids: &[i64],
) -> Result<Option<Vec<f64>>> {
    if query.lexical.is_some() || query.positive.is_empty() || chunk_ids.is_empty() {
        return Ok(None);
    }
    let conn = store.conn();
    #[allow(clippy::cast_precision_loss)]
    let total = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get::<_, i64>(0))? as f64;
    let ids = chunk_ids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    // A unit is in a chunk when its words are, literally or by stem: the
    // stem stream can rank a chunk that holds only `run` for `running`, and
    // that chunk does contain what was asked.
    let mut found = vec![0.0; chunk_ids.len()];
    let mut all = 0.0;
    for (i, unit) in query.positive.iter().enumerate() {
        // A unit naming a synonym group is found where any member is: a
        // note that answers with the other name does contain what was asked.
        let (matching, mut exprs) = unit_matching(unit, query.lexical.is_some());
        let matching = match query.expansion_of(i) {
            Some(e) => {
                let (syn, syn_exprs) = synonym_matching(e, exprs.len() + 1);
                exprs.extend(syn_exprs);
                format!("{matching} UNION {syn}")
            }
            None => matching.to_owned(),
        };
        #[allow(clippy::cast_precision_loss)]
        let containing = conn
            .prepare_cached(&format!("SELECT COUNT(*) FROM ({matching})"))
            .map_err(fts_error)?
            .query_row(params_from_iter(&exprs), |r| r.get::<_, i64>(0))
            .map_err(fts_error)? as f64;
        let weight = (1.0 + total / (1.0 + containing)).ln();
        all += weight;
        let mut among = conn
            .prepare(&format!(
                "SELECT rowid FROM ({matching}) WHERE rowid IN ({ids})"
            ))
            .map_err(fts_error)?;
        let rows = among
            .query_map(params_from_iter(&exprs), |r| r.get::<_, i64>(0))
            .map_err(fts_error)?;
        for id in rows {
            let id = id.map_err(fts_error)?;
            if let Some(i) = chunk_ids.iter().position(|c| *c == id) {
                found[i] += weight;
            }
        }
    }
    Ok((all > 0.0).then(|| found.into_iter().map(|f| f / all).collect()))
}

/// `[project/]<root dir name>/<rel_path>`.
#[must_use]
pub fn display_path(root_path: &str, project: Option<&str>, rel_path: &str) -> String {
    let base = Path::new(root_path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    match project {
        Some(p) => format!("{p}/{base}/{rel_path}"),
        None => format!("{base}/{rel_path}"),
    }
}

/// Short chunk id: a prefix of its `BLAKE3`.
#[must_use]
pub fn short_id(blake3: &str) -> String {
    blake3.get(..SHORT_ID_LEN).unwrap_or(blake3).to_owned()
}

/// SQL fragment and parameters restricting `docs d` / `roots r` rows.
struct Filter {
    sql: String,
    params: Vec<Box<dyn ToSql>>,
}

impl Filter {
    fn build(store: &Store, opts: &SearchOptions, query: &Query) -> Result<Self> {
        let mut sql = String::new();
        let mut params: Vec<Box<dyn ToSql>> = Vec::new();
        if let Some(p) = &opts.project {
            sql.push_str(" AND r.project = ?");
            params.push(Box::new(store.canonical_project(p)?));
        }
        if let Some(root) = &opts.root {
            // Roots are stored without a trailing separator.
            let normalized: PathBuf = root.components().collect();
            sql.push_str(" AND r.path = ?");
            params.push(Box::new(normalized.to_string_lossy().into_owned()));
        }
        if let Some(k) = &opts.kind {
            sql.push_str(" AND (r.kind = ? OR d.kind = ?)");
            params.push(Box::new(k.clone()));
            params.push(Box::new(k.clone()));
        } else {
            // A synonyms note lists words, each group a line of them, so it
            // would match every query its groups expand. It is read through
            // `kvault synonyms`, or found with `--kind synonyms`.
            sql.push_str(" AND (d.kind IS NULL OR lower(d.kind) != ?)");
            params.push(Box::new(crate::markdown::SYNONYMS_KIND));
        }
        for tag in opts.tags.iter().chain(&query.tags) {
            sql.push_str(" AND d.id IN (SELECT doc_id FROM tags WHERE tag = ?)");
            params.push(Box::new(tag.to_lowercase()));
        }
        for tag in &query.excluded_tags {
            sql.push_str(" AND d.id NOT IN (SELECT doc_id FROM tags WHERE tag = ?)");
            params.push(Box::new(tag.clone()));
        }
        if let Some(glob) = &opts.path {
            sql.push_str(" AND (d.rel_path GLOB ? OR (r.path || '/' || d.rel_path) GLOB ?)");
            params.push(Box::new(glob.clone()));
            params.push(Box::new(glob.clone()));
        }
        if let Some(since) = &opts.since {
            let cutoff = parse_since(since)
                .ok_or_else(|| Error::Other(anyhow::anyhow!("cannot parse --since {since:?}")))?;
            sql.push_str(" AND d.updated >= ?");
            params.push(Box::new(cutoff));
        }
        for condition in &opts.conditions {
            condition.push_sql(&mut sql, &mut params);
        }
        Ok(Self { sql, params })
    }
}

/// `30d`, `2w`, `12h`, `3m` (months of 30 days), or any date form the
/// indexer accepts. Returns an `RFC 3339` UTC cutoff.
#[must_use]
pub fn parse_since(s: &str) -> Option<String> {
    let s = s.trim();
    if let Some((num, unit)) = s
        .char_indices()
        .find(|(_, c)| !c.is_ascii_digit())
        .map(|(i, _)| s.split_at(i))
        && !num.is_empty()
    {
        let n: i64 = num.parse().ok()?;
        let per_unit = match unit {
            "h" => 1,
            "d" => 24,
            "w" => 24 * 7,
            "m" => 24 * 30,
            _ => return crate::index::normalize_date(s),
        };
        let hours = n.checked_mul(per_unit)?;
        return jiff::Timestamp::now()
            .checked_sub(jiff::SignedDuration::try_from_hours(hours)?)
            .ok()
            .map(|t| t.to_string());
    }
    crate::index::normalize_date(s)
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    chunk_id: i64,
    doc_id: i64,
    raw: f64,
}

struct Stream {
    name: &'static str,
    weight: f64,
    ranked: Vec<Candidate>,
    elapsed: Duration,
}

/// A team copy of a note also indexed here from its source goes before
/// the cut, so it does not take one of the top `limit` places. With a root,
/// kind, path or frontmatter filter the source may be filtered out (the copy
/// carries fields the source lacks, such as `author`), and the copy is all
/// the user would see of it.
fn drop_team_copies(store: &Store, opts: &SearchOptions, fused: &mut Vec<Fused>) -> Result<()> {
    if opts.root.is_none()
        && opts.kind.is_none()
        && opts.path.is_none()
        && opts.conditions.is_empty()
    {
        let mut copies = HashSet::new();
        let mut checked = HashSet::new();
        for f in fused.iter() {
            if checked.insert(f.doc_id) && crate::team::is_local_copy(store, f.doc_id)? {
                copies.insert(f.doc_id);
            }
        }
        fused.retain(|f| !copies.contains(&f.doc_id));
    }
    Ok(())
}

/// Run a search.
///
/// # Errors
/// Returns an error for an empty query, an unparseable `--since`, invalid
/// `lex:` syntax, or a database failure.
pub fn run(store: &Store, query: &Query, opts: &SearchOptions) -> Result<SearchResult> {
    if query.is_empty() {
        return Err(Error::Other(anyhow::anyhow!("empty query")));
    }
    let typed = query;
    // A word that names a synonym group is searched for as it is, with its
    // synonyms, even when the notes never use it: it is not a typo.
    let expansions = expansions(store, &Synonyms::load(store)?, typed)?;
    let keep: Vec<usize> = expansions.iter().flat_map(|e| e.start..e.end).collect();
    let (mut corrected, corrections) = Corrector::new(store).correct_except(typed, &keep)?;
    corrected.synonyms = expansions;
    let query = &corrected;
    let filter = Filter::build(store, opts, query)?;
    let excluded = excluded_chunks(store, query)?;
    let mut streams = Vec::new();

    if query.filter_only() {
        streams.push(timed("browse", 1.0, || {
            browse_stream(store, &filter, &excluded)
        })?);
    }
    // The stream closest to the literal query carries the 2.0 weight: the
    // all-terms form when there is one, else the only FTS stream.
    let strict = query.fts_strict();
    let fts_weight = if strict.is_some() { 1.0 } else { 2.0 };
    if let Some(expr) = strict {
        streams.push(timed("strict", 2.0, || {
            fts_stream(store, &expr, &filter, false)
        })?);
    }
    if let Some(expr) = query.fts_loose() {
        streams.push(timed("fts", fts_weight, || {
            fts_stream(store, &expr, &filter, query.lexical.is_some())
        })?);
    }
    // Every unit by its stem: finds `running` in "run" and `policies` in
    // "policy". A chunk with the literal words also ranks in the literal
    // streams, so it still outranks one that only shares their stems.
    if let Some(expr) = query.fts_stem() {
        streams.push(timed("stem", STEM_WEIGHT, || {
            stem_stream(store, &expr, query.fts_exclude().as_deref(), &filter)
        })?);
    }
    // Every unit required, a unit naming a synonym group matched by any of
    // its members. Weighted below the literal streams, which a note with
    // the words as typed also ranks in.
    if let Some(stream) = synonym_stream(store, query, &filter)? {
        streams.push(stream);
    }
    // Document-level streams attach to the document's best FTS chunk so the
    // fused list stays at chunk granularity.
    let best_chunk: HashMap<i64, i64> =
        streams
            .iter()
            .flat_map(|s| s.ranked.iter())
            .fold(HashMap::new(), |mut m, c| {
                m.entry(c.doc_id).or_insert(c.chunk_id);
                m
            });
    // A `lex:` expression is evaluated by FTS alone. Its units are only an
    // approximation of it (`a AND b`, `NOT (a OR b)`), so there the document
    // streams may boost a document FTS matched but never add one.
    let boost_only = |mut ranked: Vec<Candidate>| {
        if query.lexical.is_some() {
            ranked.retain(|c| best_chunk.contains_key(&c.doc_id));
        }
        ranked
    };
    streams.push(timed("title", 1.0, || {
        title_stream(store, query, &filter, &best_chunk, &excluded).map(boost_only)
    })?);
    streams.push(timed("tags", 1.0, || {
        tags_stream(store, query, &filter, &best_chunk, &excluded).map(boost_only)
    })?);

    let mut fused = fuse(&streams);
    let candidates = fused.len();
    cap_index_pointers(store, query, &mut fused)?;
    fused.sort_by(|a, b| {
        b.rrf
            .partial_cmp(&a.rrf)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.chunk_id.cmp(&b.chunk_id))
    });
    drop_team_copies(store, opts, &mut fused)?;
    let limit = opts.limit.max(1);
    if !opts.per_chunk {
        fused = collapse(fused);
    }
    // Authority can move a candidate by at most the band ratio, so anything
    // below the limit-th score scaled by that ratio cannot reach the top.
    if let Some(cut) = fused
        .get(limit - 1)
        .map(|f| f.rrf * AUTHORITY_MIN / AUTHORITY_MAX)
    {
        fused.retain(|f| f.rrf >= cut);
    }
    let mut hits = load_hits(store, &fused)?;
    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.chunk.chunk_id.cmp(&b.chunk.chunk_id))
    });
    hits.truncate(limit);

    Ok(SearchResult {
        query: typed.clone(),
        searched: corrected.clone(),
        corrections,
        hits,
        timings: streams
            .iter()
            .map(|s| (s.name.to_owned(), s.elapsed))
            .collect(),
        candidates,
    })
}

/// The runs of `query` to search with their synonyms: those naming a group
/// whose other members are in more chunks than the run as typed. Where the
/// notes mostly use the typed word, its synonyms only bring in notes that
/// share some other word of the query, and on a real corpus they pushed
/// right answers down; where the notes mostly use another name, or never
/// the typed one, the synonyms are what finds them.
///
/// # Errors
/// Returns an error if the index cannot be queried.
pub fn expansions(
    store: &Store,
    synonyms: &Synonyms,
    query: &Query,
) -> Result<Vec<crate::synonyms::Expansion>> {
    let mut out = Vec::new();
    for e in synonyms.expand(query) {
        let typed = run_chunks(store, &query.positive[e.start..e.end])?;
        if typed < chunks_with_synonyms(store, &e)? {
            out.push(e);
        }
    }
    Ok(out)
}

/// How many chunks hold every unit of `run`, literally or by stem.
fn run_chunks(store: &Store, run: &[Unit]) -> Result<i64> {
    if let [unit] = run {
        return chunks_matching(store, unit);
    }
    let all = |parts: Vec<String>| format!("({})", parts.join(" AND "));
    let literal = all(run.iter().map(Unit::fts).collect());
    let (sql, exprs) = match run.iter().map(Unit::stem_fts).collect::<Option<Vec<_>>>() {
        Some(stems) => (
            "SELECT COUNT(*) FROM (SELECT rowid FROM chunks_fts WHERE chunks_fts MATCH ?1
             UNION SELECT rowid FROM chunks_stem WHERE chunks_stem MATCH ?2)",
            vec![literal, all(stems)],
        ),
        None => (
            "SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH ?1",
            vec![literal],
        ),
    };
    store
        .conn()
        .prepare_cached(sql)
        .map_err(fts_error)?
        .query_row(params_from_iter(&exprs), |r| r.get::<_, i64>(0))
        .map_err(fts_error)
}

/// The synonym stream, over stems unless a word is quoted; `None` when the
/// query names no synonym group.
fn synonym_stream(store: &Store, query: &Query, filter: &Filter) -> Result<Option<Stream>> {
    if let Some(expr) = query.fts_synonym(true) {
        return timed("synonym", SYNONYM_WEIGHT, || {
            stem_stream(store, &expr, query.fts_exclude().as_deref(), filter)
        })
        .map(Some);
    }
    query
        .fts_synonym(false)
        .map(|expr| {
            timed("synonym", SYNONYM_WEIGHT, || {
                fts_stream(store, &expr, filter, false)
            })
        })
        .transpose()
}

/// Reciprocal rank fusion constant across phrasings, much smaller than
/// [`RRF_K`]. Each phrasing's list runs a couple of hundred notes deep, its
/// tail made of notes that share one common word with it, so almost every
/// note is found by every phrasing. Under `k = 60` rank 1 is worth barely
/// more than rank 30, and a broad note sitting in the middle of every list
/// beat the specific note two phrasings ranked first. At `k = 5` the top of
/// each list decides; on paraphrase sets over a real corpus it raised
/// hit@1 from 0.50 to 0.58 and hit@5 from 0.83 to 1.00, and 3 or 10 did
/// about as well.
pub const PHRASING_RRF_K: f64 = 5.0;
/// A phrasing counts as having found a note when it ranked the note this
/// high, the most `recall` can show. Deeper in the list nearly every note
/// turns up for every phrasing through some shared common word.
pub const FOUND_BY_RANKS: usize = 20;
/// Most phrasings one search takes. Each runs as a full search, so the cost
/// grows with the count, and two or three cover the wordings worth trying.
pub const MAX_PHRASINGS: usize = 5;

/// A hit of a search over several phrasings of one question.
#[derive(Debug, Clone, PartialEq)]
pub struct PhrasedHit {
    /// The hit as the phrasing that ranked it best returned it. With more
    /// than one phrasing its `score` is the fused score.
    pub hit: Hit,
    /// The phrasings that ranked it in their top [`FOUND_BY_RANKS`], as
    /// indices in the order given, ascending; when none did, the one that
    /// ranked it best.
    pub found_by: Vec<usize>,
}

/// Everything a search over several phrasings produced.
#[derive(Debug, Clone)]
pub struct PhrasedResult {
    /// Each phrasing's own search, in the order given. Their hits have been
    /// moved into `hits`.
    pub searches: Vec<SearchResult>,
    /// The fused ranking, at most `limit` long.
    pub hits: Vec<PhrasedHit>,
}

impl SearchResult {
    /// The runs of the query searched with their synonyms.
    #[must_use]
    pub fn synonyms(&self) -> &[crate::synonyms::Expansion] {
        &self.searched.synonyms
    }
}

impl PhrasedResult {
    /// Every phrasing's synonym expansions, each distinct one once, in order.
    #[must_use]
    pub fn synonyms(&self) -> Vec<crate::synonyms::Expansion> {
        let mut out: Vec<crate::synonyms::Expansion> = Vec::new();
        for e in self.searches.iter().flat_map(SearchResult::synonyms) {
            if !out
                .iter()
                .any(|o| o.typed == e.typed && o.synonyms == e.synonyms)
            {
                out.push(e.clone());
            }
        }
        out
    }

    /// Every phrasing's corrections, each distinct one once, in order.
    #[must_use]
    pub fn corrections(&self) -> Vec<Correction> {
        let mut out: Vec<Correction> = Vec::new();
        for c in self.searches.iter().flat_map(|s| &s.corrections) {
            if !out.contains(c) {
                out.push(c.clone());
            }
        }
        out
    }
}

/// A note while phrasings are being fused.
struct Merged {
    score: f64,
    /// Its best rank in any one phrasing, and that phrasing.
    best_rank: usize,
    best_phrasing: usize,
    /// The hit from the phrasing that ranked it best.
    hit: Hit,
    found_by: Vec<usize>,
}

/// Search several phrasings of one question and fuse their rankings.
///
/// Each phrasing runs as its own search under the same options. A result
/// scores `1 / (PHRASING_RRF_K + rank)` for each phrasing that returned it,
/// the reciprocal rank fusion that merges the streams inside one search
/// with a constant suited to phrasings, so a note several phrasings rank
/// well rises above one only a single phrasing ranks well. Results are keyed by document (by chunk with
/// `per_chunk`), so a note found by several phrasings appears once, as the
/// chunk of the phrasing that ranked it best.
///
/// One phrasing returns exactly what [`run`] returns.
///
/// # Errors
/// Returns the first phrasing's error: an empty query, bad syntax, or a
/// database failure.
pub fn run_phrasings(
    store: &Store,
    queries: &[Query],
    opts: &SearchOptions,
) -> Result<PhrasedResult> {
    if queries.is_empty() {
        return Err(Error::Other(anyhow::anyhow!("empty query")));
    }
    let mut searches = queries
        .iter()
        .map(|q| run(store, q, opts))
        .collect::<Result<Vec<_>>>()?;
    if let [only] = searches.as_mut_slice() {
        let hits = std::mem::take(&mut only.hits)
            .into_iter()
            .map(|hit| PhrasedHit {
                hit,
                found_by: vec![0],
            })
            .collect();
        return Ok(PhrasedResult { searches, hits });
    }
    let mut merged: Vec<Merged> = Vec::new();
    let mut index: HashMap<i64, usize> = HashMap::new();
    for (phrasing, search) in searches.iter_mut().enumerate() {
        for (i, hit) in std::mem::take(&mut search.hits).into_iter().enumerate() {
            let rank = i + 1;
            #[allow(clippy::cast_precision_loss)]
            let contribution = 1.0 / (PHRASING_RRF_K + rank as f64);
            let key = if opts.per_chunk {
                hit.chunk.chunk_id
            } else {
                hit.doc().doc_id
            };
            if let Some(&at) = index.get(&key) {
                let m = &mut merged[at];
                m.score += contribution;
                if rank <= FOUND_BY_RANKS {
                    m.found_by.push(phrasing);
                }
                if rank < m.best_rank {
                    m.best_rank = rank;
                    m.best_phrasing = phrasing;
                    m.hit = hit;
                }
            } else {
                index.insert(key, merged.len());
                merged.push(Merged {
                    score: contribution,
                    best_rank: rank,
                    best_phrasing: phrasing,
                    hit,
                    found_by: if rank <= FOUND_BY_RANKS {
                        vec![phrasing]
                    } else {
                        Vec::new()
                    },
                });
            }
        }
    }
    // Equal scores go to the better single rank, then to the earlier
    // phrasing, which is the order `merged` was built in; the sort is stable.
    merged.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.best_rank.cmp(&b.best_rank))
    });
    merged.truncate(opts.limit.max(1));
    let hits = merged
        .into_iter()
        .map(|m| {
            let mut hit = m.hit;
            hit.score = m.score;
            PhrasedHit {
                hit,
                found_by: if m.found_by.is_empty() {
                    vec![m.best_phrasing]
                } else {
                    m.found_by
                },
            }
        })
        .collect();
    Ok(PhrasedResult { searches, hits })
}

fn timed(
    name: &'static str,
    weight: f64,
    f: impl FnOnce() -> Result<Vec<Candidate>>,
) -> Result<Stream> {
    let start = Instant::now();
    let ranked = f()?;
    Ok(Stream {
        name,
        weight,
        ranked,
        elapsed: start.elapsed(),
    })
}

/// Map an `FTS5` failure to a readable error; `FTS5` reports bad syntax when
/// the statement is stepped, so this wraps the row collection too.
/// Map a failed `MATCH` to "bad query syntax". `FTS5` words its complaints
/// several ways (`fts5: syntax error`, `unterminated string`, `no such
/// column: x`), so for a user-written `lex:` expression every failure with a
/// message is one; for the expressions built here, only those naming `fts5`.
fn match_error(e: rusqlite::Error, user_expression: bool) -> Error {
    match e {
        rusqlite::Error::SqliteFailure(_, Some(msg)) if user_expression || msg.contains("fts5") => {
            Error::Other(anyhow::anyhow!("bad query syntax: {msg}"))
        }
        other => Error::Sqlite(other),
    }
}

fn fts_error(e: rusqlite::Error) -> Error {
    match_error(e, false)
}

/// Chunks matching a negative unit; the FTS streams exclude them through the
/// expression itself, the other streams through this set.
fn excluded_chunks(store: &Store, query: &Query) -> Result<HashSet<i64>> {
    let Some(expr) = query.fts_exclude() else {
        return Ok(HashSet::new());
    };
    let mut stmt = store
        .conn()
        .prepare_cached("SELECT rowid FROM chunks_fts WHERE chunks_fts MATCH ?1")?;
    let rows = stmt
        .query_map([expr], |r| r.get::<_, i64>(0))
        .map_err(fts_error)?;
    rows.collect::<std::result::Result<HashSet<_>, _>>()
        .map_err(fts_error)
}

fn fts_stream(
    store: &Store,
    expr: &str,
    filter: &Filter,
    user_expression: bool,
) -> Result<Vec<Candidate>> {
    let sql = format!(
        "SELECT chunks_fts.rowid, c.doc_id, bm25(chunks_fts, {BM25_WEIGHTS}) AS s
         FROM chunks_fts
         JOIN chunks c ON c.id = chunks_fts.rowid
         JOIN docs d ON d.id = c.doc_id
         JOIN roots r ON r.id = d.root_id
         WHERE chunks_fts MATCH ? AND d.active = 1 AND r.present = 1{}
         ORDER BY s, chunks_fts.rowid
         LIMIT {CANDIDATES}",
        filter.sql
    );
    let mut stmt = store.conn().prepare_cached(&sql)?;
    let params: Vec<&dyn ToSql> = std::iter::once(&expr as &dyn ToSql)
        .chain(filter.params.iter().map(AsRef::as_ref))
        .collect();
    let rows = stmt
        .query_map(params_from_iter(params), |r| {
            Ok(Candidate {
                chunk_id: r.get(0)?,
                doc_id: r.get(1)?,
                raw: r.get(2)?,
            })
        })
        .map_err(|e| match_error(e, user_expression))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| match_error(e, user_expression))
}

/// Chunks holding every unit's stems, by `bm25` over the stem table. The
/// exclusions name literal words, which the stem table does not hold, so
/// `exclude` is matched against `chunks_fts`, inside the query so it applies
/// before the candidate limit.
fn stem_stream(
    store: &Store,
    expr: &str,
    exclude: Option<&str>,
    filter: &Filter,
) -> Result<Vec<Candidate>> {
    let not_excluded = if exclude.is_some() {
        " AND chunks_stem.rowid NOT IN (SELECT rowid FROM chunks_fts WHERE chunks_fts MATCH ?)"
    } else {
        ""
    };
    let sql = format!(
        "SELECT chunks_stem.rowid, c.doc_id, bm25(chunks_stem, {STEM_BM25_WEIGHTS}) AS s
         FROM chunks_stem
         JOIN chunks c ON c.id = chunks_stem.rowid
         JOIN docs d ON d.id = c.doc_id
         JOIN roots r ON r.id = d.root_id
         WHERE chunks_stem MATCH ? AND d.active = 1 AND r.present = 1{not_excluded}{}
         ORDER BY s, chunks_stem.rowid
         LIMIT {CANDIDATES}",
        filter.sql
    );
    let mut stmt = store.conn().prepare_cached(&sql)?;
    let params: Vec<&dyn ToSql> = std::iter::once(&expr as &dyn ToSql)
        .chain(exclude.as_ref().map(|e| e as &dyn ToSql))
        .chain(filter.params.iter().map(AsRef::as_ref))
        .collect();
    let rows = stmt
        .query_map(params_from_iter(params), |r| {
            Ok(Candidate {
                chunk_id: r.get(0)?,
                doc_id: r.get(1)?,
                raw: r.get(2)?,
            })
        })
        .map_err(fts_error)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(fts_error)
}

/// The title stream is a precision stream: every positive unit (ignoring
/// words shorter than `PREFIX_MIN_LEN`, which match too much) must appear
/// in the title, or in one of the note's `aliases:` names, as whole words, or as the start of one for a prefix term,
/// the way `FTS5` would match it: `log` finds "Logging", not "Catalog". Shorter titles rank first because they are
/// more specific. Titles are compared in Rust rather than SQL so the
/// normalisation matches the query's, and 5k titles is a trivial scan.
fn title_stream(
    store: &Store,
    query: &Query,
    filter: &Filter,
    best_chunk: &HashMap<i64, i64>,
    excluded: &HashSet<i64>,
) -> Result<Vec<Candidate>> {
    let needles: Vec<&Unit> = query
        .positive
        .iter()
        .filter(|u| u.needle().chars().count() >= PREFIX_MIN_LEN)
        .collect();
    if needles.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT d.id, d.title, d.aliases FROM docs d JOIN roots r ON r.id = d.root_id
         WHERE d.active = 1 AND r.present = 1{}",
        filter.sql
    );
    let titles = store
        .conn()
        .prepare_cached(&sql)?
        .query_map(
            params_from_iter(filter.params.iter().map(AsRef::as_ref)),
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    // A note matches by its shortest name that holds every unit.
    let mut matched: Vec<(i64, usize)> = titles
        .into_iter()
        .filter_map(|(id, title, aliases)| {
            std::iter::once(title.as_str())
                .chain(aliases.as_deref().unwrap_or_default().lines())
                .filter_map(|name| {
                    let runs = alnum_runs(name);
                    let len = runs.iter().map(|r| r.len() + 1).sum::<usize>();
                    needles.iter().all(|u| u.in_runs(&runs)).then_some(len)
                })
                .min()
                .map(|len| (id, len))
        })
        .collect();
    matched.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
    matched.truncate(CANDIDATES);
    let n = i64::try_from(needles.len()).unwrap_or(i64::MAX);
    let docs: Vec<(i64, i64)> = matched.into_iter().map(|(id, _)| (id, n)).collect();
    attach_chunks(store, docs, best_chunk, excluded)
}

fn tags_stream(
    store: &Store,
    query: &Query,
    filter: &Filter,
    best_chunk: &HashMap<i64, i64>,
    excluded: &HashSet<i64>,
) -> Result<Vec<Candidate>> {
    let words = query.tag_words();
    if words.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = vec!["?"; words.len()].join(", ");
    let sql = format!(
        "SELECT d.id, COUNT(*) AS n
         FROM tags t JOIN docs d ON d.id = t.doc_id JOIN roots r ON r.id = d.root_id
         WHERE t.tag IN ({placeholders}) AND d.active = 1 AND r.present = 1{}
         GROUP BY d.id
         ORDER BY n DESC, d.id
         LIMIT {CANDIDATES}",
        filter.sql
    );
    let params: Vec<&dyn ToSql> = words
        .iter()
        .map(|w| w as &dyn ToSql)
        .chain(filter.params.iter().map(AsRef::as_ref))
        .collect();
    let docs = store
        .conn()
        .prepare_cached(&sql)?
        .query_map(params_from_iter(params), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    attach_chunks(store, docs, best_chunk, excluded)
}

/// For a query with filters but no words (`tag:lambda` on its own): the
/// documents the filters select, newest first.
fn browse_stream(
    store: &Store,
    filter: &Filter,
    excluded: &HashSet<i64>,
) -> Result<Vec<Candidate>> {
    let sql = format!(
        "SELECT d.id FROM docs d JOIN roots r ON r.id = d.root_id
         WHERE d.active = 1 AND r.present = 1{}
         ORDER BY d.updated DESC, d.id
         LIMIT {CANDIDATES}",
        filter.sql
    );
    let docs = store
        .conn()
        .prepare_cached(&sql)?
        .query_map(
            params_from_iter(filter.params.iter().map(AsRef::as_ref)),
            |r| Ok((r.get::<_, i64>(0)?, 1)),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    attach_chunks(store, docs, &HashMap::new(), excluded)
}

/// Map document-level results onto a chunk: the document's best FTS chunk
/// if it had one, else its first chunk that is not excluded. Order is kept.
#[allow(clippy::cast_precision_loss)]
fn attach_chunks(
    store: &Store,
    docs: Vec<(i64, i64)>,
    best_chunk: &HashMap<i64, i64>,
    excluded: &HashSet<i64>,
) -> Result<Vec<Candidate>> {
    let need: Vec<i64> = docs
        .iter()
        .map(|(d, _)| *d)
        .filter(|d| !best_chunk.contains_key(d))
        .collect();
    let mut first: HashMap<i64, i64> = HashMap::new();
    if !need.is_empty() {
        let placeholders = vec!["?"; need.len()].join(", ");
        let sql = format!(
            "SELECT doc_id, id FROM chunks WHERE doc_id IN ({placeholders}) ORDER BY ordinal"
        );
        let rows = store
            .conn()
            .prepare(&sql)?
            .query_map(params_from_iter(need.iter()), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (doc_id, chunk_id) in rows {
            if !excluded.contains(&chunk_id) {
                first.entry(doc_id).or_insert(chunk_id);
            }
        }
    }
    Ok(docs
        .into_iter()
        .filter_map(|(doc_id, n)| {
            let chunk_id = best_chunk
                .get(&doc_id)
                .or_else(|| first.get(&doc_id))
                .copied()?;
            Some(Candidate {
                chunk_id,
                doc_id,
                raw: n as f64,
            })
        })
        .collect())
}

struct Fused {
    chunk_id: i64,
    doc_id: i64,
    rrf: f64,
    streams: Vec<StreamRank>,
    /// Lower-ranked chunks of the same document, best first.
    siblings: Vec<i64>,
    /// For a capped index chunk: the target chunk and the score before.
    cap: Option<(i64, f64)>,
    /// For an index chunk: the best candidate chunk it points to, capped or
    /// not, so the final score can be held below the target's too.
    points_to: Option<i64>,
}

#[allow(clippy::cast_precision_loss)]
fn fuse(streams: &[Stream]) -> Vec<Fused> {
    let mut by_chunk: HashMap<i64, Fused> = HashMap::new();
    for s in streams {
        for (i, c) in s.ranked.iter().enumerate() {
            let rank = i + 1;
            let contribution = s.weight / (RRF_K + rank as f64);
            let entry = by_chunk.entry(c.chunk_id).or_insert_with(|| Fused {
                chunk_id: c.chunk_id,
                doc_id: c.doc_id,
                rrf: 0.0,
                streams: Vec::new(),
                siblings: Vec::new(),
                cap: None,
                points_to: None,
            });
            entry.rrf += contribution;
            entry.streams.push(StreamRank {
                stream: s.name,
                rank,
                raw: c.raw,
                contribution,
            });
        }
    }
    by_chunk.into_values().collect()
}

/// Cap each [`INDEX_FILE`] chunk below the best candidate document linked
/// from its query-matching lines. Runs before collapse and pruning, on
/// fused scores, so the pruning bound stays sound. Pointer and target share
/// a root but not always an authority (`pinned`, a `demote` glob), so
/// [`load_hits`] repeats the cap on the final scores.
fn cap_index_pointers(store: &Store, query: &Query, fused: &mut [Fused]) -> Result<()> {
    if fused.is_empty() {
        return Ok(());
    }
    let ids: Vec<i64> = fused.iter().map(|f| f.chunk_id).collect();
    let placeholders = vec!["?"; ids.len()].join(", ");
    let sql = format!(
        "SELECT c.id, l.to_doc_id, l.line, d.id, r.path, d.rel_path
         FROM chunks c JOIN docs d ON d.id = c.doc_id JOIN roots r ON r.id = d.root_id
         JOIN links l ON l.from_doc_id = c.doc_id AND l.line BETWEEN c.start_line AND c.end_line
         WHERE c.id IN ({placeholders}) AND r.kind = 'memory' AND d.rel_path = '{INDEX_FILE}'
           AND l.to_doc_id IS NOT NULL AND l.to_doc_id != c.doc_id"
    );
    // Lines of each index file, read once; `None` when unreadable, in which
    // case every link in the chunk counts.
    let mut files: HashMap<i64, Option<Vec<String>>> = HashMap::new();
    let mut targets: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut stmt = store.conn().prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(ids.iter()), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
        ))
    })?;
    for row in rows {
        let (chunk, target, line, doc, root, rel) = row?;
        let lines = files.entry(doc).or_insert_with(|| {
            crate::get::read_as_indexed(&Path::new(&root).join(&rel))
                .ok()
                .map(|t| t.lines().map(str::to_owned).collect())
        });
        let matches = match lines {
            Some(lines) => usize::try_from(line - 1)
                .ok()
                .and_then(|i| lines.get(i))
                .is_some_and(|l| line_matches(query, l)),
            None => true,
        };
        if matches {
            targets.entry(chunk).or_default().push(target);
        }
    }
    if targets.is_empty() {
        return Ok(());
    }
    // Best chunk per candidate document, by fused score.
    let mut best: HashMap<i64, (f64, i64)> = HashMap::new();
    for f in fused.iter() {
        let e = best.entry(f.doc_id).or_insert((f.rrf, f.chunk_id));
        if f.rrf > e.0 {
            *e = (f.rrf, f.chunk_id);
        }
    }
    for f in fused.iter_mut() {
        let Some(docs) = targets.get(&f.chunk_id) else {
            continue;
        };
        let target = docs
            .iter()
            .filter_map(|d| best.get(d))
            .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        if let Some(&(rrf, chunk)) = target {
            f.points_to = Some(chunk);
            let cap = rrf * INDEX_CAP_RATIO;
            if f.rrf > cap {
                f.cap = Some((chunk, f.rrf));
                f.rrf = cap;
            }
        }
    }
    Ok(())
}

/// Whether a line contains any positive unit of the query, compared on the
/// same lowercase alphanumeric runs the tokenizer indexes. A query with no
/// positive units (filters only) matches every line.
fn line_matches(query: &Query, line: &str) -> bool {
    if query.positive.is_empty() {
        return true;
    }
    let runs = alnum_runs(line);
    let stems: Vec<String> = runs.iter().map(|r| crate::fuzzy::stem(r)).collect();
    query
        .positive
        .iter()
        .any(|u| u.in_runs_or_stems(&runs, &stems))
}

/// Keep the best chunk per document; the rest become its siblings. Done
/// before authority is applied, which is safe because authority is a
/// per-document factor and cannot reorder chunks within one document.
fn collapse(fused: Vec<Fused>) -> Vec<Fused> {
    let mut out: Vec<Fused> = Vec::new();
    let mut index: HashMap<i64, usize> = HashMap::new();
    for f in fused {
        if let Some(&i) = index.get(&f.doc_id) {
            if out[i].siblings.len() < MAX_SIBLINGS {
                out[i].siblings.push(f.chunk_id);
            }
        } else {
            index.insert(f.doc_id, out.len());
            out.push(f);
        }
    }
    out
}

/// Authority multiplier from the root weight, `pinned` frontmatter and
/// demotion: `1 + (weight - 1) * 0.25`, times the pinned bonus, times the
/// demotion factor (1.0 when not demoted), clamped to `[0.85, 1.15]`. A
/// memory root at weight 1.2 scores 1.05; reference at 0.8 scores 0.95; an
/// archived note in a weight-1.0 root at the default factor scores 0.90.
fn authority(root_weight: f64, frontmatter: Option<&str>, demote: f64) -> f64 {
    let pinned = frontmatter
        .and_then(|f| serde_json::from_str::<serde_json::Value>(f).ok())
        .is_some_and(|v| v.get("pinned").and_then(serde_json::Value::as_bool) == Some(true));
    let mut m = 1.0 + (root_weight - 1.0) * AUTHORITY_DAMPING;
    if pinned {
        m *= PINNED_BONUS;
    }
    (m * demote).clamp(AUTHORITY_MIN, AUTHORITY_MAX)
}

/// Compiled demotion globs per root path, built lazily for the roots that
/// appear among the hits being loaded.
#[derive(Default)]
struct Demotions(HashMap<String, (globset::GlobSet, f64)>);

impl Demotions {
    /// The factor for `rel_path` under a root, if one of its globs matches.
    fn factor(
        &mut self,
        root_path: &str,
        globs: Option<&str>,
        factor: f64,
        rel_path: &str,
    ) -> Option<f64> {
        let globs = globs?;
        let (set, factor) = self.0.entry(root_path.to_owned()).or_insert_with(|| {
            let patterns: Vec<String> = serde_json::from_str(globs).unwrap_or_default();
            (crate::roots::demote_set(&patterns), factor)
        });
        set.is_match(rel_path).then_some(*factor)
    }
}

/// Load rows for the fused candidates and their siblings in one query.
fn load_hits(store: &Store, fused: &[Fused]) -> Result<Vec<Hit>> {
    if fused.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = fused
        .iter()
        .flat_map(|f| std::iter::once(f.chunk_id).chain(f.siblings.iter().copied()))
        .collect();
    let placeholders = vec!["?"; ids.len()].join(", ");
    let sql = format!(
        "SELECT {CHUNK_REF_COLUMNS}, c.tokens, d.updated, d.frontmatter, r.kind, r.weight,
                r.demote, r.demote_factor
         FROM chunks c JOIN docs d ON d.id = c.doc_id JOIN roots r ON r.id = d.root_id
         WHERE c.id IN ({placeholders})"
    );
    let mut stmt = store.conn().prepare(&sql)?;
    let mut demotions = Demotions::default();
    let rows = stmt.query_map(params_from_iter(ids.iter()), |r| {
        let chunk = chunk_ref_from_row(r)?;
        let frontmatter: Option<String> = r.get(15)?;
        let weight: f64 = r.get(17)?;
        let globs: Option<String> = r.get(18)?;
        let demoted = demotions.factor(
            &chunk.doc.root_path,
            globs.as_deref(),
            r.get(19)?,
            &chunk.doc.rel_path,
        );
        Ok(Hit {
            display_path: chunk.doc.display_path(),
            tokens: r.get(13)?,
            updated: r.get(14)?,
            root_kind: r.get(16)?,
            score: authority(weight, frontmatter.as_deref(), demoted.unwrap_or(1.0)),
            siblings: Vec::new(),
            explain: Explain {
                demoted,
                ..Explain::default()
            },
            chunk,
        })
    })?;
    let mut by_chunk: HashMap<i64, Hit> = rows
        .map(|r| r.map(|h| (h.chunk.chunk_id, h)))
        .collect::<std::result::Result<_, _>>()?;
    // Hits leave `by_chunk` as they are placed, and a capped index chunk's
    // target always places first, so keep its short id aside.
    let short_ids: HashMap<i64, String> = by_chunk
        .iter()
        .map(|(id, h)| (*id, h.chunk.id.clone()))
        .collect();
    let mut out = Vec::with_capacity(fused.len());
    // Final score of each placed chunk; targets place before their pointers.
    let mut placed: HashMap<i64, f64> = HashMap::new();
    for f in fused {
        let Some(mut hit) = by_chunk.remove(&f.chunk_id) else {
            continue;
        };
        let auth = hit.score;
        // An index chunk stays below its target after authority as well: a
        // demoted target, or a pinned index, would otherwise swap them back.
        // Lowering the fused score keeps `rrf × authority = score` true.
        let (mut rrf, mut cap) = (f.rrf, f.cap);
        if let Some(target) = f.points_to
            && let Some(&target_score) = placed.get(&target)
            && rrf * auth > target_score * INDEX_CAP_RATIO
        {
            cap = Some((target, cap.map_or(rrf, |(_, before)| before)));
            rrf = target_score * INDEX_CAP_RATIO / auth;
        }
        hit.score = rrf * auth;
        placed.insert(f.chunk_id, hit.score);
        hit.explain = Explain {
            streams: f.streams.clone(),
            rrf,
            authority: auth,
            demoted: hit.explain.demoted,
            index_cap: cap.and_then(|(target, rrf_before)| {
                short_ids.get(&target).map(|below| IndexCap {
                    below: below.clone(),
                    rrf_before,
                })
            }),
        };
        hit.siblings = f
            .siblings
            .iter()
            .filter_map(|id| by_chunk.get(id).map(|h| h.chunk.id.clone()))
            .collect();
        out.push(hit);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(w: &str, prefix: bool) -> Unit {
        Unit::Term {
            word: w.into(),
            prefix,
            quoted: !prefix && w.chars().count() >= PREFIX_MIN_LEN,
        }
    }

    fn phrase(words: &[&str], quoted: bool) -> Unit {
        Unit::Phrase {
            words: words.iter().map(|&w| w.to_owned()).collect(),
            quoted,
        }
    }

    #[test]
    fn bare_words_are_prefix_terms_without_stopwords() {
        let q = Query::parse("the lambda cold start of it");
        assert_eq!(
            q.positive,
            vec![
                term("lambda", true),
                term("cold", true),
                term("start", true)
            ]
        );
        assert_eq!(
            q.fts_loose().as_deref(),
            Some(r#"("lambda"* OR "cold"* OR "start"*)"#)
        );
        assert_eq!(
            q.fts_strict().as_deref(),
            Some(r#"("lambda"* AND "cold"* AND "start"*)"#)
        );
    }

    /// Pasted commands: a flag names what is asked about, it does not
    /// exclude it.
    #[test]
    fn flags_and_numbers_are_not_exclusions() {
        let q = Query::parse("cargo build --release fails");
        assert!(q.negative.is_empty(), "{:?}", q.negative);
        assert_eq!(
            q.fts_strict().as_deref(),
            Some(r#"("cargo"* AND "build"* AND "release"* AND "fails"*)"#)
        );
        for raw in [
            "git commit -s",
            "exit code -1",
            "rebase --onto main",
            "ls -- path",
        ] {
            let q = Query::parse(raw);
            assert!(q.negative.is_empty(), "{raw}: {:?}", q.negative);
        }
        assert!(
            Query::parse("git commit -s")
                .positive
                .contains(&term("s", false))
        );
        assert!(Query::parse("--").is_empty());

        // A word of two or more characters right after one dash still excludes.
        let q = Query::parse("deploy -v2 -tag:x");
        assert_eq!(q.negative, vec![term("v2", false)]);
        assert_eq!(q.excluded_tags, vec!["x".to_owned()]);
    }

    #[test]
    fn quotes_make_phrases_and_dash_negates() {
        let q = Query::parse(r#""cold start" -timeout -"warm pool""#);
        assert_eq!(q.positive, vec![phrase(&["cold", "start"], true)]);
        assert_eq!(
            q.negative,
            vec![term("timeout", true), phrase(&["warm", "pool"], true)]
        );
        assert_eq!(
            q.fts_loose().as_deref(),
            Some(r#"("cold start") NOT ("timeout"* OR "warm pool")"#)
        );
        assert!(
            q.fts_strict().is_none(),
            "one positive unit: no strict form"
        );
    }

    #[test]
    fn compound_tokens_become_phrases_of_parts() {
        let q = Query::parse("DEC-0054 src/lib/x.rs col:thing");
        assert_eq!(
            q.positive,
            vec![
                phrase(&["dec", "0054"], false),
                phrase(&["src", "lib", "x", "rs"], false),
                phrase(&["col", "thing"], false),
            ]
        );
    }

    #[test]
    fn short_words_are_exact_and_quoted_stopwords_survive() {
        let q = Query::parse(r#"go "the""#);
        assert_eq!(q.positive, vec![term("go", false), term("the", false)]);
    }

    #[test]
    fn all_stopwords_falls_back_to_exact_terms() {
        let q = Query::parse("what is it");
        assert_eq!(
            q.positive,
            vec![term("what", false), term("is", false), term("it", false)]
        );
    }

    #[test]
    fn tag_prefix_becomes_a_filter() {
        let q = Query::parse("tag:DevOps lambda");
        assert_eq!(q.tags, vec!["devops"]);
        assert_eq!(q.positive, vec![term("lambda", true)]);
    }

    #[test]
    fn lex_passes_through() {
        let q = Query::parse("lex: title:lambda NEAR(cold start)");
        assert_eq!(
            q.fts_loose().as_deref(),
            Some("title:lambda NEAR(cold start)")
        );
        assert!(q.fts_strict().is_none());
        assert_eq!(
            q.words(),
            vec!["cold", "lambda", "start"],
            "column filters and operators are syntax, not words"
        );
    }

    #[test]
    fn lex_not_excludes_and_syntax_is_skipped() {
        let q = Query::parse(
            r#"lex: (lambda OR "cold start") NOT python* AND {title body}:x NEAR(a b, 3)"#,
        );
        assert_eq!(
            q.positive,
            vec![
                term("lambda", false),
                phrase(&["cold", "start"], true),
                term("x", false),
                term("a", false),
                term("b", false),
            ]
        );
        assert_eq!(q.negative, vec![term("python", true)]);
        assert_eq!(q.fts_exclude().as_deref(), Some(r#"("python"*)"#));
        assert!(!q.is_empty());
    }

    #[test]
    fn tag_only_queries_are_filters_not_empty() {
        let q = Query::parse("tag:lambda -tag:draft");
        assert!(!q.is_empty());
        assert!(q.filter_only());
        assert_eq!(q.tags, vec!["lambda"]);
        assert_eq!(q.excluded_tags, vec!["draft"]);
        assert!(q.fts_loose().is_none());
    }

    #[test]
    fn since_rejects_overflow_instead_of_panicking() {
        assert!(parse_since("9999999999999999d").is_none());
        assert!(parse_since("99999999999999999999h").is_none());
        assert!(parse_since("30d").is_some());
    }

    #[test]
    fn empty_and_dash_only_queries_are_empty() {
        assert!(Query::parse("").is_empty());
        assert!(Query::parse("   ").is_empty());
        assert!(Query::parse("-").is_empty());
        assert!(Query::parse("-foo").is_empty(), "nothing positive to match");
    }

    #[test]
    fn since_parses_durations_and_dates() {
        assert!(parse_since("30d").is_some());
        assert!(parse_since("2w").is_some());
        assert!(parse_since("12h").is_some());
        assert_eq!(
            parse_since("2026-10-01").as_deref(),
            Some("2026-10-01T00:00:00Z")
        );
        assert!(parse_since("soon").is_none());
    }

    #[test]
    fn authority_is_bounded() {
        assert!((authority(1.0, None, 1.0) - 1.0).abs() < f64::EPSILON);
        assert!((authority(1.2, None, 1.0) - 1.05).abs() < 1e-12);
        assert!((authority(0.8, None, 1.0) - 0.95).abs() < 1e-12);
        assert!((authority(1.2, Some(r#"{"pinned":true}"#), 1.0) - 1.1025).abs() < 1e-12);
        assert!((authority(0.0, None, 1.0) - AUTHORITY_MIN).abs() < f64::EPSILON);
        assert!((authority(9.0, None, 1.0) - AUTHORITY_MAX).abs() < f64::EPSILON);
        assert!((authority(1.0, None, 0.9) - 0.9).abs() < 1e-12);
        assert!(
            (authority(0.8, None, 0.5) - AUTHORITY_MIN).abs() < f64::EPSILON,
            "demotion stays inside the band however strong"
        );
    }

    #[test]
    fn display_path_uses_project_and_root_dir() {
        assert_eq!(
            display_path("/h/.claude/projects/-h-x/memory", Some("x"), "a.md"),
            "x/memory/a.md"
        );
        assert_eq!(
            display_path("/h/Projects/notes", None, "sub/b.md"),
            "notes/sub/b.md"
        );
    }

    #[test]
    fn units_match_whole_words_like_the_tokenizer() {
        let runs = |s: &str| alnum_runs(s);
        let log = term("log", true);
        assert!(log.in_runs(&runs("Logging: the plan")));
        assert!(log.in_runs(&runs("the log")));
        assert!(!log.in_runs(&runs("Catalog of dialogs")));
        // Quoted, so exact.
        assert!(!term("cat", false).in_runs(&runs("Concatenate, category")));
        let phrase = phrase(&["cold", "start"], true);
        assert!(phrase.in_runs(&runs("Kvault: cold-start (v0)")));
        assert!(!phrase.in_runs(&runs("start cold")));
        assert!(!phrase.in_runs(&runs("scold starts")));
    }

    #[test]
    fn fusion_sums_weighted_reciprocal_ranks() {
        let streams = vec![
            Stream {
                name: "a",
                weight: 2.0,
                ranked: vec![
                    Candidate {
                        chunk_id: 1,
                        doc_id: 1,
                        raw: 0.0,
                    },
                    Candidate {
                        chunk_id: 2,
                        doc_id: 2,
                        raw: 0.0,
                    },
                ],
                elapsed: Duration::ZERO,
            },
            Stream {
                name: "b",
                weight: 1.0,
                ranked: vec![Candidate {
                    chunk_id: 2,
                    doc_id: 2,
                    raw: 0.0,
                }],
                elapsed: Duration::ZERO,
            },
        ];
        let mut fused = fuse(&streams);
        fused.sort_by_key(|f| f.chunk_id);
        assert!((fused[0].rrf - 2.0 / 61.0).abs() < 1e-12);
        assert!((fused[1].rrf - (2.0 / 62.0 + 1.0 / 61.0)).abs() < 1e-12);
        assert_eq!(fused[1].streams.len(), 2);
    }
}
