//! Matching beyond the literal words of a query: stemming and typo
//! tolerance. Both are deterministic and read only the index.
//!
//! **Stemming.** Prefix matching already lets `deploy` find "deployment",
//! but not the other way round: `deployments`, `running` and `policies`
//! miss "deploy", "run" and "policy" because the query word is the longer
//! form. The `chunks_stem` table holds every chunk's words reduced to their
//! Snowball English stems, and the query is stemmed with the same stemmer,
//! so the two always agree. Search runs it as a separate stream, so a chunk
//! with the literal words still ranks above one that only shares stems.
//!
//! **Typo tolerance.** A query word that matches no indexed word, not even
//! as a prefix or by its stem, can only ever match nothing. Such a word is
//! replaced by the nearest indexed words (see [`Corrector`]), and the
//! replacement is reported so the reader can see what was searched. Words
//! that exist are never touched, which keeps rare names like `kvault` from
//! becoming `vault`. Both the check and the suggestions read the whole
//! index, whatever filters the search applies, so a correction can name a
//! word that only another project, or a root that is not present, holds.

use std::sync::OnceLock;

use rusqlite::params;
use rust_stemmers::{Algorithm, Stemmer};
use serde::Serialize;

use crate::error::Result;
use crate::search::{Query, Unit, alnum_runs};
use crate::store::Store;

/// Words shorter than this are never corrected. A four-letter word has
/// several real words one edit away, and short words are often acronyms the
/// notes never mention (`apns` became `apps`, `apis` and `arns`).
const MIN_CORRECT_LEN: usize = 5;
/// Words this long or longer may be two edits from what was meant; shorter
/// ones one edit.
const TWO_EDIT_LEN: usize = 8;
/// Indexed words offered in place of one typed word.
const MAX_MATCHES: usize = 3;

fn stemmer() -> &'static Stemmer {
    static STEMMER: OnceLock<Stemmer> = OnceLock::new();
    STEMMER.get_or_init(|| Stemmer::create(Algorithm::English))
}

/// The Snowball English stem of a lowercase word.
#[must_use]
pub fn stem(word: &str) -> String {
    stemmer().stem(word).into_owned()
}

/// `text` as the stems of its words, space-separated: what `chunks_stem`
/// stores for each column.
#[must_use]
pub fn stem_text(text: &str) -> String {
    alnum_runs(text)
        .iter()
        .map(|w| stem(w))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A typed word that matched nothing, and the indexed words searched for in
/// its place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Correction {
    pub typed: String,
    pub matched: Vec<String>,
}

/// One line naming each correction, for output read by a person or an
/// agent: `Searched for "kubernetes" in place of "kubernets".` `None` when
/// nothing was corrected.
#[must_use]
pub fn describe(corrections: &[Correction]) -> Option<String> {
    if corrections.is_empty() {
        return None;
    }
    let parts: Vec<String> = corrections
        .iter()
        .map(|c| {
            let matched: Vec<String> = c.matched.iter().map(|m| format!("\"{m}\"")).collect();
            format!("{} in place of \"{}\"", matched.join(" or "), c.typed)
        })
        .collect();
    Some(format!("Searched for {}.", parts.join("; ")))
}

/// Whether `word` may be corrected at all: long enough to correct with some
/// confidence, no digits (versions and identifiers are exact by nature),
/// and plain ASCII. The index stores words with accents removed, so an
/// accented word cannot be compared with it letter by letter; `FTS5` folds
/// the accents itself when it searches.
#[must_use]
pub fn correctable(word: &str) -> bool {
    word.is_ascii() && word.len() >= MIN_CORRECT_LEN && !word.bytes().any(|b| b.is_ascii_digit())
}

/// Finds indexed words near a word that matches nothing. The vocabulary is
/// read once, on the first word that needs it, and only then: a query whose
/// words all exist costs one indexed lookup per word.
pub struct Corrector<'a> {
    store: &'a Store,
    /// Indexed words with the number of chunks holding each.
    vocab: Option<Vec<(String, i64)>>,
}

impl<'a> Corrector<'a> {
    #[must_use]
    pub fn new(store: &'a Store) -> Self {
        Self { store, vocab: None }
    }

    /// The indexed words to search for instead of `word`, nearest first;
    /// empty when `word` is indexed, not [`correctable`], or has no near
    /// neighbour.
    ///
    /// # Errors
    /// Returns an error if the index cannot be read.
    pub fn suggest(&mut self, word: &str) -> Result<Vec<String>> {
        if !correctable(word) {
            return Ok(Vec::new());
        }
        if self.indexed(word)? {
            return Ok(Vec::new());
        }
        if self.vocab.is_none() {
            self.vocab = Some(load_vocab(self.store)?);
        }
        let vocab = self.vocab.as_deref().unwrap_or_default();
        Ok(nearest(word, vocab))
    }

