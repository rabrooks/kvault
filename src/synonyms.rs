//! Synonym groups: words people have said mean the same thing, so a search
//! for one also finds notes that use another.
//!
//! Groups are written in notes, not in the config: any indexed note with
//! `kind: synonyms` in its frontmatter holds one group per list item, its
//! members separated by commas (see [`crate::markdown::SYNONYMS_KIND`]).
//! Being notes, they are edited like any other note and shared with a team
//! through the team store, with the same review a shared note gets. The
//! indexer stores each group's members; a search reads them all (a small
//! table) and expands the query, so a changed group needs no rebuild.
//!
//! Every group applies to every search, whichever note or project it came
//! from. A member is matched against the query's own words, literally or by
//! stem, so `timesheets` finds the group of `timesheet`. A member of several
//! words (`object storage`) is matched by those words in a row, or by a
//! phrase. Quoted text and `lex:` queries are exact by request and never
//! expanded.
//!
//! A run is expanded only where the notes use its other members more than
//! the run as typed (see [`crate::search::expansions`]): a word the notes
//! never use, or use less than another name for the same thing. Search then
//! runs a stream of its own, of lower weight than the literal ones, over the
//! notes that hold the query only through a synonym, so a note with the
//! words as typed still ranks on them first.

use std::collections::HashSet;

use serde::Serialize;

use crate::error::Result;
use crate::fuzzy::stem;
use crate::search::{Query, Unit};
use crate::store::Store;

/// The synonym groups of every active note in a present root.
#[derive(Debug, Clone, Default)]
pub struct Synonyms {
    /// Each group's members, each as its words. A group written in two
    /// notes (a note and the team's copy of it) is kept once.
    groups: Vec<Vec<Vec<String>>>,
}

/// A run of a query's positive units that names a group member, and the
/// other members searched for alongside it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Expansion {
    /// The first positive unit of the run.
    #[serde(skip)]
    pub start: usize,
    /// One past the last positive unit of the run.
    #[serde(skip)]
    pub end: usize,
    /// The run as typed, words joined by spaces.
    pub typed: String,
    /// The other members of every group the run names, each as its words
    /// joined by spaces, in the order written.
    pub synonyms: Vec<String>,
}

impl Expansion {
    /// The synonyms as `FTS5` alternatives to the run. Literally, a word
    /// is prefix-matched the way a bare query word is; as stems (`stems`),
    /// for `chunks_stem`, each word is its stem. Several words are a phrase.
    #[must_use]
    pub fn fts(&self, stems: bool) -> Vec<String> {
        self.synonyms
            .iter()
            .map(|s| {
                if stems {
                    let words: Vec<String> = s.split(' ').map(stem).collect();
                    format!("\"{}\"", words.join(" "))
                } else if s.contains(' ') {
                    format!("\"{s}\"")
                } else if s.chars().count() >= crate::search::PREFIX_MIN_LEN {
                    format!("\"{s}\"*")
                } else {
                    format!("\"{s}\"")
                }
            })
            .collect()
    }
}

