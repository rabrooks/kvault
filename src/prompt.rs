//! Search on each prompt the user sends, for `kvault hook prompt`.
//!
//! The prompt is prose, not a query, so it is not searched as written. Its
//! words are looked up in the index and the few rarest that the index holds
//! become the query: a word in no chunk cannot find anything, and a word in
//! a large share of them cannot tell one note from another. Every project
//! is searched, so a note from elsewhere can turn up.
//!
//! A hit passes the bar for being added to the agent's context when it
//! ranks near the top, contains most of the searched words, and the session
//! has not already been pointed at it (by its brief, or by a file the agent
//! loads at start). In shadow mode the hits and the bar's verdict are only
//! logged; see [`crate::querylog::PromptEvent`].

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::capture;
use crate::context::Loaded;
use crate::error::Result;
use crate::fuzzy::{self, Corrector};
use crate::querylog::{LoggedHit, PromptHit};
use crate::search::{self, Query, SearchOptions, Unit};
use crate::store::Store;
use crate::synonyms::Synonyms;

/// Fewest words, after stopwords, for a prompt to be searched. "yes do
/// it" and "continue" carry no topic.
pub const MIN_WORDS: usize = 3;
/// Distinct words of a prompt looked up; the rest of a long paste is
/// ignored.
pub const MAX_LOOKUPS: usize = 120;
/// Words searched for.
pub const MAX_TERMS: usize = 6;
/// Prompt words that match nothing tried as typos, at most.
pub const MAX_CORRECTIONS: usize = 3;
/// Fewest indexed words for a search; with one, any note that mentions it
/// would look like a full match.
pub const MIN_TERMS: usize = 2;
/// A word in more than this share of chunks is too common to search for,
/// once it is in more than [`COMMON_MIN`] of them: in a small index every
/// word is in a large share.
pub const COMMON_SHARE: f64 = 0.05;
pub const COMMON_MIN: i64 = 25;
/// Hits logged per prompt.
pub const SHOWN: usize = 5;
/// Only hits ranked this high can pass the bar.
pub const ADD_RANKS: usize = 3;
/// Share of the searched words a hit must contain to pass the bar.
pub const ADD_COVERAGE: f64 = 0.7;
/// Fewest words searched for any hit to pass the bar. Two words that are
/// each uncommon are often common together ("optional fields", "enforce
/// those"), and a note holding both is a full match of nothing in particular.
pub const ADD_MIN_TERMS: usize = 3;

/// Words common in requests to an agent and rare in notes, which would
/// otherwise be picked as the prompt's most distinctive.
const PROMPT_WORDS: &[&str] = &[
    "able",
    "actually",
    "add",
    "again",
    "also",
    "any",
    "anything",
    "ask",
    "back",
    "been",
    "before",
    "being",
    "best",
    "better",
    "both",
    "change",
    "check",
    "come",
    "could",
    "currently",
    "different",
    "doing",
    "done",
    "each",
    "else",
    "even",
    "every",
    "example",
    "explain",
    "find",
    "first",
    "fix",
    "get",
    "give",
    "going",
    "good",
    "got",
    "great",
    "help",
    "here",
    "idea",
    "ideas",
    "issue",
    "know",
    "last",
    "let",
    "lets",
    "like",
    "look",
    "looks",
    "make",
    "maybe",
    "more",
    "most",
    "much",
    "need",
    "needs",
    "new",
    "next",
    "now",
    "okay",
    "one",
    "only",
    "other",
    "please",
    "pretty",
    "probably",
    "really",
    "right",
    "run",
    "same",
    "see",
    "seems",
    "should",
    "something",
    "start",
    "still",
    "sure",
    "take",
    "tell",
    "thanks",
    "thing",
    "things",
    "think",
    "those",
    "thought",
    "try",
    "two",
    "use",
    "used",
    "using",
    "very",
    "want",
    "way",
    "well",
    "while",
    "work",
    "working",
    "yes",
    "yet",
];

/// Why a prompt was not searched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    /// A slash command; the harness expands it into its own prompt.
    Command,
    /// Fewer than [`MIN_WORDS`] words besides stopwords.
    Short,
    /// Fewer than [`MIN_TERMS`] words selective enough to search for.
    FewTerms,
}

