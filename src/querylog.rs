//! The query log: one `JSON` line per `search` or `recall`, per session
//! brief injected, per session that completed a turn, and per listed note
//! the session then used.
//!
//! It is the evidence for whether retrieval helps: how many sessions there
//! were, which of them searched, what came back and at what cost, and
//! whether any of it, or anything the brief listed, was opened afterwards. It lives
//! beside the hook log rather than in the index, which is derived and may be
//! deleted at any time. Writing it is best effort; a search never fails
//! because its log line could not be written.
//!
//! A result counts as used when, after it was listed and in the same session,
//! it was fetched with `kvault get`, its file was read by a file tool, its
//! path appeared in a shell command that did not only write to it, or the
//! assistant's text named it. Writing a note is not using it. Use lines are
//! written by the Stop and `PreCompact` hooks from the transcript, once per
//! (query, result, how).
//!
//! A `prompt` line records what a search on the user's prompt found, in
//! shadow: nothing was added to the agent's context, so a later use of one of
//! its notes means the session reached that note without help. Those uses
//! are logged like the brief's, `from: prompt`.
//!
//! A note the brief listed may have been reached another way: a file the
//! harness loaded at start names it, or a prompt or a tool's output named it
//! before the agent first used it. Such a use is logged with its
//! [`Prior`], and the report does not credit it to the brief.

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::capture::{Action, ActionKind, Transcript};
use crate::config::Config;
use crate::error::Result;

/// Environment variables that carry the session id into the shells an agent
/// runs, which is what ties a query to the transcript that used it, with
/// the harness each one means. `KVAULT_SESSION_ID` is for adapters of
/// agents that set none of their own.
///
/// The first one set wins. An agent started from another agent's shell
/// inherits the outer agent's variable along with setting its own, so the
/// order decides which session a query belongs to. Claude Code comes last:
/// it is the agent the others are most often started from (`pi -p` or
/// `opencode run` in its Bash tool), and seldom the one started inside them.
pub const SESSION_ENVS: [(&str, Option<&str>); 4] = [
    ("KVAULT_SESSION_ID", None),
    ("PI_SESSION_ID", Some("pi")),
    ("OPENCODE_SESSION_ID", Some("opencode")),
    ("CLAUDE_CODE_SESSION_ID", Some("claude")),
];

/// The session the current process runs in, and its harness when known.
#[must_use]
pub fn session_from_env() -> Option<(String, Option<&'static str>)> {
    SESSION_ENVS.iter().find_map(|&(var, harness)| {
        std::env::var(var)
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| (s, harness))
    })
}

/// Results recorded per query; ranks past this are one-line references.
pub const MAX_HITS: usize = 20;

/// A relative path shorter than this is too likely to match by accident.
const MIN_RELATIVE_LEN: usize = 12;

/// One result of a logged query.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoggedHit {
    /// Short chunk id, as printed.
    pub id: String,
    /// Display path, as printed.
    pub path: String,
    /// Absolute path of the file.
    pub file: PathBuf,
    /// Brief only: a file the harness loaded at session start names it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub known: bool,
    /// A `recall` of several phrasings only: which of them found it, as
    /// indices into the query's `phrasings`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub found_by: Vec<usize>,
}

/// A line of the log.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Query(QueryEvent),
    Use(UseEvent),
    Brief(BriefEvent),
    Session(SessionEvent),
    Prompt(PromptEvent),
}

impl Event {
    /// When the event was recorded.
    #[must_use]
    pub fn at(&self) -> &str {
        match self {
            Self::Query(e) => &e.at,
            Self::Use(e) => &e.at,
            Self::Brief(e) => &e.at,
            Self::Session(e) => &e.at,
            Self::Prompt(e) => &e.at,
        }
    }
}

/// The version stamped on new lines, so results from different builds are
/// not pooled blindly.
#[must_use]
pub fn version() -> Option<String> {
    Some(env!("CARGO_PKG_VERSION").to_owned())
}

