//! `kvault report`: what the query log says about a period of use.
//!
//! The default output is a summary of counts and rates with no query text,
//! file paths or project names in it, so it can be handed to someone else
//! as it is. `--full` prints the log lines themselves for the same period,
//! which do contain those; it is for the person whose log it is to read
//! before deciding to share.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::path::Path;

use serde::Serialize;

use crate::error::Result;
use crate::querylog::{self, Event, How, Prior, Source};

/// Counts and rates over the events of a period.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Summary {
    /// First and last event, as recorded.
    pub from: Option<String>,
    pub to: Option<String>,
    /// kvault versions that wrote the lines.
    pub versions: Vec<String>,
    pub sessions: Sessions,
    pub queries: Queries,
    pub briefs: Briefs,
    pub prompts: Prompts,
    /// Listed notes that were then used, by what listed them and how.
    pub uses: BTreeMap<String, usize>,
    /// Notes a `recall` of several phrasings listed and the session then
    /// used, by which phrasings had found them.
    pub phrasing_uses: PhrasingUses,
    /// Size of the index at the last brief of the period.
    pub corpus: Option<Corpus>,
    /// Lines in the hook log for the period: each is a hook that failed.
    pub hook_errors: usize,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Sessions {
    /// Sessions seen at all in the period, by a brief, a turn, a query or a
    /// use. The base of the shares: a session that began before the period
    /// and searched inside it has no brief or first turn in it.
    pub seen: usize,
    /// Sessions that were given a brief at start.
    pub briefed: usize,
    /// Sessions that completed at least one turn.
    pub completed: usize,
    /// Sessions that ran `search` or `recall` at least once.
    pub searched: usize,
    /// Sessions that used a note a query listed.
    pub used_a_result: usize,
    /// Sessions that used a note only the brief had named to them.
    pub followed_the_brief: usize,
    /// Sessions that used a note the brief listed but that something else
    /// had named too (a loaded instruction file, a prompt, a tool's output),
    /// and no note that only the brief had named.
    pub brief_note_reached_otherwise: usize,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Queries {
    pub total: usize,
    pub recall: usize,
    pub search: usize,
    /// Run from a shell that was not a Claude Code session.
    pub outside_a_session: usize,
    pub no_hits: usize,
    /// `recall` replies that were a weak match.
    pub weak: usize,
    /// `recall` queries that sent several phrasings.
    pub phrased: usize,
    /// In-session queries one of whose results was then used.
    pub with_a_used_result: usize,
    /// In-session queries, the denominator for the line above.
    pub in_a_session: usize,
    /// Median tokens a `recall` printed.
    pub recall_tokens_p50: Option<usize>,
    pub ms_p50: Option<u64>,
    pub ms_p95: Option<u64>,
    /// `recall` queries by the share of the query the top hits contained:
    /// under 45%, 45 to 69%, 70% and over.
    pub coverage_bands: [usize; 3],
}

/// Used notes from `recall` queries of several phrasings, each counted
/// once per query whatever the number of ways it was used. The extra
/// phrasings earn their cost by `later_only`: notes the first phrasing,
/// the one an agent would have sent alone, did not find.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct PhrasingUses {
    /// Found by the first phrasing and no other.
    pub first_only: usize,
    /// Found by more than one phrasing.
    pub several: usize,
    /// Found by one phrasing after the first, and not by the first.
    pub later_only: usize,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Briefs {
    pub injected: usize,
    pub tokens_p50: Option<usize>,
    /// Median notes listed.
    pub items_p50: Option<usize>,
    /// Briefs that listed nothing.
    pub empty: usize,
}

/// Prompt searches, run in shadow: what they would have added, and whether
/// the session reached those notes anyway.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Prompts {
    /// Prompts the hook saw.
    pub seen: usize,
    /// Prompts searched; the rest were skipped.
    pub searched: usize,
    /// Skipped as a slash command, too short, or with too few indexed words.
    pub skipped_command: usize,
    pub skipped_short: usize,
    pub skipped_few_terms: usize,
    /// Searches with a hit that passed the bar for being added.
    pub would_add: usize,
    /// Of those, searches where such a hit was from another project.
    pub would_add_elsewhere: usize,
    /// Sessions with at least one search that would have added a note.
    pub sessions_would_add: usize,
    /// Notes that would have been added and that the session then used
    /// anyway, by (session, note).
    pub added_then_used: usize,
    /// Of those, notes from another project.
    pub added_then_used_elsewhere: usize,
    pub ms_p50: Option<u64>,
    pub ms_p95: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
pub struct Corpus {
    pub docs: i64,
    pub chunks: i64,
    pub roots: i64,
}

fn percentile<T: Copy + Ord>(values: &mut [T], p: usize) -> Option<T> {
    values.sort_unstable();
    let last = values.len().checked_sub(1)?;
    values.get((last * p + 50) / 100).copied()
}

/// Events at or after `since` (an RFC 3339 instant), all of them if `None`.
/// A line whose time cannot be read is kept.
#[must_use]
pub fn in_period(events: Vec<Event>, since: Option<&str>) -> Vec<Event> {
    let Some(cutoff) = since.and_then(|s| s.parse::<jiff::Timestamp>().ok()) else {
        return events;
    };
    events
        .into_iter()
        .filter(|e| {
            e.at().parse::<jiff::Timestamp>().is_ok_and(|t| t >= cutoff) || e.at().is_empty()
        })
        .collect()
}

/// How many different ids the sets hold between them.
fn distinct(sets: &[&HashSet<&str>]) -> usize {
    sets.iter()
        .flat_map(|s| s.iter())
        .collect::<HashSet<_>>()
        .len()
}

/// Summarise events. `hook_errors` is counted by the caller, from the hook
/// log. One pass over the log, so the counts for each kind of line sit
/// together.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn summarize(events: &[Event], hook_errors: usize) -> Summary {
    let mut s = Summary {
        hook_errors,
        ..Summary::default()
    };
    let mut times: Vec<&str> = events.iter().map(Event::at).collect();
    times.sort_unstable();
    s.from = times.first().map(|t| (*t).to_owned());
    s.to = times.last().map(|t| (*t).to_owned());

    let mut versions = BTreeSet::new();
    let (mut briefed, mut completed, mut searched) =
        (HashSet::new(), HashSet::new(), HashSet::new());
    let (mut used, mut followed, mut otherwise) = (HashSet::new(), HashSet::new(), HashSet::new());
    let mut used_queries: HashSet<(&str, &str)> = HashSet::new();
    let mut phrased_uses: HashSet<(&str, &str, &str)> = HashSet::new();
    let (mut recall_tokens, mut millis) = (Vec::new(), Vec::new());
    let (mut brief_tokens, mut brief_items) = (Vec::new(), Vec::new());
    for e in events {
        match e {
            Event::Use(u) => {
                *s.uses.entry(use_key(u)).or_default() += 1;
                match u.from {
                    Source::Query => {
                        used.insert(u.session.as_str());
                        used_queries.insert((u.session.as_str(), u.query_at.as_str()));
                        let first = (u.session.as_str(), u.query_at.as_str(), u.id.as_str());
                        if !u.found_by.is_empty() && phrased_uses.insert(first) {
                            let p = &mut s.phrasing_uses;
                            match u.found_by.as_slice() {
                                [0] => p.first_only += 1,
                                [_] => p.later_only += 1,
                                _ => p.several += 1,
                            }
                        }
                    }
                    Source::Brief if u.prior.is_none() => {
                        followed.insert(u.session.as_str());
                    }
                    Source::Brief => {
                        otherwise.insert(u.session.as_str());
                    }
                    Source::Prompt => {}
                }
            }
            Event::Brief(b) => {
                versions.extend(b.version.clone());
                briefed.insert(b.session.as_str());
                s.briefs.injected += 1;
                s.briefs.empty += usize::from(b.hits.is_empty());
                brief_tokens.push(b.tokens);
                brief_items.push(b.hits.len());
                s.corpus = Some(Corpus {
                    docs: b.docs,
                    chunks: b.chunks,
                    roots: b.roots,
                });
            }
            Event::Prompt(p) => versions.extend(p.version.clone()),
            Event::Session(x) => {
                versions.extend(x.version.clone());
                completed.insert(x.session.as_str());
            }
            Event::Query(q) => {
                versions.extend(q.version.clone());
                let is_recall = q.command == "recall";
                s.queries.total += 1;
                s.queries.recall += usize::from(is_recall);
                s.queries.search += usize::from(!is_recall);
                s.queries.no_hits += usize::from(q.total == 0);
                s.queries.weak += usize::from(q.weak);
                s.queries.phrased += usize::from(q.phrasings.len() > 1);
                match &q.session {
                    Some(id) => {
                        searched.insert(id.as_str());
                        s.queries.in_a_session += 1;
                    }
                    None => s.queries.outside_a_session += 1,
                }
                if is_recall {
                    recall_tokens.extend(q.tokens);
                    if let Some(c) = q.coverage_pct {
                        s.queries.coverage_bands[match c {
                            0..45 => 0,
                            45..70 => 1,
                            _ => 2,
                        }] += 1;
                    }
                }
                millis.extend(q.ms);
            }
        }
    }
    s.queries.with_a_used_result = queries_used(events, &used_queries);
    let (prompts, prompted) = prompts(events);
    s.versions = versions.into_iter().collect();
    s.sessions = Sessions {
        seen: distinct(&[
            &briefed, &completed, &searched, &used, &followed, &otherwise, &prompted,
        ]),
        briefed: briefed.len(),
        completed: completed.len(),
        searched: searched.len(),
        used_a_result: used.len(),
        followed_the_brief: followed.len(),
        brief_note_reached_otherwise: otherwise.difference(&followed).count(),
    };
    s.prompts = prompts;
    s.queries.recall_tokens_p50 = percentile(&mut recall_tokens, 50);
    s.queries.ms_p50 = percentile(&mut millis, 50);
    s.queries.ms_p95 = percentile(&mut millis, 95);
    s.briefs.tokens_p50 = percentile(&mut brief_tokens, 50);
    s.briefs.items_p50 = percentile(&mut brief_items, 50);
    s
}