impl Skip {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Command => "command",
            Self::Short => "short",
            Self::FewTerms => "few_terms",
        }
    }
}

/// What the session already has, so a hit can be judged against it.
pub struct Session<'a> {
    /// The session id; its own session note is never a hit.
    pub id: &'a str,
    /// Files its brief listed.
    pub briefed: &'a HashSet<PathBuf>,
    /// Files the agent loaded at start.
    pub loaded: &'a Loaded,
}

/// A prompt search.
#[derive(Debug, Default)]
pub struct Outcome {
    pub skipped: Option<Skip>,
    pub terms: Vec<String>,
    pub hits: Vec<PromptHit>,
}

impl Outcome {
    /// Some hit passed the bar.
    #[must_use]
    pub fn would_add(&self) -> bool {
        self.hits.iter().any(|h| h.add)
    }
}

/// Search `prompt`.
///
/// # Errors
/// Returns an error if the index cannot be queried.
pub fn run(store: &Store, prompt: &str, session: &Session<'_>) -> Result<Outcome> {
    if prompt.trim_start().starts_with('/') {
        return Ok(skipped(Skip::Command, Vec::new()));
    }
    let words = words(prompt);
    if words.len() < MIN_WORDS {
        return Ok(skipped(Skip::Short, Vec::new()));
    }
    let mut corrector = Corrector::new(store);
    let synonyms = Synonyms::load(store)?;
    let Terms {
        words: terms,
        exact,
    } = terms(store, &words, &mut corrector, &synonyms)?;
    if exact < MIN_TERMS {
        return Ok(skipped(Skip::FewTerms, terms));
    }
    // Corrected here, with the vocabulary `terms` already read, so the
    // search finds nothing left to correct and does not read it again.
    // Words naming a synonym group are kept, as the search keeps them.
    let query = Query::parse(&terms.join(" "));
    let keep: Vec<usize> = search::expansions(store, &synonyms, &query)?
        .iter()
        .flat_map(|e| e.start..e.end)
        .collect();
    let (query, _) = corrector.correct_except(&query, &keep)?;
    let result = search::run(
        store,
        &query,
        &SearchOptions {
            // Room for the session's own note, which is dropped.
            limit: SHOWN + 1,
            ..SearchOptions::default()
        },
    )?;
    let hits: Vec<_> = result
        .hits
        .into_iter()
        .filter(|h| !is_own_note(&h.chunk.doc.abs_path(), session.id))
        .take(SHOWN)
        .collect();
    let ids: Vec<i64> = hits.iter().map(|h| h.chunk.chunk_id).collect();
    let coverage = search::coverage(store, &result.searched, &ids)?.unwrap_or_default();
    let hits = hits
        .into_iter()
        .enumerate()
        .map(|(rank, h)| {
            let file = h.chunk.doc.abs_path();
            let share = coverage.get(rank).copied();
            let in_brief = session.briefed.contains(&file);
            let known = session.loaded.points_to(&file);
            let add = exact >= ADD_MIN_TERMS
                && rank < ADD_RANKS
                && share.is_some_and(|c| c >= ADD_COVERAGE)
                && !in_brief
                && !known;
            PromptHit {
                project: h.chunk.doc.project.clone(),
                coverage_pct: share.map(pct),
                in_brief,
                add,
                hit: LoggedHit {
                    id: h.chunk.id,
                    path: h.display_path,
                    file,
                    known,
                    found_by: Vec::new(),
                },
            }
        })
        .collect();
    Ok(Outcome {
        skipped: None,
        terms,
        hits,
    })
}

fn skipped(skip: Skip, terms: Vec<String>) -> Outcome {
    Outcome {
        skipped: Some(skip),
        terms,
        hits: Vec::new(),
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn pct(share: f64) -> u32 {
    (share.clamp(0.0, 1.0) * 100.0).round() as u32
}

/// The session note capture writes for `session` ends its file name with
/// [`capture::short_session`].
fn is_own_note(file: &Path, session: &str) -> bool {
    let short = capture::short_session(session);
    !short.is_empty()
        && file
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.ends_with(&format!("-{short}")))
}

/// The prompt's distinct words, lowercase, in order, without stopwords,
/// request words or words under three characters.
#[must_use]
pub fn words(prompt: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    prompt
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|w| w.chars().count() >= 3)
        .filter(|w| !search::is_stopword(w) && !PROMPT_WORDS.contains(&w.as_str()))
        .filter(|w| seen.insert(w.clone()))
        .collect()
}