/// A session brief was injected at `SessionStart`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BriefEvent {
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub session: String,
    /// The agent that asked for the brief; absent in logs older than 0.4.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// `startup`, `clear` or `compact`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Tokens of the brief, by the index's counter.
    pub tokens: usize,
    /// Size of the index it was built from.
    pub docs: i64,
    pub chunks: i64,
    pub roots: i64,
    /// The notes the brief listed.
    pub hits: Vec<LoggedHit>,
}

/// The user sent a prompt and kvault searched it, in shadow: the hits are
/// what it would have offered, and none were shown to the agent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PromptEvent {
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// The session's project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Length of the prompt in characters. The prompt itself is not kept.
    pub chars: usize,
    /// Why no search ran: `command`, `short` or `few_terms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    /// The words of the prompt searched for, rarest in the index first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub terms: Vec<String>,
    /// Some hit passed the bar for being added to the context.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub would_add: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    /// The best hits, best first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hits: Vec<PromptHit>,
}

/// One hit of a prompt search.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PromptHit {
    #[serde(flatten)]
    pub hit: LoggedHit,
    /// The hit's project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Share of the searched terms the hit contains, in hundredths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_pct: Option<u32>,
    /// The session's brief listed it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_brief: bool,
    /// It passed the bar for being added to the context.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub add: bool,
}

impl PromptHit {
    /// A note from a project other than the session's.
    #[must_use]
    pub fn elsewhere(&self, session_project: Option<&str>) -> bool {
        self.project.is_some() && self.project.as_deref() != session_project
    }
}

/// A session completed a turn. Written once per session, by the first Stop
/// or `PreCompact` hook, so sessions can be counted whether or not they
/// searched.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionEvent {
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueryEvent {
    /// When the query ran (RFC 3339, UTC).
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// `search` or `recall`.
    pub command: String,
    /// The query; for a `recall` of several phrasings, the first of them.
    pub query: String,
    /// `recall` only: every phrasing, the first included, when there were
    /// several. Absent for one phrasing, and in older logs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub phrasings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// `recall` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Absent when the command was not run from an agent's session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The agent whose session ran the command, when its variable says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// Hits found, which may exceed the hits listed.
    pub total: usize,
    /// `recall` only: the reply was a weak match, references only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub weak: bool,
    /// `recall` only: the best share of the query in the top hits, in
    /// hundredths, when that is meaningful.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_pct: Option<u32>,
    /// `recall` only: tokens printed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<usize>,
    /// Milliseconds the command spent searching and packing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    /// The hits shown, best first, at most [`MAX_HITS`].
    pub hits: Vec<LoggedHit>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UseEvent {
    /// When the hook recorded it.
    pub at: String,
    pub session: String,
    /// `at` of the query or brief that listed the note.
    pub query_at: String,
    /// What listed it.
    #[serde(default)]
    pub from: Source,
    pub id: String,
    pub how: How,
    /// Brief only: how the session could have reached the note without the
    /// brief. Absent when the brief is the only way it was named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior: Option<Prior>,
    /// A `recall` of several phrasings only: which of them found the note,
    /// copied from the query line so the use line answers on its own
    /// whether the extra phrasings earned their cost.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub found_by: Vec<usize>,
}

/// How a session came to know of a note other than from the brief.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Prior {
    /// A file the harness loaded at start (`CLAUDE.md`, `AGENTS.md`,
    /// `MEMORY.md`) names it or its directory.
    Pointed,
    /// A prompt, or the output of a tool call other than kvault, named it
    /// before the agent first used it.
    Seen,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    #[default]
    Query,
    Brief,
    /// A prompt search, in shadow: the session was never shown the note.
    Prompt,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum How {
    /// `kvault get <id>`.
    Get,
    /// A file tool read the file.
    File,
    /// A shell command named the file.
    Shell,
    /// The assistant's text named the file or the id.
    Cited,
}

/// A query to record, before the session and time are filled in.
pub struct NewQuery<'a> {
    pub command: &'a str,
    pub query: &'a str,
    /// Every phrasing when there were several; empty otherwise.
    pub phrasings: Vec<String>,
    pub project: Option<&'a str>,
    pub budget: Option<usize>,
    pub total: usize,
    pub weak: bool,
    /// In `[0, 1]`.
    pub coverage: Option<f64>,
    pub tokens: Option<usize>,
    pub elapsed: std::time::Duration,
    pub hits: Vec<LoggedHit>,
}