/// What the prompt searches found, and which of the notes they would have
/// added the session then used; and the sessions that sent a prompt.
fn prompts(events: &[Event]) -> (Prompts, HashSet<&str>) {
    let mut ps = Prompts::default();
    let (mut millis, mut sessions, mut prompted) = (Vec::new(), HashSet::new(), HashSet::new());
    // (session, prompt time, note) of each hit that would have been added,
    // and whether it was from another project.
    let mut added: BTreeMap<(&str, &str, &str), bool> = BTreeMap::new();
    for p in events.iter().filter_map(|e| match e {
        Event::Prompt(p) => Some(p),
        _ => None,
    }) {
        ps.seen += 1;
        prompted.insert(p.session.as_str());
        match p.skipped.as_deref() {
            None => ps.searched += 1,
            Some("command") => ps.skipped_command += 1,
            Some("short") => ps.skipped_short += 1,
            Some(_) => ps.skipped_few_terms += 1,
        }
        millis.extend(p.ms);
        if p.would_add {
            ps.would_add += 1;
            sessions.insert(p.session.as_str());
        }
        let mut elsewhere = false;
        for h in p.hits.iter().filter(|h| h.add) {
            let other = h.elsewhere(p.project.as_deref());
            elsewhere |= other;
            added.insert(
                (p.session.as_str(), p.at.as_str(), h.hit.id.as_str()),
                other,
            );
        }
        ps.would_add_elsewhere += usize::from(elsewhere);
    }
    // Several prompts may offer the same note; it is counted once a session.
    let used: BTreeMap<(&str, &str), bool> = events
        .iter()
        .filter_map(|e| match e {
            Event::Use(u) if u.from == Source::Prompt => added
                .get(&(u.session.as_str(), u.query_at.as_str(), u.id.as_str()))
                .map(|&other| ((u.session.as_str(), u.id.as_str()), other)),
            _ => None,
        })
        .collect();
    ps.added_then_used = used.len();
    ps.added_then_used_elsewhere = used.values().filter(|&&o| o).count();
    ps.sessions_would_add = sessions.len();
    ps.ms_p50 = percentile(&mut millis, 50);
    ps.ms_p95 = percentile(&mut millis, 95);
    (ps, prompted)
}