impl Synonyms {
    /// Read every group from the index.
    ///
    /// # Errors
    /// Returns an error if the index cannot be read.
    pub fn load(store: &Store) -> Result<Self> {
        let mut stmt = store.conn().prepare_cached(
            "SELECT s.doc_id, s.grp, s.term FROM synonyms s
             JOIN docs d ON d.id = s.doc_id JOIN roots r ON r.id = d.root_id
             WHERE d.active = 1 AND r.present = 1
             ORDER BY r.path, d.rel_path, s.grp, s.rowid",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut groups: Vec<Vec<String>> = Vec::new();
        let mut last = None;
        for row in rows {
            let (doc, grp, term) = row?;
            if last != Some((doc, grp)) {
                groups.push(Vec::new());
                last = Some((doc, grp));
            }
            if let Some(g) = groups.last_mut() {
                g.push(term);
            }
        }
        Ok(Self::from_groups(groups))
    }

    /// Groups from members as written (each normalised to lowercase words).
    #[must_use]
    pub fn from_groups(groups: Vec<Vec<String>>) -> Self {
        let mut out: Vec<Vec<Vec<String>>> = Vec::new();
        let mut seen: Vec<Vec<String>> = Vec::new();
        for group in groups {
            let members: Vec<Vec<String>> = group
                .iter()
                .map(|m| crate::search::alnum_runs(m))
                .filter(|w| !w.is_empty())
                .collect();
            let mut key: Vec<String> = members.iter().map(|m| m.join(" ")).collect();
            key.sort();
            key.dedup();
            if key.len() < 2 || seen.contains(&key) {
                continue;
            }
            seen.push(key);
            out.push(members);
        }
        Self { groups: out }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    /// Every group, each member as its words joined by spaces.
    #[must_use]
    pub fn groups(&self) -> Vec<Vec<String>> {
        self.groups
            .iter()
            .map(|g| g.iter().map(|m| m.join(" ")).collect())
            .collect()
    }

    /// The other members of every group with a member spelled `words` (by
    /// stem), in the order written, each once and never `words` itself.
    fn others(&self, words: &[String]) -> Vec<String> {
        let key: Vec<String> = words.iter().map(|w| stem(w)).collect();
        let mut out: Vec<String> = Vec::new();
        for group in &self.groups {
            if !group.iter().any(|m| stems(m) == key) {
                continue;
            }
            for m in group {
                if stems(m) != key {
                    let joined = m.join(" ");
                    if !out.contains(&joined) {
                        out.push(joined);
                    }
                }
            }
        }
        out
    }

    /// Lengths, in words, of the members, longest first: a query is matched
    /// against the longest member first, so `object storage` is one run, not
    /// two words of which `storage` might name another group.
    fn lengths(&self) -> Vec<usize> {
        let mut lens: Vec<usize> = self.groups.iter().flatten().map(Vec::len).collect();
        lens.sort_unstable_by(|a, b| b.cmp(a));
        lens.dedup();
        lens
    }

    /// The runs of `query`'s positive units that name a group member, in
    /// order and never overlapping. Empty for a `lex:` query.
    #[must_use]
    pub fn expand(&self, query: &Query) -> Vec<Expansion> {
        if self.groups.is_empty() || query.lexical.is_some() {
            return Vec::new();
        }
        let lengths = self.lengths();
        let units = &query.positive;
        let mut out = Vec::new();
        let mut i = 0;
        while i < units.len() {
            let mut matched = None;
            for &len in &lengths {
                let Some(words) = run_words(&units[i..], len) else {
                    continue;
                };
                let others = self.others(&words.0);
                if !others.is_empty() {
                    matched = Some((words.1, words.0, others));
                    break;
                }
            }
            match matched {
                Some((n, words, synonyms)) => {
                    out.push(Expansion {
                        start: i,
                        end: i + n,
                        typed: words.join(" "),
                        synonyms,
                    });
                    i += n;
                }
                None => i += 1,
            }
        }
        out
    }
}

/// A note's synonym groups, for listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Listed {
    /// `[project/]<root dir name>/<rel_path>`.
    pub path: String,
    /// Each group's members as written in the index.
    pub groups: Vec<Vec<String>>,
}

/// Every note that holds synonym groups, in root and path order, each with
/// its groups. A group written in two notes is listed under both.
///
/// # Errors
/// Returns an error if the index cannot be read.
pub fn list(store: &Store) -> Result<Vec<Listed>> {
    let mut stmt = store.conn().prepare_cached(
        "SELECT r.path, r.project, d.rel_path, s.grp, s.term FROM synonyms s
         JOIN docs d ON d.id = s.doc_id JOIN roots r ON r.id = d.root_id
         WHERE d.active = 1 AND r.present = 1
         ORDER BY r.path, d.rel_path, s.grp, s.rowid",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, String>(4)?,
        ))
    })?;
    let mut out: Vec<Listed> = Vec::new();
    let mut last_group = None;
    for row in rows {
        let (root, project, rel, grp, term) = row?;
        let path = crate::search::display_path(&root, project.as_deref(), &rel);
        if out.last().is_none_or(|l| l.path != path) {
            out.push(Listed {
                path: path.clone(),
                groups: Vec::new(),
            });
            last_group = None;
        }
        let Some(note) = out.last_mut() else { continue };
        if last_group != Some(grp) {
            note.groups.push(Vec::new());
            last_group = Some(grp);
        }
        if let Some(g) = note.groups.last_mut() {
            g.push(term);
        }
    }
    Ok(out)
}

fn stems(words: &[String]) -> Vec<String> {
    words.iter().map(|w| stem(w)).collect()
}

