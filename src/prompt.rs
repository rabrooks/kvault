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
use crate::querylog::{LoggedHit, PromptHit};
use crate::search::{self, Query, SearchOptions};
use crate::store::Store;

/// Fewest words, after stopwords, for a prompt to be searched. "yes do
/// it" and "continue" carry no topic.
pub const MIN_WORDS: usize = 3;
/// Distinct words of a prompt looked up; the rest of a long paste is
/// ignored.
pub const MAX_LOOKUPS: usize = 120;
/// Words searched for.
pub const MAX_TERMS: usize = 6;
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
    let terms = terms(store, &words)?;
    if terms.len() < MIN_TERMS {
        return Ok(skipped(Skip::FewTerms, terms));
    }
    let query = Query::parse(&terms.join(" "));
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
    let coverage = search::coverage(store, &query, &ids)?.unwrap_or_default();
    let hits = hits
        .into_iter()
        .enumerate()
        .map(|(rank, h)| {
            let file = h.chunk.doc.abs_path();
            let share = coverage.get(rank).copied();
            let in_brief = session.briefed.contains(&file);
            let known = session.loaded.points_to(&file);
            let add = terms.len() >= ADD_MIN_TERMS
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
/// # Errors
/// Returns an error if the index cannot be queried.
pub fn terms(store: &Store, words: &[String]) -> Result<Vec<String>> {
    let mut found: Vec<(i64, usize, &String)> = Vec::new();
    for (i, w) in words.iter().take(MAX_LOOKUPS).enumerate() {
        let Some((containing, total)) = search::chunks_containing(store, w)? else {
            continue;
        };
        #[allow(clippy::cast_precision_loss)]
        let common = containing > COMMON_MIN && containing as f64 > COMMON_SHARE * total as f64;
        if containing > 0 && !common {
            found.push((containing, i, w));
        }
    }
    found.sort_unstable();
    Ok(found
        .into_iter()
        .take(MAX_TERMS)
        .map(|(_, _, w)| w.clone())
        .collect())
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