/// Append a query to the log at the configured location, if enabled.
/// Failures are ignored.
pub fn record(config: &Config, q: NewQuery<'_>) {
    if !config.query_log.enabled {
        return;
    }
    let Some(path) = Config::query_log_path() else {
        return;
    };
    let mut hits = q.hits;
    hits.truncate(MAX_HITS);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let coverage_pct = q
        .coverage
        .map(|c| (c.clamp(0.0, 1.0) * 100.0).round() as u32);
    let (session, harness) = session_from_env().unzip();
    let event = Event::Query(QueryEvent {
        at: jiff::Timestamp::now().to_string(),
        version: version(),
        command: q.command.to_owned(),
        query: q.query.to_owned(),
        phrasings: q.phrasings,
        project: q.project.map(str::to_owned),
        budget: q.budget,
        cwd: std::env::current_dir().ok(),
        session,
        harness: harness.flatten().map(str::to_owned),
        total: q.total,
        weak: q.weak,
        coverage_pct,
        tokens: q.tokens,
        ms: Some(u64::try_from(q.elapsed.as_millis()).unwrap_or(u64::MAX)),
        hits,
    });
    let _ = append(&path, &[event]);
}

/// Append a brief injection to the log at the configured location, if
/// enabled. Failures are ignored.
pub fn record_brief(config: &Config, mut event: BriefEvent) {
    if !config.query_log.enabled || event.session.is_empty() {
        return;
    }
    let Some(path) = Config::query_log_path() else {
        return;
    };
    event.hits.truncate(MAX_HITS);
    let _ = append(&path, &[Event::Brief(event)]);
}

/// Append a prompt search to the log at the configured location, if
/// enabled. Failures are ignored.
pub fn record_prompt(config: &Config, event: PromptEvent) {
    if !config.query_log.enabled || event.session.is_empty() {
        return;
    }
    let Some(path) = Config::query_log_path() else {
        return;
    };
    let _ = append(&path, &[Event::Prompt(event)]);
}

/// Append events, one line each, in a single write so concurrent writers
/// do not interleave within a line.
///
/// # Errors
/// Returns an error if the file cannot be opened or written.
pub fn append(path: &Path, events: &[Event]) -> Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let mut buf = String::new();
    for e in events {
        buf.push_str(&serde_json::to_string(e).map_err(|e| crate::Error::Other(e.into()))?);
        buf.push('\n');
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(buf.as_bytes())?;
    Ok(())
}

/// Every parseable line of the log; a missing file is an empty log.
///
/// # Errors
/// Returns an error if the file exists but cannot be read.
pub fn read(path: &Path) -> Result<Vec<Event>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    Ok(text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect())
}

/// The parseable lines of the log that mention `session`. The log holds
/// every session there has been and this runs on every turn of every one,
/// so lines are skipped on a substring check without being parsed; a false
/// positive (the id inside a path or a query) is parsed and then ignored by
/// the caller's own match on the session.
///
/// # Errors
/// Returns an error if the file exists but cannot be read.
pub fn read_session(path: &Path, session: &str) -> Result<Vec<Event>> {
    use std::io::BufRead as _;
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut events = Vec::new();
    let mut reader = std::io::BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if !line.windows(session.len()).any(|w| w == session.as_bytes()) {
            continue;
        }
        if let Ok(event) = serde_json::from_slice(&line) {
            events.push(event);
        }
    }
    Ok(events)
}