/// In-session queries one of whose results was used, by (session, query time).
fn queries_used(events: &[Event], used: &HashSet<(&str, &str)>) -> usize {
    events
        .iter()
        .filter(|e| match e {
            Event::Query(q) => q
                .session
                .as_deref()
                .is_some_and(|id| used.contains(&(id, q.at.as_str()))),
            _ => false,
        })
        .count()
}

/// `query:get`, `brief:file`, …: what listed the note and how it was used.
fn use_key(u: &querylog::UseEvent) -> String {
    let from = match u.from {
        Source::Query => "query",
        Source::Brief => "brief",
        Source::Prompt => "prompt",
    };
    let how = match u.how {
        How::Get => "get",
        How::File => "file",
        How::Shell => "shell",
        How::Cited => "cited",
    };
    match u.prior {
        None => format!("{from}:{how}"),
        Some(Prior::Pointed) => format!("{from}:{how}+pointed"),
        Some(Prior::Seen) => format!("{from}:{how}+seen"),
    }
}

/// Lines of the hook log at or after `since`; each line starts with its time.
#[must_use]
pub fn hook_errors(log: &Path, since: Option<&str>) -> usize {
    let Ok(text) = std::fs::read_to_string(log) else {
        return 0;
    };
    let cutoff = since.and_then(|s| s.parse::<jiff::Timestamp>().ok());
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter(|l| match cutoff {
            None => true,
            Some(c) => l
                .split_whitespace()
                .next()
                .and_then(|t| t.parse::<jiff::Timestamp>().ok())
                .is_none_or(|t| t >= c),
        })
        .count()
}

