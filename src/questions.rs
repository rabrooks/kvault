//! Open questions: notes with `kind: question` that nobody has answered yet.
//!
//! A question is its own note; an answer is another note, `kind: answer`,
//! whose `answers:` names the question's file. kvault never edits the
//! question to close it, so whether it is open is derived: it is open
//! unless an active answer points at it or its own `status` is `dropped` or
//! `answered`.
//!
//! `answers:` is matched on the file name, ignoring a `.md` suffix and
//! case. The same question lives at `x.md` in its author's notes root and
//! at `<project>/x.md` in the team store, so the file name is the one part
//! every copy shares. Since `kvault add` names files after titles, two
//! projects can each have a `rate-limits.md`; an answer closes a question
//! only in its own project, or in a project its `answers:` names as a
//! folder (`proj-a/rate-limits.md`). A question or answer with no project
//! matches in any.

use std::fmt::Write as _;

use crate::error::Result;
use crate::fields::{self, fold};
use crate::roots::RootKind;
use crate::store::Store;
use crate::team;

/// The team store's directory for notes shared with every project.
const TEAM_GLOBAL: &str = "_global";
/// `for:` groups named in the brief line; the rest are summed.
const LINE_GROUPS: usize = 3;
/// Shown in place of a name when a question has no `for:`.
const UNASSIGNED: &str = "unassigned";
/// A document's kind in SQL: `kind:` or `type:` as the indexer read it, else
/// `metadata.type`, which is where notes in a Claude memory root keep it.
const KIND_SQL: &str = "kv_fold(COALESCE(d.kind, json_extract(d.frontmatter, '$.metadata.type')))";
/// A root's project in SQL, `NULL` for the team store's `_global/`.
const PROJECT_SQL: &str =
    "CASE WHEN r.kind = :team AND r.project = :global THEN NULL ELSE r.project END";

/// Id, path, frontmatter, project and time written of a question note.
type QuestionRow = (i64, String, Option<String>, Option<String>, Option<String>);

/// One open question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenQuestion {
    pub doc_id: i64,
    pub rel_path: String,
    /// Who can answer it, as written; empty when `for:` is absent.
    pub for_: Vec<String>,
    /// Whole days since it was written.
    pub age_days: i64,
    /// `due:` is a date before today.
    pub overdue: bool,
}