/// Record that this session completed a turn, once, and which notes its
/// queries and briefs listed that the transcript shows were then used.
/// Returns how many lines were added; none are repeated when the hook runs
/// again on a longer transcript.
///
/// # Errors
/// Returns an error if the log cannot be read or written.
pub fn mark_used(
    path: &Path,
    session: &str,
    cwd: Option<&Path>,
    transcript: &Transcript,
) -> Result<usize> {
    if session.is_empty() {
        return Ok(0);
    }
    let events = read_session(path, session)?;
    let known: HashSet<(&str, &str, How)> = events
        .iter()
        .filter_map(|e| match e {
            Event::Use(u) if u.session == session => {
                Some((u.query_at.as_str(), u.id.as_str(), u.how))
            }
            _ => None,
        })
        .collect();
    let now = jiff::Timestamp::now().to_string();
    let mut new = Vec::new();
    if !events
        .iter()
        .any(|e| matches!(e, Event::Session(s) if s.session == session))
    {
        new.push(Event::Session(SessionEvent {
            at: now.clone(),
            version: version(),
            session: session.to_owned(),
            cwd: cwd.map(Path::to_path_buf),
        }));
    }
    // (listed at, listed from where, by what, the notes)
    let listings = events.iter().filter_map(|e| match e {
        Event::Query(q) if q.session.as_deref() == Some(session) => Some((
            &q.at,
            q.cwd.as_deref(),
            Source::Query,
            q.hits.iter().collect::<Vec<_>>(),
        )),
        Event::Brief(b) if b.session == session => Some((
            &b.at,
            b.cwd.as_deref(),
            Source::Brief,
            b.hits.iter().collect(),
        )),
        Event::Prompt(p) if p.session == session && !p.hits.is_empty() => Some((
            &p.at,
            p.cwd.as_deref(),
            Source::Prompt,
            p.hits.iter().map(|h| &h.hit).collect(),
        )),
        _ => None,
    });
    for (at, listed_cwd, from, hits) in listings {
        let later: Vec<&Action> = transcript
            .actions
            .iter()
            .filter(|a| is_after(a.at.as_deref(), at))
            .collect();
        for hit in hits {
            let found = uses(hit, listed_cwd, &later);
            let Some(first) = found.iter().map(|&(_, i)| i).min() else {
                continue;
            };
            let prior = match from {
                Source::Query => None,
                Source::Brief | Source::Prompt if hit.known => Some(Prior::Pointed),
                Source::Brief | Source::Prompt => {
                    named_before(hit, listed_cwd, &later[..first]).then_some(Prior::Seen)
                }
            };
            for (how, _) in found {
                if !known.contains(&(at.as_str(), hit.id.as_str(), how)) {
                    new.push(Event::Use(UseEvent {
                        at: now.clone(),
                        session: session.to_owned(),
                        query_at: at.clone(),
                        from,
                        id: hit.id.clone(),
                        how,
                        prior,
                        found_by: hit.found_by.clone(),
                    }));
                }
            }
        }
    }
    append(path, &new)?;
    Ok(new.len())
}

/// Whether an action stamped `at` happened after `query_at`. An action
/// with no usable timestamp is not counted: a read that came before the
/// query is not a use of its results.
fn is_after(at: Option<&str>, query_at: &str) -> bool {
    let parse = |s: &str| s.parse::<jiff::Timestamp>().ok();
    match (at.and_then(parse), parse(query_at)) {
        (Some(a), Some(q)) => a > q,
        _ => false,
    }
}

/// The names a transcript might use for `hit`: its path, from `~`, and
/// relative to `cwd` when that is long enough not to match by accident.
fn names(hit: &LoggedHit, cwd: Option<&Path>) -> Vec<String> {
    let mut names: Vec<String> = vec![hit.file.to_string_lossy().into_owned()];
    if let Some(home) = directories::BaseDirs::new()
        && let Ok(rest) = hit.file.strip_prefix(home.home_dir())
    {
        names.push(format!("~/{}", rest.to_string_lossy()));
    }
    if let Some(rel) = cwd.and_then(|c| hit.file.strip_prefix(c).ok()) {
        let rel = rel.to_string_lossy();
        if rel.len() >= MIN_RELATIVE_LEN {
            names.push(rel.into_owned());
        }
    }
    names
}