/// The first `len` words of `units`, and how many units they took: a run of
/// single unquoted words, or one unquoted phrase of exactly `len` words.
/// `None` when the units do not start with such a run.
fn run_words(units: &[Unit], len: usize) -> Option<(Vec<String>, usize)> {
    match units.first()? {
        Unit::Phrase {
            words,
            quoted: false,
        } if words.len() == len => return Some((words.clone(), 1)),
        _ => {}
    }
    let mut words = Vec::with_capacity(len);
    for unit in units.get(..len)? {
        match unit {
            Unit::Term { word, .. } if !unit.is_quoted() => words.push(word.clone()),
            _ => return None,
        }
    }
    Some((words, len))
}

/// One line naming each expansion, for output read by a person or an agent:
/// `Also searched for "timesheet" (a synonym of "timecard").` `None` when
/// nothing was expanded.
#[must_use]
pub fn describe(expansions: &[Expansion]) -> Option<String> {
    if expansions.is_empty() {
        return None;
    }
    let mut seen: HashSet<&str> = HashSet::new();
    let parts: Vec<String> = expansions
        .iter()
        .filter(|e| seen.insert(e.typed.as_str()))
        .map(|e| {
            let syns: Vec<String> = e.synonyms.iter().map(|s| format!("\"{s}\"")).collect();
            let what = if e.synonyms.len() == 1 {
                "a synonym"
            } else {
                "synonyms"
            };
            format!("{} ({what} of \"{}\")", syns.join(" or "), e.typed)
        })
        .collect();
    Some(format!("Also searched for {}.", parts.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn syn(groups: &[&[&str]]) -> Synonyms {
        Synonyms::from_groups(
            groups
                .iter()
                .map(|g| g.iter().map(|m| (*m).to_owned()).collect())
                .collect(),
        )
    }

    #[test]
    fn a_word_expands_to_the_rest_of_its_group() {
        let s = syn(&[&["timecard", "timesheet", "time card"]]);
        let e = s.expand(&Query::parse("approve timecard"));
        assert_eq!(
            e,
            vec![Expansion {
                start: 1,
                end: 2,
                typed: "timecard".into(),
                synonyms: vec!["timesheet".into(), "time card".into()],
            }]
        );
    }

    #[test]
    fn members_match_by_stem() {
        let s = syn(&[&["timesheet", "timecard"]]);
        let e = s.expand(&Query::parse("timesheets"));
        assert_eq!(e[0].synonyms, vec!["timecard"]);
    }

    #[test]
    fn several_words_in_a_row_name_one_member() {
        let s = syn(&[&["s3", "object storage"], &["storage", "disk"]]);
        let e = s.expand(&Query::parse("object storage lifecycle"));
        assert_eq!(e.len(), 1);
        assert_eq!((e[0].start, e[0].end), (0, 2));
        assert_eq!(e[0].synonyms, vec!["s3"]);
        let e = s.expand(&Query::parse("s3 policy"));
        assert_eq!(e[0].synonyms, vec!["object storage"]);
    }

    #[test]
    fn a_compound_token_is_a_phrase_member() {
        let s = syn(&[&["gpu fleet", "rental budget"]]);
        let e = s.expand(&Query::parse("gpu-fleet costs"));
        assert_eq!((e[0].start, e[0].end), (0, 1));
        assert_eq!(e[0].synonyms, vec!["rental budget"]);
    }

    #[test]
    fn quoted_and_lex_queries_are_never_expanded() {
        let s = syn(&[&["timecard", "timesheet"]]);
        assert!(s.expand(&Query::parse("\"timecard\"")).is_empty());
        assert!(s.expand(&Query::parse("lex: timecard")).is_empty());
    }

    #[test]
    fn a_group_written_twice_is_kept_once() {
        let s = syn(&[&["a1", "b1"], &["B1", "a1"], &["only"]]);
        assert_eq!(s.groups(), vec![vec!["a1".to_owned(), "b1".to_owned()]]);
    }

    #[test]
    fn a_word_in_two_groups_takes_both() {
        let s = syn(&[&["k8s", "kubernetes"], &["kubernetes", "kube"]]);
        let e = s.expand(&Query::parse("kubernetes"));
        assert_eq!(e[0].synonyms, vec!["k8s", "kube"]);
    }

    #[test]
    fn describe_names_each_expansion() {
        let s = syn(&[&["timecard", "timesheet"]]);
        let e = s.expand(&Query::parse("timecard"));
        assert_eq!(
            describe(&e).as_deref(),
            Some("Also searched for \"timesheet\" (a synonym of \"timecard\").")
        );
        assert!(describe(&[]).is_none());
    }
}