/// The open questions of a project: its own notes, the team store's notes
/// for it, and notes with no project (global roots and the team store's
/// `_global/`). With no project, only those with no project. A team copy of
/// one of this person's own notes is left out, so a shared question counts
/// once. Oldest first.
///
/// # Errors
/// Returns an error if the index cannot be read.
pub fn open(store: &Store, project: Option<&str>) -> Result<Vec<OpenQuestion>> {
    let answers = answers(store)?;
    let scope = match project {
        Some(_) => {
            "(r.project = :project OR r.project IS NULL OR (r.kind = :team AND r.project = :global))"
        }
        None => {
            "(:project IS NULL AND (r.project IS NULL OR (r.kind = :team AND r.project = :global)))"
        }
    };
    // A team copy's file is as new as the last sync; when it was shared is
    // the closer bound on when it was written.
    let sql = format!(
        "SELECT d.id, d.rel_path, d.frontmatter, {PROJECT_SQL},
                MIN(COALESCE(d.created, json_extract(d.frontmatter, '$.shared_at')),
                    COALESCE(json_extract(d.frontmatter, '$.shared_at'), d.created)) AS born
         FROM docs d JOIN roots r ON r.id = d.root_id
         WHERE d.active = 1 AND r.present = 1 AND {scope}
           AND {KIND_SQL} = 'question'
         ORDER BY born, d.rel_path"
    );
    let rows: Vec<QuestionRow> = store
        .conn()
        .prepare(&sql)?
        .query_map(
            rusqlite::named_params! {
                ":project": project,
                ":team": RootKind::Team.as_str(),
                ":global": TEAM_GLOBAL,
            },
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?
        .collect::<std::result::Result<_, _>>()?;

    let now = jiff::Timestamp::now();
    let today = jiff::Zoned::now().date();
    let mut out = Vec::new();
    for (doc_id, rel_path, frontmatter, own_project, born) in rows {
        let fm: serde_json::Value = frontmatter
            .and_then(|f| serde_json::from_str(&f).ok())
            .unwrap_or_default();
        let closed = fields::values_at(&fm, &["status".to_owned()])
            .iter()
            .any(|s| matches!(fold(s).as_str(), "dropped" | "answered"));
        let name = name_key(&rel_path);
        let own_project = own_project.as_deref().map(fold);
        // The source, as its author last left it, stands for a team copy of
        // it, edited since or not.
        if closed
            || answers
                .iter()
                .any(|a| a.closes(&name, own_project.as_deref()))
            || team::has_local_source(store, doc_id)?
        {
            continue;
        }
        let age_days = born
            .and_then(|b| b.parse::<jiff::Timestamp>().ok())
            .map_or(0, |b| (now.duration_since(b).as_secs() / 86_400).max(0));
        let overdue = fields::values_at(&fm, &["due".to_owned()])
            .first()
            .and_then(|d| d.get(..10).unwrap_or(d).parse::<jiff::civil::Date>().ok())
            .is_some_and(|due| due < today);
        out.push(OpenQuestion {
            doc_id,
            rel_path,
            for_: fields::values_at(&fm, &["for".to_owned()]),
            age_days,
            overdue,
        });
    }
    Ok(out)
}

/// What one `answers:` value of an answer note points at.
struct Answer {
    /// The question's file name, as [`name_key`] folds it.
    name: String,
    /// Folders in the value, folded: one may name the question's project.
    folders: Vec<String>,
    /// The answer note's own project, folded.
    project: Option<String>,
}

impl Answer {
    fn closes(&self, name: &str, project: Option<&str>) -> bool {
        self.name == name
            && match (project, &self.project) {
                (None, _) | (_, None) => true,
                (Some(q), Some(a)) => q == a || self.folders.iter().any(|f| f == q),
            }
    }
}

/// Every `answers:` value of every active answer note in the index.
fn answers(store: &Store) -> Result<Vec<Answer>> {
    let sql = format!(
        "SELECT d.frontmatter, {PROJECT_SQL} FROM docs d JOIN roots r ON r.id = d.root_id
         WHERE d.active = 1 AND r.present = 1 AND {KIND_SQL} = 'answer'"
    );
    let rows: Vec<(String, Option<String>)> = store
        .conn()
        .prepare_cached(&sql)?
        .query_map(
            rusqlite::named_params! {
                ":team": RootKind::Team.as_str(),
                ":global": TEAM_GLOBAL,
            },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
        .collect::<std::result::Result<_, _>>()?;
    let mut out = Vec::new();
    for (frontmatter, project) in rows {
        let Ok(fm) = serde_json::from_str::<serde_json::Value>(&frontmatter) else {
            continue;
        };
        for target in fields::values_at(&fm, &["answers".to_owned()]) {
            let name = name_key(&target);
            if name.is_empty() {
                continue;
            }
            let mut folders: Vec<String> = target.split(['/', '\\']).map(fold).collect();
            folders.pop();
            out.push(Answer {
                name,
                folders,
                project: project.as_deref().map(fold),
            });
        }
    }
    Ok(out)
}

/// `acme/2026-12-12-Loyalty.MD` → `2026-12-12-loyalty`.
fn name_key(path: &str) -> String {
    let name = fold(path.rsplit(['/', '\\']).next().unwrap_or_default());
    name.strip_suffix(".md").unwrap_or(&name).to_owned()
}

/// `Open questions: 4 for nic (oldest 41 days, 1 overdue), 1 for karl-pm, +2 more`,
/// with a command to list them; `None` when there are none.
///
/// A question for several people counts under each. Groups are by `for:`
/// folded the way `--where` compares, shown as the oldest question spelled
/// it, most questions first.
#[must_use]
pub fn brief_line(questions: &[OpenQuestion]) -> Option<String> {
    struct Group<'a> {
        key: String,
        name: &'a str,
        count: usize,
        oldest: i64,
        overdue: usize,
    }
    if questions.is_empty() {
        return None;
    }
    let mut groups: Vec<Group> = Vec::new();
    for q in questions {
        // An empty key, which no name folds to, is the unassigned group.
        let names: Vec<&str> = if q.for_.is_empty() {
            vec![""]
        } else {
            q.for_.iter().map(String::as_str).collect()
        };
        let mut keys: Vec<String> = Vec::new();
        for name in names {
            let key = fold(name);
            // `for: [nic, Nic]` is one question for nic.
            if keys.contains(&key) {
                continue;
            }
            keys.push(key.clone());
            let i = groups.iter().position(|g| g.key == key).unwrap_or_else(|| {
                groups.push(Group {
                    key,
                    name,
                    count: 0,
                    oldest: 0,
                    overdue: 0,
                });
                groups.len() - 1
            });
            let g = &mut groups[i];
            g.count += 1;
            g.oldest = g.oldest.max(q.age_days);
            g.overdue += usize::from(q.overdue);
        }
    }
    // Stable: equal counts keep oldest-question order.
    groups.sort_by_key(|g| std::cmp::Reverse(g.count));

    let mut line = String::from("Open questions: ");
    for (i, g) in groups.iter().take(LINE_GROUPS).enumerate() {
        if i > 0 {
            line.push_str(", ");
        }
        if g.key.is_empty() {
            let _ = write!(line, "{} {UNASSIGNED}", g.count);
        } else {
            let _ = write!(line, "{} for {}", g.count, g.name);
        }
        let mut notes = Vec::new();
        if g.oldest >= 1 {
            let unit = if g.oldest == 1 { "day" } else { "days" };
            notes.push(format!("oldest {} {unit}", g.oldest));
        }
        if g.overdue > 0 {
            notes.push(format!("{} overdue", g.overdue));
        }
        if !notes.is_empty() {
            let _ = write!(line, " ({})", notes.join(", "));
        }
    }
    let rest: usize = groups.iter().skip(LINE_GROUPS).map(|g| g.count).sum();
    if rest > 0 {
        let _ = write!(line, ", +{rest} more");
    }
    line.push_str(". List: `kvault list --where kind=question --show for,due`");
    Some(line)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn q(for_: &[&str], age_days: i64, overdue: bool) -> OpenQuestion {
        OpenQuestion {
            doc_id: 0,
            rel_path: String::new(),
            for_: for_.iter().map(|s| (*s).to_owned()).collect(),
            age_days,
            overdue,
        }
    }

    #[test]
    fn name_key_ignores_folders_suffix_and_case() {
        assert_eq!(name_key("acme/2026-12-12-Loyalty.MD"), "2026-12-12-loyalty");
        assert_eq!(name_key(" 2026-12-12-loyalty "), "2026-12-12-loyalty");
        assert_eq!(name_key("notes\\x.md"), "x");
    }

    #[test]
    fn no_questions_no_line() {
        assert_eq!(brief_line(&[]), None);
    }

    #[test]
    fn groups_by_folded_for_most_first() {
        let line = brief_line(&[
            q(&["karl-pm"], 50, false),
            q(&["Nic"], 41, true),
            q(&["nic"], 3, false),
            q(&[], 0, false),
        ])
        .unwrap();
        assert_eq!(
            line,
            "Open questions: 2 for Nic (oldest 41 days, 1 overdue), 1 for karl-pm (oldest 50 days), \
             1 unassigned. List: `kvault list --where kind=question --show for,due`"
        );
    }

    #[test]
    fn one_name_twice_in_one_question_counts_once() {
        let line = brief_line(&[q(&["nic", "Nic"], 0, false)]).unwrap();
        assert!(line.starts_with("Open questions: 1 for nic."), "{line}");
    }

    #[test]
    fn a_question_for_two_people_counts_for_each_and_extra_groups_are_summed() {
        let line = brief_line(&[
            q(&["a", "b"], 1, false),
            q(&["c"], 0, false),
            q(&["d"], 0, false),
            q(&["e"], 0, false),
        ])
        .unwrap();
        assert!(
            line.starts_with(
                "Open questions: 1 for a (oldest 1 day), 1 for b (oldest 1 day), 1 for c, +2 more."
            ),
            "{line}"
        );
    }
}