fn share(part: usize, whole: usize) -> String {
    if whole == 0 {
        "-".to_owned()
    } else {
        #[allow(clippy::cast_precision_loss)]
        let pct = part as f64 * 100.0 / whole as f64;
        format!("{pct:.0}%")
    }
}

fn opt<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map_or("-".to_owned(), |v| v.to_string())
}

impl Summary {
    /// The summary as text.
    #[must_use]
    pub fn render(&self) -> String {
        let day = |t: &Option<String>| {
            t.as_deref()
                .map_or("-".to_owned(), |t| t.chars().take(10).collect())
        };
        let (se, q, b) = (&self.sessions, &self.queries, &self.briefs);
        let mut out = String::new();
        let _ = writeln!(
            out,
            "kvault report  {} to {}  version {}",
            day(&self.from),
            day(&self.to),
            if self.versions.is_empty() {
                "-".to_owned()
            } else {
                self.versions.join(", ")
            }
        );
        if let Some(c) = self.corpus {
            let _ = writeln!(
                out,
                "corpus    {} docs, {} chunks, {} roots",
                c.docs, c.chunks, c.roots
            );
        }
        let _ = writeln!(
            out,
            "sessions  {} given a brief, {} completed a turn",
            se.briefed, se.completed
        );
        let base = se.seen;
        let _ = writeln!(
            out,
            "          {} searched ({}), {} used a result ({}), {} used a note only the brief named ({})",
            se.searched,
            share(se.searched, base),
            se.used_a_result,
            share(se.used_a_result, base),
            se.followed_the_brief,
            share(se.followed_the_brief, base)
        );
        if se.brief_note_reached_otherwise > 0 {
            let _ = writeln!(
                out,
                "          {} more used a brief note that a loaded file, a prompt or a tool had already named",
                se.brief_note_reached_otherwise
            );
        }
        let _ = writeln!(
            out,
            "queries   {} ({} recall, {} search; {} outside a session)",
            q.total, q.recall, q.search, q.outside_a_session
        );
        let _ = writeln!(
            out,
            "          {} with no hits, {} weak matches ({} of recalls), {} of {} in-session queries had a result used ({})",
            q.no_hits,
            q.weak,
            share(q.weak, q.recall),
            q.with_a_used_result,
            q.in_a_session,
            share(q.with_a_used_result, q.in_a_session)
        );
        self.phrasing_uses.render(q.phrased, &mut out);
        let _ = writeln!(
            out,
            "          share of the query found: {} under 45%, {} at 45-69%, {} at 70%+",
            q.coverage_bands[0], q.coverage_bands[1], q.coverage_bands[2]
        );
        let _ = writeln!(
            out,
            "          recall tokens p50 {}, time p50 {} ms, p95 {} ms",
            opt(q.recall_tokens_p50),
            opt(q.ms_p50),
            opt(q.ms_p95)
        );
        let _ = writeln!(
            out,
            "briefs    {} injected, {} listed nothing, p50 {} notes, {} tokens",
            b.injected,
            b.empty,
            opt(b.items_p50),
            opt(b.tokens_p50)
        );
        self.prompts.render(&mut out);
        let uses = if self.uses.is_empty() {
            "none".to_owned()
        } else {
            self.uses
                .iter()
                .map(|(k, n)| format!("{k} {n}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let _ = writeln!(out, "uses      {uses}");
        let _ = writeln!(out, "hooks     {} errors logged", self.hook_errors);
        out
    }
}

impl PhrasingUses {
    /// One line, only when some `recall` sent several phrasings.
    fn render(&self, phrased: usize, out: &mut String) {
        if phrased > 0 {
            let _ = writeln!(
                out,
                "          {phrased} recalls sent several phrasings; of the notes they listed and the session used, {} only the first phrasing found, {} several found, {} only a later one found",
                self.first_only, self.several, self.later_only
            );
        }
    }
}

impl Prompts {
    fn render(&self, out: &mut String) {
        let p = self;
        if p.seen > 0 {
            let _ = writeln!(
                out,
                "prompts   {} seen, {} searched in shadow (skipped: {} commands, {} short, {} too few indexed words)",
                p.seen, p.searched, p.skipped_command, p.skipped_short, p.skipped_few_terms
            );
            let _ = writeln!(
                out,
                "          {} would have added a note ({} of searched; {} with one from another project), in {} sessions",
                p.would_add,
                share(p.would_add, p.searched),
                p.would_add_elsewhere,
                p.sessions_would_add
            );
            let _ = writeln!(
                out,
                "          {} of those notes the session used anyway ({} from another project); time p50 {} ms, p95 {} ms",
                p.added_then_used,
                p.added_then_used_elsewhere,
                opt(p.ms_p50),
                opt(p.ms_p95)
            );
        }
    }
}

/// The log lines of a period, as written.
///
/// # Errors
/// Returns an error if an event cannot be serialised.
pub fn full(events: &[Event]) -> Result<String> {
    let mut out = String::new();
    for e in events {
        out.push_str(&serde_json::to_string(e).map_err(|e| crate::Error::Other(e.into()))?);
        out.push('\n');
    }
    Ok(out)
}

/// Read the log and keep the period.
///
/// # Errors
/// Returns an error if the log exists but cannot be read.
pub fn load(log: &Path, since: Option<&str>) -> Result<Vec<Event>> {
    Ok(in_period(querylog::read(log)?, since))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn events() -> Vec<Event> {
        let text = r#"
{"event":"brief","at":"2026-11-20T10:00:00Z","version":"0.2.0","session":"s1","source":"startup","project":"secret-project","cwd":"/work/secret","tokens":300,"docs":100,"chunks":400,"roots":5,"hits":[{"id":"cccc3333","path":"p/n.md","file":"/work/p/n.md"}]}
{"event":"brief","at":"2026-11-20T11:00:00Z","version":"0.2.0","session":"s2","tokens":40,"docs":101,"chunks":404,"roots":5,"hits":[]}
{"event":"query","at":"2026-11-20T10:01:00Z","version":"0.2.0","command":"recall","query":"confidential words","session":"s1","total":7,"coverage_pct":82,"tokens":1200,"ms":4,"hits":[{"id":"aaaa1111","path":"p/a.md","file":"/work/p/a.md"}]}
{"event":"query","at":"2026-11-20T10:02:00Z","version":"0.2.0","command":"recall","query":"nothing like it","session":"s1","total":40,"weak":true,"coverage_pct":30,"tokens":310,"ms":6,"hits":[]}
{"event":"query","at":"2026-11-20T10:03:00Z","command":"search","query":"by hand","total":0,"ms":2,"hits":[]}
{"event":"session","at":"2026-11-20T10:04:00Z","session":"s1"}
{"event":"session","at":"2026-11-20T11:04:00Z","session":"s2"}
{"event":"use","at":"2026-11-20T10:04:00Z","session":"s1","query_at":"2026-11-20T10:01:00Z","from":"query","id":"aaaa1111","how":"get"}
{"event":"use","at":"2026-11-20T10:04:00Z","session":"s1","query_at":"2026-11-20T10:01:00Z","from":"query","id":"aaaa1111","how":"cited"}
{"event":"use","at":"2026-11-20T10:04:00Z","session":"s1","query_at":"2026-11-20T10:00:00Z","from":"brief","id":"cccc3333","how":"file"}
{"event":"use","at":"2026-11-20T11:04:00Z","session":"s2","query_at":"2026-11-20T11:00:00Z","from":"brief","id":"dddd4444","how":"shell","prior":"pointed"}
"#;
        text.lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// A session that began before the period and searched inside it has no
    /// brief or first turn in it, and still counts in the base of the shares.
    #[test]
    fn shares_never_exceed_the_sessions_seen() {
        let mut all = events();
        all.extend(
            [
                r#"{"event":"query","at":"2026-11-20T12:00:00Z","command":"recall","query":"q","session":"old1","total":1,"hits":[]}"#,
                r#"{"event":"query","at":"2026-11-20T12:01:00Z","command":"recall","query":"q","session":"old2","total":1,"hits":[]}"#,
            ]
            .iter()
            .map(|l| serde_json::from_str::<Event>(l).unwrap()),
        );
        let s = summarize(&all, 2);
        assert_eq!((s.sessions.seen, s.sessions.searched), (4, 3));
        let text = s.render();
        assert!(text.contains("3 searched (75%)"), "{text}");
    }

    #[test]
    fn summary_counts_sessions_queries_and_uses() {
        let s = summarize(&events(), 2);
        assert_eq!(
            s.sessions,
            Sessions {
                seen: 2,
                briefed: 2,
                completed: 2,
                searched: 1,
                used_a_result: 1,
                followed_the_brief: 1,
                brief_note_reached_otherwise: 1,
            }
        );
        let q = &s.queries;
        assert_eq!((q.total, q.recall, q.search), (3, 2, 1));
        assert_eq!((q.outside_a_session, q.no_hits, q.weak), (1, 1, 1));
        assert_eq!((q.with_a_used_result, q.in_a_session), (1, 2));
        assert_eq!(q.coverage_bands, [1, 0, 1]);
        assert_eq!(
            (q.recall_tokens_p50, q.ms_p50, q.ms_p95),
            (Some(1200), Some(4), Some(6))
        );
        assert_eq!((s.briefs.injected, s.briefs.empty), (2, 1));
        assert_eq!(s.uses["query:get"], 1);
        assert_eq!(s.uses["query:cited"], 1);
        assert_eq!(s.uses["brief:file"], 1);
        assert_eq!(s.uses["brief:shell+pointed"], 1);
        assert!(
            s.render().contains("1 more used a brief note"),
            "{}",
            s.render()
        );
        assert_eq!(s.corpus.unwrap().docs, 101);
        assert_eq!(s.versions, vec!["0.2.0".to_owned()]);
        assert_eq!(s.hook_errors, 2);
    }

    #[test]
    fn summary_carries_no_query_text_paths_or_project_names() {
        let s = summarize(&events(), 0);
        let both = s.render() + &serde_json::to_string(&s).unwrap();
        for private in ["confidential", "secret", "/work", "n.md", "by hand"] {
            assert!(!both.contains(private), "{private} in:\n{both}");
        }
        assert!(both.contains("1 searched (50%)"), "{both}");
        // The full export is the log itself.
        assert!(full(&events()).unwrap().contains("confidential words"));
    }

    /// Logs older than multi-phrasing recall have no `phrasings` or
    /// `found_by`; they read as single-phrasing queries.
    #[test]
    fn phrasing_counts_read_old_and_new_lines() {
        let old = summarize(&events(), 0);
        assert_eq!(old.queries.phrased, 0);
        assert_eq!(old.phrasing_uses, PhrasingUses::default());
        assert!(!old.render().contains("phrasings"), "{}", old.render());

        let mut all = events();
        all.extend(
            [
                r#"{"event":"query","at":"2026-11-21T10:00:00Z","command":"recall","query":"private words","phrasings":["private words","other wording"],"session":"s3","total":3,"hits":[{"id":"eeee5555","path":"p/e.md","file":"/work/p/e.md","found_by":[0]},{"id":"ffff6666","path":"p/f.md","file":"/work/p/f.md","found_by":[0,1]},{"id":"gggg7777","path":"p/g.md","file":"/work/p/g.md","found_by":[1]}]}"#,
                r#"{"event":"use","at":"2026-11-21T10:05:00Z","session":"s3","query_at":"2026-11-21T10:00:00Z","id":"eeee5555","how":"get","found_by":[0]}"#,
                r#"{"event":"use","at":"2026-11-21T10:05:00Z","session":"s3","query_at":"2026-11-21T10:00:00Z","id":"ffff6666","how":"get","found_by":[0,1]}"#,
                r#"{"event":"use","at":"2026-11-21T10:05:00Z","session":"s3","query_at":"2026-11-21T10:00:00Z","id":"ffff6666","how":"cited","found_by":[0,1]}"#,
                r#"{"event":"use","at":"2026-11-21T10:05:00Z","session":"s3","query_at":"2026-11-21T10:00:00Z","id":"gggg7777","how":"file","found_by":[1]}"#,
            ]
            .iter()
            .map(|l| serde_json::from_str::<Event>(l).unwrap()),
        );
        let s = summarize(&all, 0);
        assert_eq!(s.queries.phrased, 1);
        assert_eq!(
            s.phrasing_uses,
            PhrasingUses {
                first_only: 1,
                several: 1,
                later_only: 1,
            },
            "a note used two ways counts once"
        );
        let text = s.render();
        assert!(
            text.contains("1 recalls sent several phrasings; of the notes they listed and the session used, 1 only the first phrasing found, 1 several found, 1 only a later one found"),
            "{text}"
        );
        let both = text + &serde_json::to_string(&s).unwrap();
        for private in ["private words", "other wording", "/work"] {
            assert!(!both.contains(private), "{private} in:\n{both}");
        }
    }

    #[test]
    fn period_filter_and_empty_log() {
        let later = in_period(events(), Some("2026-11-20T10:30:00Z"));
        assert_eq!(later.len(), 3);
        let s = summarize(&[], 0);
        assert_eq!(s, Summary::default());
        assert!(s.render().contains("queries   0 ("));
        assert_eq!(percentile(&mut [5, 1, 3], 50), Some(3));
        assert_eq!(percentile::<u64>(&mut [], 50), None);
    }

    #[test]
    fn hook_errors_respect_the_period() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("hooks.log");
        std::fs::write(
            &log,
            "2026-11-19T10:00:00Z stop boom\n2026-11-21T10:00:00Z stop boom\n",
        )
        .unwrap();
        assert_eq!(hook_errors(&log, None), 2);
        assert_eq!(hook_errors(&log, Some("2026-11-20T00:00:00Z")), 1);
        assert_eq!(hook_errors(&tmp.path().join("absent"), None), 0);
    }
}
