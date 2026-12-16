//! The open-questions line of the session brief.

#![allow(clippy::unwrap_used)]

mod common;

use common::{Fixture, fixture, write};
use kvault::brief::{self, BriefOptions};
use kvault::index::{self, IndexOptions};

fn brief_in(fx: &mut Fixture, project: &str, budget: usize) -> String {
    index::run(&fx.config, &mut fx.store, &IndexOptions::default()).unwrap();
    brief::run(
        &fx.store,
        &BriefOptions {
            cwd: fx.base.join(project),
            budget,
            recent_days: 14,
            skip: Vec::new(),
        },
    )
    .unwrap()
}

fn question_line(text: &str) -> Option<&str> {
    text.lines().find(|l| l.starts_with("Open questions:"))
}

fn question(fx: &Fixture, rel: &str, front: &str) {
    write(
        &fx.base.join(rel),
        &format!("---\nkind: question\n{front}---\n\nCan the API return store-level data?\n"),
    );
}

#[test]
fn counts_open_questions_by_who_can_answer() {
    let mut fx = fixture();
    question(&fx, "proj-a/notes/q1.md", "for: nic\ncreated: 2026-01-01\n");
    question(&fx, "proj-a/notes/q2.md", "for: Nic\ndue: 2000-01-01\n");
    question(&fx, "proj-a/notes/q3.md", "for: [karl, nic]\n");
    question(&fx, "proj-a/notes/q4.md", "");
    let text = brief_in(&mut fx, "proj-a", 2000);
    let line = question_line(&text).unwrap();
    assert!(
        line.starts_with("Open questions: 3 for nic (oldest "),
        "{line}"
    );
    assert!(
        line.contains(
            " days, 1 overdue), 1 for karl, 1 unassigned. List: `kvault list --where kind=question"
        ),
        "{line}"
    );
    // Right under the header.
    assert_eq!(text.lines().nth(1), Some(line));
}

#[test]
fn answered_dropped_and_other_projects_questions_are_not_counted() {
    let mut fx = fixture();
    question(&fx, "proj-a/notes/open.md", "for: nic\n");
    question(&fx, "proj-a/notes/answered.md", "for: nic\n");
    question(
        &fx,
        "proj-a/notes/dropped.md",
        "for: nic\nstatus: Dropped\n",
    );
    question(&fx, "proj-b/notes/elsewhere.md", "for: nic\n");
    // Answered from another project, naming the question by its team key.
    write(
        &fx.base.join("proj-b/notes/answer.md"),
        "---\nkind: answer\nanswers: proj-a/Answered.md\n---\n\nStore-level, nightly.\n",
    );
    let text = brief_in(&mut fx, "proj-a", 2000);
    let line = question_line(&text).unwrap();
    assert!(line.starts_with("Open questions: 1 for nic."), "{line}");
}

#[test]
fn no_open_questions_no_line() {
    let mut fx = fixture();
    question(&fx, "proj-a/notes/q.md", "status: answered\n");
    assert_eq!(question_line(&brief_in(&mut fx, "proj-a", 2000)), None);
}

#[test]
fn the_line_outlasts_every_note_when_the_budget_is_tight() {
    let mut fx = fixture();
    question(&fx, "proj-a/notes/q.md", "for: nic\n");
    let full = brief_in(&mut fx, "proj-a", 2000);
    assert!(full.lines().any(|l| l.starts_with("  #")), "{full}");
    let tight = brief_in(&mut fx, "proj-a", 90);
    assert!(question_line(&tight).is_some(), "{tight}");
    assert!(!tight.lines().any(|l| l.starts_with("  #")), "{tight}");
}