/// The ways `later` actions used `hit`, each once, with the index of the
/// first action that used it that way.
fn uses(hit: &LoggedHit, cwd: Option<&Path>, later: &[&Action]) -> Vec<(How, usize)> {
    let file = hit.file.to_string_lossy();
    let names = names(hit, cwd);
    let mentions = |text: &str| names.iter().any(|n| text.contains(n.as_str()));
    let mut found: Vec<(How, usize)> = Vec::new();
    let mut add = |how, i| {
        if !found.iter().any(|&(h, _)| h == how) {
            found.push((how, i));
        }
    };
    for (i, a) in later.iter().enumerate() {
        match a.kind {
            ActionKind::File => {
                if a.text == file || names.iter().any(|n| a.text.ends_with(n.as_str())) {
                    add(How::File, i);
                }
            }
            ActionKind::Shell => {
                if a.text.contains("kvault get") && a.text.contains(hit.id.as_str()) {
                    add(How::Get, i);
                } else if names.iter().any(|n| reads_in_shell(&a.text, n)) {
                    add(How::Shell, i);
                }
            }
            ActionKind::Said => {
                if mentions(&a.text) || a.text.contains(&format!("#{}", hit.id)) {
                    add(How::Cited, i);
                }
            }
            ActionKind::Edit | ActionKind::Prompt | ActionKind::Output => {}
        }
    }
    found
}

/// Whether a prompt or a tool's output in `before` named `hit`.
fn named_before(hit: &LoggedHit, cwd: Option<&Path>, before: &[&Action]) -> bool {
    let names = names(hit, cwd);
    before.iter().any(|a| {
        matches!(a.kind, ActionKind::Prompt | ActionKind::Output)
            && names.iter().any(|n| a.text.contains(n.as_str()))
    })
}