/// The [`MAX_TERMS`] rarest of `words` that the index holds and that are
/// not too common, rarest first; ties keep the prompt's order.
///
/// A word the index lacks may be a typo (the search corrects it), but
/// prompts are full of ordinary words the notes never use, and most of
/// those are an edit or two from some indexed word. So a typo only refines
/// a prompt that already has [`MIN_TERMS`] indexed words: the first
/// [`MAX_CORRECTIONS`] unknown words are tried, those with a near match fill
/// any places left after the indexed words, and they never count toward
/// [`MIN_TERMS`] or [`ADD_MIN_TERMS`]. `corrector` is the caller's so the
/// vocabulary it reads can be reused.
///
/// A word the index lacks that names a synonym group whose other members
/// it holds counts as an indexed word, by the chunks holding those
/// members: a person wrote down that the two mean the same, which says more
/// than a near spelling does.
///
/// # Errors
/// Returns an error if the index cannot be queried.
pub fn terms(
    store: &Store,
    words: &[String],
    corrector: &mut Corrector<'_>,
    synonyms: &Synonyms,
) -> Result<Terms> {
    let mut found: Vec<(i64, usize, &String)> = Vec::new();
    let mut unknown: Vec<&String> = Vec::new();
    let mut total = 0;
    for (i, w) in words.iter().take(MAX_LOOKUPS).enumerate() {
        let Some((containing, chunks)) = search::chunks_containing(store, w)? else {
            continue;
        };
        total = chunks;
        let containing = match synonyms.expand(&Query::parse(w)).first() {
            Some(e) if containing == 0 => search::chunks_with_synonyms(store, e)?,
            _ => containing,
        };
        if containing == 0 {
            if fuzzy::correctable(w) {
                unknown.push(w);
            }
        } else if !too_common(containing, total) {
            found.push((containing, i, w));
        }
    }
    found.sort_unstable();
    found.truncate(MAX_TERMS);
    let exact = found.len();
    let mut out: Vec<String> = found.into_iter().map(|(_, _, w)| w.clone()).collect();
    if exact >= MIN_TERMS {
        let mut corrected: Vec<(i64, usize, &String)> = Vec::new();
        for (i, w) in unknown.into_iter().take(MAX_CORRECTIONS).enumerate() {
            let meant = corrector.suggest(w)?;
            if meant.is_empty() {
                continue;
            }
            let unit = Unit::AnyOf {
                typed: w.clone(),
                words: meant,
            };
            let containing = search::chunks_matching(store, &unit)?;
            if containing > 0 && !too_common(containing, total) {
                corrected.push((containing, i, w));
            }
        }
        corrected.sort_unstable();
        out.extend(
            corrected
                .into_iter()
                .take(MAX_TERMS - exact)
                .map(|(_, _, w)| w.clone()),
        );
    }
    Ok(Terms { words: out, exact })
}

/// The words a prompt is searched for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Terms {
    /// Indexed words first, then likely typos of indexed words.
    pub words: Vec<String>,
    /// How many of `words` are in the index as typed.
    pub exact: usize,
}

#[allow(clippy::cast_precision_loss)]
fn too_common(containing: i64, total: i64) -> bool {
    containing > COMMON_MIN && containing as f64 > COMMON_SHARE * total as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_drop_stopwords_request_words_and_repeats() {
        assert_eq!(
            words("Can you please look at the Auth0 reset flow? The reset email is late."),
            vec!["auth0", "reset", "flow", "email", "late"]
        );
        assert!(words("yes do it").is_empty());
    }

    #[test]
    fn own_session_note_is_recognised_by_its_name() {
        let f = Path::new("/p/notes/sessions/2026-12-03-12ad7fd8.md");
        assert!(is_own_note(f, "12ad7fd8-9a2b-4c1d-8e3f-0123456789ab"));
        assert!(!is_own_note(f, "aaaa1111-9a2b-4c1d-8e3f-0123456789ab"));
        assert!(!is_own_note(f, ""));
    }
}