    /// Whether `word` matches something as the search would run it: an
    /// indexed word it is a prefix of, or an indexed stem.
    fn indexed(&self, word: &str) -> Result<bool> {
        let conn = self.store.conn();
        // `fts5vocab` orders terms bytewise, so this range is every term
        // that starts with `word`.
        let upper = format!("{word}\u{10FFFF}");
        let prefixed: bool = conn
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM chunks_vocab WHERE term >= ?1 AND term < ?2)",
            )?
            .query_row(params![word, upper], |r| r.get(0))?;
        if prefixed {
            return Ok(true);
        }
        Ok(conn
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM chunks_stem_vocab WHERE term = ?1)")?
            .query_row([stem(word)], |r| r.get(0))?)
    }

    /// `query` with every correctable word replaced by its suggestions,
    /// and the corrections made. A `lex:` query is exact by request and is
    /// returned unchanged, as are quoted words (the parser marks them as
    /// not prefix-matched, and every word long enough to correct otherwise
    /// is).
    ///
    /// # Errors
    /// Returns an error if the index cannot be read.
    pub fn correct(&mut self, query: &Query) -> Result<(Query, Vec<Correction>)> {
        self.correct_except(query, &[])
    }

    /// [`Corrector::correct`], leaving the positive units at the indices in
    /// `keep` as typed (words that name a synonym group).
    ///
    /// # Errors
    /// Returns an error if the index cannot be read.
    pub fn correct_except(
        &mut self,
        query: &Query,
        keep: &[usize],
    ) -> Result<(Query, Vec<Correction>)> {
        let mut out = query.clone();
        let mut corrections = Vec::new();
        if out.lexical.is_some() {
            return Ok((out, corrections));
        }
        for (i, unit) in out.positive.iter_mut().enumerate() {
            if keep.contains(&i) {
                continue;
            }
            let Unit::Term {
                word, prefix: true, ..
            } = &*unit
            else {
                continue;
            };
            let typed = word.clone();
            let matched = self.suggest(&typed)?;
            if matched.is_empty() {
                continue;
            }
            *unit = Unit::AnyOf {
                typed: typed.clone(),
                words: matched.clone(),
            };
            corrections.push(Correction { typed, matched });
        }
        Ok((out, corrections))
    }
}

/// Every indexed word worth offering as a correction: no digits (they are
/// identifiers, never what a typo meant) and at least three letters.
fn load_vocab(store: &Store) -> Result<Vec<(String, i64)>> {
    let mut stmt = store
        .conn()
        .prepare_cached("SELECT term, doc FROM chunks_vocab")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
        let (term, docs) = row?;
        if term.chars().count() >= MIN_CORRECT_LEN - 1 && !term.chars().any(|c| c.is_ascii_digit())
        {
            out.push((term, docs));
        }
    }
    Ok(out)
}

/// The vocabulary words closest to `word` within its edit allowance: only
/// those at the smallest distance found, most widely used first, at most
/// [`MAX_MATCHES`]. Taking only the nearest keeps a one-letter slip from
/// pulling in every word two edits away.
fn nearest(word: &str, vocab: &[(String, i64)]) -> Vec<String> {
    let typed: Vec<char> = word.chars().collect();
    let allowed = if typed.len() >= TWO_EDIT_LEN { 2 } else { 1 };
    let mut found: Vec<(usize, i64, &str)> = Vec::new();
    let mut buf: Vec<char> = Vec::new();
    for (term, docs) in vocab {
        buf.clear();
        buf.extend(term.chars());
        if buf.len().abs_diff(typed.len()) > allowed {
            continue;
        }
        if let Some(d) = edit_distance(&typed, &buf, allowed) {
            found.push((d, -docs, term));
        }
    }
    let Some(best) = found.iter().map(|f| f.0).min() else {
        return Vec::new();
    };
    found.retain(|f| f.0 == best);
    found.sort_unstable();
    found
        .into_iter()
        .take(MAX_MATCHES)
        .map(|(_, _, t)| t.to_owned())
        .collect()
}

/// Optimal string alignment distance: insertions, deletions, substitutions,
/// and swaps of two adjacent letters each cost one, so `teh` is one edit
/// from `the`. `None` once the distance must exceed `max`.
fn edit_distance(a: &[char], b: &[char], max: usize) -> Option<usize> {
    let width = b.len() + 1;
    let mut prev2: Vec<usize> = vec![0; width];
    let mut prev: Vec<usize> = (0..width).collect();
    let mut cur: Vec<usize> = vec![0; width];
    for i in 1..=a.len() {
        cur[0] = i;
        let mut row_min = cur[0];
        for j in 1..width {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut d = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d = d.min(prev2[j - 2] + 1);
            }
            cur[j] = d;
            row_min = row_min.min(d);
        }
        if row_min > max {
            return None;
        }
        std::mem::swap(&mut prev2, &mut prev);
        std::mem::swap(&mut prev, &mut cur);
    }
    let d = prev[b.len()];
    (d <= max).then_some(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dist(a: &str, b: &str) -> Option<usize> {
        let a: Vec<char> = a.chars().collect();
        let b: Vec<char> = b.chars().collect();
        edit_distance(&a, &b, 2)
    }

    #[test]
    fn edit_distance_counts_swaps_as_one() {
        assert_eq!(dist("kubernetes", "kubernetes"), Some(0));
        assert_eq!(dist("kubernets", "kubernetes"), Some(1));
        assert_eq!(dist("deploymnet", "deployment"), Some(1));
        assert_eq!(dist("comrpess", "compress"), Some(1));
        assert_eq!(dist("comminity", "community"), Some(1));
        assert_eq!(dist("sighting", "citing"), None);
        assert_eq!(dist("", "ab"), Some(2));
    }

    #[test]
    fn nearest_keeps_only_the_closest_and_prefers_common_words() {
        let vocab = vec![
            ("kubernetes".to_owned(), 40),
            ("kubernetic".to_owned(), 1),
            ("community".to_owned(), 12),
            ("commodity".to_owned(), 3),
        ];
        assert_eq!(nearest("kubernets", &vocab), vec!["kubernetes"]);
        assert_eq!(nearest("comminity", &vocab), vec!["community"]);
        assert!(nearest("zzzz", &vocab).is_empty());
    }

    #[test]
    fn stems_agree_between_query_forms() {
        assert_eq!(stem("running"), stem("run"));
        assert_eq!(stem("policies"), stem("policy"));
        assert_eq!(stem("deployments"), stem("deploy"));
        assert_eq!(stem_text("Running the Deployments"), "run the deploy");
    }
}