/// Whether `cmd` names `name` other than only to write to it. Each part
/// of a compound command is judged alone: a part that edits files in place
/// (`sed -i`, `perl -i`) writes, as does a name that is the target of `>`,
/// `>>` or `tee`.
fn reads_in_shell(cmd: &str, name: &str) -> bool {
    if !cmd.contains(name) {
        return false;
    }
    cmd.split(['\n', ';', '|', '&'])
        .filter(|part| part.contains(name))
        .filter(|part| {
            !["sed -i", "perl -i", "perl -pi"]
                .iter()
                .any(|w| part.contains(w))
        })
        .any(|part| {
            part.match_indices(name).any(|(at, _)| {
                // The word the name is the tail of: `notes/a.md` inside
                // `/work/notes/a.md` is judged by what precedes the path.
                let word = part[..at]
                    .rfind(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '>'))
                    .map_or(0, |i| i + 1);
                let before = part[..word].trim_end_matches(['"', '\'', ' ']);
                !(before.ends_with('>') || before.ends_with("tee") || before.ends_with("-a"))
            })
        })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn query(at: &str, session: &str) -> Event {
        Event::Query(QueryEvent {
            at: at.to_owned(),
            version: version(),
            command: "recall".to_owned(),
            query: "replica sku".to_owned(),
            phrasings: Vec::new(),
            project: None,
            budget: Some(1500),
            cwd: Some(PathBuf::from("/work/app")),
            session: Some(session.to_owned()),
            harness: Some("claude".to_owned()),
            total: 2,
            weak: false,
            coverage_pct: Some(80),
            tokens: Some(900),
            ms: Some(4),
            hits: vec![
                LoggedHit {
                    id: "aaaa1111".to_owned(),
                    path: "app/notes/plans/replica-sizing.md".to_owned(),
                    file: PathBuf::from("/work/app/notes/plans/replica-sizing.md"),
                    known: false,
                    found_by: Vec::new(),
                },
                LoggedHit {
                    id: "bbbb2222".to_owned(),
                    path: "app/todo.md".to_owned(),
                    file: PathBuf::from("/work/app/todo.md"),
                    known: false,
                    found_by: Vec::new(),
                },
            ],
        })
    }

    #[test]
    fn read_session_keeps_only_lines_naming_the_session() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("queries.jsonl");
        append(
            &path,
            &[
                query("2026-11-20T10:00:00Z", "sess-one"),
                query("2026-11-20T10:01:00Z", "sess-two"),
                query("2026-11-20T10:02:00Z", "sess-one"),
            ],
        )
        .unwrap();
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("not json but mentions sess-one\n");
        std::fs::write(&path, text).unwrap();
        assert_eq!(read(&path).unwrap().len(), 3);
        let mine = read_session(&path, "sess-one").unwrap();
        assert_eq!(mine.len(), 2);
        assert!(
            mine.iter()
                .all(|e| matches!(e, Event::Query(q) if q.session.as_deref() == Some("sess-one")))
        );
        assert!(
            read_session(&tmp.path().join("missing"), "x")
                .unwrap()
                .is_empty()
        );
    }

    fn action(at: &str, kind: ActionKind, text: &str) -> Action {
        Action {
            at: Some(at.to_owned()),
            kind,
            text: text.to_owned(),
        }
    }

    fn uses_in(path: &Path) -> Vec<(String, How)> {
        read(path)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e {
                Event::Use(u) => Some((u.id, u.how)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn lines_from_before_phrasings_still_parse() {
        let old: Event = serde_json::from_str(
            r#"{"event":"query","at":"2026-11-20T10:01:00Z","version":"0.5.0","command":"recall","query":"q","session":"s1","total":1,"hits":[{"id":"aaaa1111","path":"p/a.md","file":"/work/p/a.md"}]}"#,
        )
        .unwrap();
        let Event::Query(q) = old else {
            panic!("{old:?}")
        };
        assert!(q.phrasings.is_empty());
        assert!(q.hits[0].found_by.is_empty());
        let used: Event = serde_json::from_str(
            r#"{"event":"use","at":"2026-11-20T10:04:00Z","session":"s1","query_at":"2026-11-20T10:01:00Z","from":"query","id":"aaaa1111","how":"get"}"#,
        )
        .unwrap();
        let Event::Use(u) = used else {
            panic!("{used:?}")
        };
        assert!(u.found_by.is_empty());
        // And a line written today for one phrasing reads exactly as before.
        let line = serde_json::to_string(&query("2026-11-20T10:00:00Z", "s1")).unwrap();
        assert!(
            !line.contains("phrasings") && !line.contains("found_by"),
            "{line}"
        );
    }

    #[test]
    fn events_round_trip_one_per_line() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state/queries.jsonl");
        let q = query("2026-11-20T10:00:00Z", "s1");
        append(&path, std::slice::from_ref(&q)).unwrap();
        append(&path, std::slice::from_ref(&q)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.starts_with(r#"{"event":"query","at":"2026-11-20T10:00:00Z""#));
        assert_eq!(read(&path).unwrap(), vec![q.clone(), q]);
        assert!(read(&tmp.path().join("absent.jsonl")).unwrap().is_empty());
    }

    #[test]
    fn uses_after_the_query_are_marked_once() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("queries.jsonl");
        append(&path, &[query("2026-11-20T10:00:00Z", "s1")]).unwrap();
        let mut t = Transcript {
            actions: vec![
                // Before the query: not a use of its results.
                action(
                    "2026-11-20T09:59:00.000Z",
                    ActionKind::File,
                    "/work/app/todo.md",
                ),
                action(
                    "2026-11-20T10:00:05.250Z",
                    ActionKind::Shell,
                    "kvault get aaaa1111 | head",
                ),
                action(
                    "2026-11-20T10:00:09Z",
                    ActionKind::Shell,
                    "sed -n 1,40p notes/plans/replica-sizing.md",
                ),
                action(
                    "2026-11-20T10:00:20Z",
                    ActionKind::Said,
                    "The sizing note (#aaaa1111) says the replica drives the SKU.",
                ),
            ],
            ..Transcript::default()
        };
        // Three uses and the line that says the session happened.
        assert_eq!(mark_used(&path, "s1", None, &t).unwrap(), 4);
        assert_eq!(
            uses_in(&path),
            vec![
                ("aaaa1111".to_owned(), How::Get),
                ("aaaa1111".to_owned(), How::Shell),
                ("aaaa1111".to_owned(), How::Cited),
            ]
        );
        // The hook runs again on every Stop.
        assert_eq!(mark_used(&path, "s1", None, &t).unwrap(), 0);
        t.actions.push(action(
            "2026-11-20T10:01:00Z",
            ActionKind::File,
            "/work/app/todo.md",
        ));
        assert_eq!(mark_used(&path, "s1", None, &t).unwrap(), 1);
        assert_eq!(uses_in(&path).last().unwrap().1, How::File);
    }

    #[test]
    fn a_note_the_brief_listed_is_credited_to_the_brief() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("queries.jsonl");
        let brief = Event::Brief(BriefEvent {
            at: "2026-11-20T10:00:00Z".to_owned(),
            version: version(),
            session: "s1".to_owned(),
            harness: Some("claude".to_owned()),
            source: Some("startup".to_owned()),
            project: Some("app".to_owned()),
            cwd: Some(PathBuf::from("/work/app")),
            tokens: 300,
            docs: 10,
            chunks: 40,
            roots: 2,
            hits: vec![LoggedHit {
                id: "cccc3333".to_owned(),
                path: "other/notes/cost-review.md".to_owned(),
                file: PathBuf::from("/work/other/notes/cost-review.md"),
                known: false,
                found_by: Vec::new(),
            }],
        });
        append(&path, &[brief]).unwrap();
        let t = Transcript {
            actions: vec![action(
                "2026-11-20T10:05:00Z",
                ActionKind::Shell,
                "kvault get cccc3333 | head -80",
            )],
            ..Transcript::default()
        };
        mark_used(&path, "s1", Some(Path::new("/work/app")), &t).unwrap();
        mark_used(&path, "s1", Some(Path::new("/work/app")), &t).unwrap();
        let uses: Vec<UseEvent> = read(&path)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e {
                Event::Use(u) => Some(u),
                _ => None,
            })
            .collect();
        assert_eq!(uses.len(), 1);
        assert_eq!((uses[0].from, uses[0].how), (Source::Brief, How::Get));
        assert_eq!(uses[0].query_at, "2026-11-20T10:00:00Z");
    }

    fn brief_listing(hits: Vec<LoggedHit>) -> Event {
        Event::Brief(BriefEvent {
            at: "2026-11-20T10:00:00Z".to_owned(),
            version: version(),
            session: "s1".to_owned(),
            harness: Some("claude".to_owned()),
            source: Some("startup".to_owned()),
            project: Some("app".to_owned()),
            cwd: Some(PathBuf::from("/work/app")),
            tokens: 300,
            docs: 10,
            chunks: 40,
            roots: 2,
            hits,
        })
    }

    fn hit(id: &str, file: &str, known: bool) -> LoggedHit {
        LoggedHit {
            id: id.to_owned(),
            path: file.trim_start_matches("/work/").to_owned(),
            file: PathBuf::from(file),
            known,
            found_by: Vec::new(),
        }
    }

    fn logged_uses(path: &Path) -> Vec<(String, How, Option<Prior>)> {
        read(path)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e {
                Event::Use(u) => Some((u.id, u.how, u.prior)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn writing_a_note_is_not_using_it() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("queries.jsonl");
        append(&path, &[query("2026-11-20T10:00:00Z", "s1")]).unwrap();
        let note = "/work/app/notes/plans/replica-sizing.md";
        let t = Transcript {
            actions: vec![
                action("2026-11-20T10:00:01Z", ActionKind::Edit, note),
                action(
                    "2026-11-20T10:00:02Z",
                    ActionKind::Shell,
                    &format!("cat <<'EOF' > {note}\nnew\nEOF"),
                ),
                action(
                    "2026-11-20T10:00:03Z",
                    ActionKind::Shell,
                    &format!("sed -i '' 's/a/b/' {note}"),
                ),
                action(
                    "2026-11-20T10:00:04Z",
                    ActionKind::Shell,
                    &format!("echo done | tee -a \"{note}\""),
                ),
            ],
            ..Transcript::default()
        };
        mark_used(&path, "s1", None, &t).unwrap();
        assert!(uses_in(&path).is_empty(), "{:?}", uses_in(&path));
        assert!(reads_in_shell(
            &format!("sed -i '' 's/a/b/' x.md && grep -n b {note}"),
            note
        ));
    }

    #[test]
    fn a_brief_note_reached_another_way_carries_its_prior() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("queries.jsonl");
        append(
            &path,
            &[brief_listing(vec![
                hit("aaaa1111", "/work/app/notes/pointed-at.md", true),
                hit("bbbb2222", "/work/app/notes/plans/found-by-grep.md", false),
                hit("cccc3333", "/work/app/notes/plans/only-in-brief.md", false),
                hit(
                    "dddd4444",
                    "/work/app/notes/plans/named-in-prompt.md",
                    false,
                ),
            ])],
        )
        .unwrap();
        let t = Transcript {
            actions: vec![
                action(
                    "2026-11-20T10:00:01Z",
                    ActionKind::Prompt,
                    "Pick up from notes/plans/named-in-prompt.md please",
                ),
                action(
                    "2026-11-20T10:00:02Z",
                    ActionKind::Shell,
                    "grep -rl sizing notes",
                ),
                action(
                    "2026-11-20T10:00:03Z",
                    ActionKind::Output,
                    "notes/plans/found-by-grep.md",
                ),
                action(
                    "2026-11-20T10:00:04Z",
                    ActionKind::File,
                    "/work/app/notes/pointed-at.md",
                ),
                action(
                    "2026-11-20T10:00:05Z",
                    ActionKind::File,
                    "/work/app/notes/plans/found-by-grep.md",
                ),
                action(
                    "2026-11-20T10:00:06Z",
                    ActionKind::File,
                    "/work/app/notes/plans/only-in-brief.md",
                ),
                action(
                    "2026-11-20T10:00:07Z",
                    ActionKind::File,
                    "/work/app/notes/plans/named-in-prompt.md",
                ),
                // Named in output after the first use: still the brief's.
                action(
                    "2026-11-20T10:00:08Z",
                    ActionKind::Output,
                    "notes/plans/only-in-brief.md",
                ),
            ],
            ..Transcript::default()
        };
        mark_used(&path, "s1", Some(Path::new("/work/app")), &t).unwrap();
        assert_eq!(
            logged_uses(&path),
            vec![
                ("aaaa1111".to_owned(), How::File, Some(Prior::Pointed)),
                ("bbbb2222".to_owned(), How::File, Some(Prior::Seen)),
                ("cccc3333".to_owned(), How::File, None),
                ("dddd4444".to_owned(), How::File, Some(Prior::Seen)),
            ]
        );
    }

    #[test]
    fn lines_written_before_a_field_existed_still_parse() {
        let old = r#"{"event":"query","at":"2026-11-20T10:00:00Z","command":"recall","query":"q","total":0,"hits":[]}
{"event":"use","at":"2026-11-20T10:01:00Z","session":"s","query_at":"2026-11-20T10:00:00Z","id":"aaaa1111","how":"get"}"#;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("queries.jsonl");
        std::fs::write(&path, old).unwrap();
        let events = read(&path).unwrap();
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[1], Event::Use(u) if u.from == Source::Query));
    }

    #[test]
    fn other_sessions_and_short_relative_paths_do_not_count() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("queries.jsonl");
        append(&path, &[query("2026-11-20T10:00:00Z", "s1")]).unwrap();
        let t = Transcript {
            actions: vec![
                action(
                    "2026-11-20T10:00:05Z",
                    ActionKind::Shell,
                    "kvault get aaaa1111",
                ),
                // A bare file name under the cwd is too short to trust.
                action("2026-11-20T10:00:06Z", ActionKind::Shell, "cat todo.md"),
            ],
            ..Transcript::default()
        };
        assert_eq!(mark_used(&path, "", None, &t).unwrap(), 0);
        mark_used(&path, "s2", None, &t).unwrap();
        assert!(uses_in(&path).is_empty(), "another session's query");
        mark_used(&path, "s1", None, &t).unwrap();
        assert_eq!(uses_in(&path), vec![("aaaa1111".to_owned(), How::Get)]);
        let sessions = read(&path)
            .unwrap()
            .iter()
            .filter(|e| matches!(e, Event::Session(_)))
            .count();
        assert_eq!(sessions, 2, "one line per session however often Stop runs");
    }
}
