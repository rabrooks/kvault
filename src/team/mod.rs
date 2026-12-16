//! The shared team store: notes a person chose to share, in a bucket or a
//! shared directory, mirrored locally and searched like any other root.
//!
//! Search and the brief never touch the network: they read the mirror.
//! [`sync`] brings the mirror up to date. [`prepare`] builds what would be
//! uploaded (stamped, scanned for secrets) so an agent can show it before a
//! person approves; [`upload`] and [`unshare`] write the store first and
//! the mirror second, so the mirror never claims a note the store lacks.

pub mod backend;
pub mod s3;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use backend::{Backend, Condition, DirBackend, Object, PutError, checked_key};

use crate::config::{Config, GLOBAL_SESSIONS_DIR, TeamBackendKind, TeamConfig, expand_tilde};
use crate::error::{Error, Result};
use crate::get;
use crate::index::{self, IndexOptions};
use crate::roots::{self, RootKind};
use crate::store::Store;

/// Marker whose mtime is when a session last started a background sync.
const SYNC_MARK: &str = ".kvault-team-sync";
/// Sessions started closer together than this share one sync.
const SYNC_EVERY: std::time::Duration = std::time::Duration::from_mins(10);

/// Mirror bookkeeping: the `ETag` each mirrored key had when fetched.
const STATE_FILE: &str = ".kvault-team.json";

fn err(msg: impl std::fmt::Display) -> Error {
    Error::Other(anyhow::anyhow!("{msg}"))
}

/// The team settings, or an error saying how to add them.
///
/// # Errors
/// Returns an error when the config has no `[team]` table.
pub fn settings(config: &Config) -> Result<&TeamConfig> {
    config.team.as_ref().ok_or_else(|| {
        err("no team store configured; add a [team] table to the config (see README, \"Team store\")")
    })
}

/// The backend `[team]` names.
///
/// # Errors
/// Returns an error if the settings are incomplete or no credentials are found.
pub fn open(team: &TeamConfig) -> Result<Box<dyn Backend>> {
    match team.backend {
        TeamBackendKind::S3 => Ok(Box::new(s3::S3Backend::new(team)?)),
        TeamBackendKind::Dir => {
            let path = team
                .path
                .as_deref()
                .ok_or_else(|| err("[team] backend = \"dir\" needs `path`"))?;
            Ok(Box::new(DirBackend::new(expand_tilde(path))))
        }
    }
}

/// The local mirror directory.
///
/// # Errors
/// Returns an error when there is no data directory to put it in.
pub fn mirror(team: &TeamConfig) -> Result<PathBuf> {
    team.mirror_dir()
        .ok_or_else(|| err("no data directory for the team mirror; set [team] mirror"))
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    etags: BTreeMap<String, String>,
}

impl State {
    fn load(mirror: &Path) -> Result<Self> {
        match std::fs::read(mirror.join(STATE_FILE)) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| err(format!("{STATE_FILE}: {e}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn save(&self, mirror: &Path) -> Result<()> {
        std::fs::create_dir_all(mirror)?;
        let bytes = serde_json::to_vec_pretty(self).map_err(err)?;
        backend::write_atomic(&mirror.join(STATE_FILE), &bytes)?;
        Ok(())
    }
}

/// What a sync changed in the mirror.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncReport {
    pub fetched: usize,
    pub removed: usize,
    pub unchanged: usize,
    /// Keys skipped as unsafe or not markdown.
    pub skipped: Vec<String>,
}

impl std::fmt::Display for SyncReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "team: {} fetched, {} removed, {} unchanged",
            self.fetched, self.removed, self.unchanged
        )?;
        if !self.skipped.is_empty() {
            write!(
                f,
                ", {} skipped ({})",
                self.skipped.len(),
                self.skipped.join(", ")
            )?;
        }
        Ok(())
    }
}

/// Bring the mirror to the store's state: fetch new and changed notes,
/// remove notes deleted from the store. Only `.md` keys are mirrored.
///
/// # Errors
/// Returns an error if the store cannot be listed or read, or the mirror
/// cannot be written.
pub fn sync(store: &dyn Backend, mirror: &Path) -> Result<SyncReport> {
    let listed = store.list()?;
    let known = State::load(mirror)?;
    let mut changes = Changes::default();
    let result = fetch(store, mirror, &known, listed, &mut changes);
    // Save what was fetched even when a later key failed, so the files
    // written so far are known to the next sync.
    changes.save(mirror)?;
    result
}

/// Keys whose mirror entry this process changed. Applied to the state file
/// as it is on disk just before saving, so a `share` that saved while a
/// long sync ran is kept.
#[derive(Default)]
struct Changes {
    set: BTreeMap<String, String>,
    removed: Vec<String>,
}

impl Changes {
    fn save(&self, mirror: &Path) -> Result<()> {
        if self.set.is_empty() && self.removed.is_empty() {
            return Ok(());
        }
        let mut state = State::load(mirror)?;
        for key in &self.removed {
            state.etags.remove(key);
        }
        state.etags.extend(self.set.clone());
        state.save(mirror)
    }
}

fn fetch(
    store: &dyn Backend,
    mirror: &Path,
    state: &State,
    listed: Vec<Object>,
    changes: &mut Changes,
) -> Result<SyncReport> {
    let mut report = SyncReport::default();
    let mut seen = std::collections::BTreeSet::new();
    for obj in listed {
        let markdown = Path::new(&obj.key)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("md"));
        if !markdown || checked_key(&obj.key).is_err() {
            report.skipped.push(obj.key);
            continue;
        }
        seen.insert(obj.key.clone());
        let path = mirror.join(&obj.key);
        if state.etags.get(&obj.key) == Some(&obj.etag) && path.exists() {
            report.unchanged += 1;
            continue;
        }
        // Gone between list and get: the next sync removes it.
        let Some((bytes, etag)) = store.get(&obj.key)? else {
            continue;
        };
        write_mirror(&path, &bytes)?;
        changes.set.insert(obj.key, etag);
        report.fetched += 1;
    }
    // What is on disk, not what the state file says, so a file left by an
    // interrupted sync still goes when the store no longer has it.
    for key in mirror_keys(mirror)? {
        if !seen.contains(&key) {
            remove_mirror(mirror, &key)?;
            changes.removed.push(key);
            report.removed += 1;
        }
    }
    Ok(report)
}

/// The keys of the markdown files in the mirror.
fn mirror_keys(mirror: &Path) -> Result<Vec<String>> {
    if !mirror.is_dir() {
        return Ok(Vec::new());
    }
    Ok(DirBackend::new(mirror)
        .list()?
        .into_iter()
        .map(|o| o.key)
        .filter(|k| {
            Path::new(k)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        })
        .collect())
}

fn write_mirror(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    backend::write_atomic(path, bytes)?;
    Ok(())
}

fn remove_mirror(mirror: &Path, key: &str) -> Result<()> {
    let path = mirror.join(checked_key(key)?);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    // A project whose last note went: drop its directory so the root goes too.
    if let Some(parent) = path.parent()
        && parent != mirror
    {
        let _ = std::fs::remove_dir(parent);
    }
    Ok(())
}

/// Sync, then re-index every team root.
///
/// # Errors
/// Returns an error if the sync or the index fails.
pub fn sync_and_index(config: &Config, db: &mut Store) -> Result<SyncReport> {
    let team = settings(config)?;
    let report = sync(open(team)?.as_ref(), &mirror(team)?)?;
    reindex(config, db)?;
    Ok(report)
}

fn reindex(config: &Config, db: &mut Store) -> Result<()> {
    for root in roots::expand_config(config)
        .into_iter()
        .filter(|r| r.kind == RootKind::Team)
    {
        index::run(
            config,
            db,
            &IndexOptions {
                quiet: true,
                only_root: Some(root.path),
                ..IndexOptions::default()
            },
        )?;
    }
    // A project dir removed by the sync is a root that is no longer there.
    index::prune_absent_team_roots(config, db).map(|_| ())
}

/// Start `kvault team sync --background` detached, if a team store is
/// configured, `sync_on_start` is not off, and no session started one in
/// the last [`SYNC_EVERY`]. The session does not wait: its brief and
/// searches use the mirror as the previous sync left it.
///
/// Returns whether a sync was started.
#[must_use]
pub fn start_background_sync(config: &Config) -> bool {
    let Some(team) = &config.team else {
        return false;
    };
    if team.sync_on_start == Some(false) {
        return false;
    }
    let Ok(mirror) = mirror(team) else {
        return false;
    };
    let mark = mirror.join(SYNC_MARK);
    let recent = std::fs::metadata(&mark)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < SYNC_EVERY);
    // Mark before spawning: a mark that cannot be written must not mean a
    // sync every session.
    if recent || std::fs::create_dir_all(&mirror).is_err() || std::fs::write(&mark, b"").is_err() {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["team", "sync", "--background"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // Its own process group, so ending the hook's group does not end it.
        cmd.process_group(0);
    }
    cmd.spawn().is_ok()
}

/// A note ready to upload: its key and the exact bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Proposal {
    pub key: String,
    pub text: String,
    /// The note's file, outside the mirror.
    pub source: PathBuf,
    /// Already in the store (per the mirror): uploading replaces it.
    pub replaces: bool,
}

/// Where and as whom a note is shared.
#[derive(Debug, Clone, Default)]
pub struct ShareOptions {
    /// Share under this project instead of the note's own.
    pub project: Option<String>,
    /// Share for every project (`_global/`).
    pub global: bool,
    /// Stamped as `author`.
    pub author: String,
}

/// Resolve `target` (a chunk id or a path), stamp it, and scan it.
///
/// # Errors
/// Returns an error if the note cannot be found or read, is already a team
/// note, has no project and `--global` was not given, or looks like it
/// holds a secret.
pub fn prepare(config: &Config, db: &Store, target: &str, opts: &ShareOptions) -> Result<Proposal> {
    let team = settings(config)?;
    let mirror = mirror(team)?;
    let doc = resolve(db, target)?;
    let path = doc.abs_path();
    if path.starts_with(&mirror) {
        return Err(err(format!(
            "{} is already a team note",
            doc.display_path()
        )));
    }
    let key = key_for(&path, doc.project.as_deref(), opts)?;
    let text = std::fs::read_to_string(&path)?;
    let findings = scan_secrets(&text);
    if !findings.is_empty() {
        return Err(err(format!(
            "not shared: {} may hold a secret; remove it and retry:\n{}",
            doc.display_path(),
            findings.join("\n")
        )));
    }
    let shared_at = jiff::Zoned::now().timestamp().to_string();
    let source_project = doc.project.as_deref().unwrap_or("");
    let text = stamp(
        &text,
        &doc.title,
        &[
            ("author", opts.author.as_str()),
            ("source_project", source_project),
            ("source_path", doc.rel_path.as_str()),
            ("shared_at", shared_at.as_str()),
        ],
    );
    let replaces = State::load(&mirror)?.etags.contains_key(&key);
    if replaces {
        same_note_or_refuse(&mirror.join(&key), &key, source_project, &doc.rel_path)?;
    }
    Ok(Proposal {
        key,
        text,
        source: path,
        replaces,
    })
}

/// A key names one note: replacing it with a different note that happens to
/// share its file name would silently delete a teammate's note. Team notes
/// from before `source_path` was stamped carry no identity and are let through.
fn same_note_or_refuse(existing: &Path, key: &str, project: &str, rel_path: &str) -> Result<()> {
    let Ok(text) = std::fs::read_to_string(existing) else {
        return Ok(());
    };
    let (fm, _) = crate::markdown::split_frontmatter(&text);
    let field = |k: &str| fm.extra.get(k).and_then(|v| v.as_str()).map(str::to_owned);
    let Some(path) = field("source_path") else {
        return Ok(());
    };
    let theirs = (field("source_project").unwrap_or_default(), path);
    if theirs.0 == project && theirs.1 == rel_path {
        return Ok(());
    }
    Err(err(format!(
        "{key} is a different note ({}{}, by {}); rename your file to share it under another key",
        if theirs.0.is_empty() {
            String::new()
        } else {
            format!("{}/", theirs.0)
        },
        theirs.1,
        field("author").unwrap_or_else(|| "someone".to_owned())
    )))
}

fn resolve(db: &Store, target: &str) -> Result<get::DocRef> {
    match get::Target::parse(target) {
        get::Target::Id(id) => Ok(get::chunk_by_id(db, &id)?.doc),
        get::Target::Path { path, .. } => get::doc_by_path(db, &path),
    }
}

fn key_for(path: &Path, project: Option<&str>, opts: &ShareOptions) -> Result<String> {
    let file = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| err(format!("{} has no file name", path.display())))?;
    let dir = if opts.global {
        GLOBAL_SESSIONS_DIR.to_owned()
    } else {
        opts.project
            .as_deref()
            .or(project)
            .map(str::to_owned)
            .ok_or_else(|| err("the note belongs to no project; pass --project or --global"))?
    };
    let key = format!("{dir}/{file}");
    checked_key(&key)?;
    Ok(key)
}

/// Upload a proposal: create it, or replace the version the mirror holds.
/// Then write it into the mirror and index it.
///
/// # Errors
/// Returns an error if the store refuses (someone else changed or added
/// the key: sync and look again) or cannot be reached.
pub fn upload(
    config: &Config,
    db: &mut Store,
    store: &dyn Backend,
    proposal: &Proposal,
) -> Result<()> {
    let mirror = mirror(settings(config)?)?;
    let mut state = State::load(&mirror)?;
    let cond = match state.etags.get(&proposal.key) {
        Some(etag) => Condition::Matches(etag.clone()),
        None => Condition::Absent,
    };
    let etag = match store.put(&proposal.key, proposal.text.as_bytes(), &cond) {
        Ok(etag) => etag,
        Err(PutError::Conflict) => {
            return Err(err(format!(
                "{} changed in the team store since the last sync; run `kvault team sync`, read it, and share again",
                proposal.key
            )));
        }
        Err(PutError::Other(e)) => return Err(e),
    };
    write_mirror(&mirror.join(&proposal.key), proposal.text.as_bytes())?;
    state.etags.insert(proposal.key.clone(), etag);
    state.save(&mirror)?;
    reindex(config, db)
}

/// Remove a note from the store and the mirror. `target` is a team note
/// (id or path) or a key.
///
/// # Errors
/// Returns an error if the note is not a known team note, or it changed in
/// the store since the last sync.
pub fn unshare(
    config: &Config,
    db: &mut Store,
    store: &dyn Backend,
    target: &str,
) -> Result<String> {
    let mirror = mirror(settings(config)?)?;
    let mut state = State::load(&mirror)?;
    let key = if state.etags.contains_key(target) {
        target.to_owned()
    } else {
        let not_team = || {
            err(format!(
                "{target} is not a team note in the mirror; check the key, or run `kvault team sync`"
            ))
        };
        let path = resolve(db, target).map_err(|_| not_team())?.abs_path();
        if !path.starts_with(&mirror) {
            return Err(not_team());
        }
        path.strip_prefix(&mirror)
            .ok()
            .map(backend::key_from_rel)
            .ok_or_else(|| err(format!("{} is not a team note", path.display())))?
    };
    let etag = state.etags.get(&key).cloned().ok_or_else(|| {
        err(format!(
            "{key} is not in the mirror; run `kvault team sync`"
        ))
    })?;
    match store.delete(&key, &etag) {
        Ok(()) => {}
        Err(PutError::Conflict) => {
            return Err(err(format!(
                "{key} changed or went from the team store since the last sync; run `kvault team sync` and look again"
            )));
        }
        Err(PutError::Other(e)) => return Err(e),
    }
    remove_mirror(&mirror, &key)?;
    state.etags.remove(&key);
    state.save(&mirror)?;
    reindex(config, db)?;
    Ok(key)
}

/// Whether the document is a team copy of a note this machine also indexes
/// from its source: the stamped `source_project` and `source_path` name a
/// non-team document, and the bodies match. The sharer would otherwise see
/// every note they shared twice. A source edited since it was shared
/// differs, and both stay visible.
///
/// # Errors
/// Returns an error if the index cannot be read.
pub fn is_local_copy(db: &Store, doc_id: i64) -> Result<bool> {
    let Some((copy, sources)) = local_sources(db, doc_id)? else {
        return Ok(false);
    };
    let Ok(copy) = std::fs::read_to_string(copy) else {
        return Ok(false);
    };
    let copy_body = body(&copy);
    Ok(sources
        .iter()
        .any(|p| std::fs::read_to_string(p).is_ok_and(|text| body(&text) == copy_body)))
}

/// Whether the document is a team copy whose source note this machine
/// indexes, edited since or not: for callers that count notes, where the
/// source, as its author last left it, stands for both.
///
/// # Errors
/// Returns an error if the index cannot be read.
pub fn has_local_source(db: &Store, doc_id: i64) -> Result<bool> {
    Ok(local_sources(db, doc_id)?.is_some())
}

/// For a team copy: its file, and the files of the non-team documents its
/// stamped `source_project` and `source_path` name. `None` for a document
/// that is not a team copy or whose source is not indexed here.
fn local_sources(db: &Store, doc_id: i64) -> Result<Option<(PathBuf, Vec<PathBuf>)>> {
    let row = db
        .conn()
        .prepare_cached(
            "SELECT r.path, d.rel_path,
                    json_extract(d.frontmatter, '$.source_project'),
                    json_extract(d.frontmatter, '$.source_path')
             FROM docs d JOIN roots r ON r.id = d.root_id
             WHERE d.id = ?1 AND r.kind = ?2",
        )?
        .query_row(rusqlite::params![doc_id, RootKind::Team.as_str()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        });
    let (root, rel, project, source_path) = match row {
        Ok(row) => row,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let Some(source_path) = source_path else {
        return Ok(None);
    };
    // Stamped empty when the source had no project.
    let project = project.filter(|p| !p.is_empty());
    let sources = db
        .conn()
        .prepare_cached(
            "SELECT r.path, d.rel_path FROM docs d JOIN roots r ON r.id = d.root_id
             WHERE d.active = 1 AND r.present = 1 AND r.kind != ?1
               AND r.project IS ?2 AND d.rel_path = ?3",
        )?
        .query_map(
            rusqlite::params![RootKind::Team.as_str(), project, source_path],
            |r| Ok(Path::new(&r.get::<_, String>(0)?).join(r.get::<_, String>(1)?)),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok((!sources.is_empty()).then(|| (Path::new(&root).join(rel), sources)))
}

fn body(text: &str) -> &str {
    let (_, offset) = crate::markdown::split_frontmatter(text);
    text.get(offset..).unwrap_or(text).trim()
}

/// Keys a sharer's frontmatter keeps to themselves: `pinned` would pin
/// their note in every teammate's brief.
const PERSONAL_KEYS: &[&str] = &["pinned"];

/// Set frontmatter keys, adding a frontmatter block (with the title) when
/// there is none. Existing values of those keys, and [`PERSONAL_KEYS`], are
/// dropped. The block is found the way the indexer finds it, so CRLF files
/// and a `...` terminator are handled; it is written back with `\n`.
#[must_use]
pub fn stamp(text: &str, title: &str, fields: &[(&str, &str)]) -> String {
    let line = |k: &str, v: &str| format!("{k}: {}\n", serde_json::Value::from(v));
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (_, offset) = crate::markdown::split_frontmatter(text);
    let (head, body) = if offset == 0 {
        (line("title", title), text)
    } else {
        // The block between the opening `---` line and the closing one.
        let mut lines: Vec<&str> = text[..offset].lines().skip(1).collect();
        lines.pop();
        (lines.join("\n"), &text[offset..])
    };
    let mut out = String::from("---\n");
    let mut dropping = false;
    for l in head.lines() {
        let l = l.trim_end_matches('\r');
        // A continuation line belongs to the key above it.
        if l.starts_with([' ', '\t']) || l.starts_with("- ") {
            if !dropping {
                out.push_str(l);
                out.push('\n');
            }
            continue;
        }
        let k = l.split(':').next().unwrap_or("").trim();
        dropping = fields.iter().any(|(f, _)| *f == k) || PERSONAL_KEYS.contains(&k);
        if !dropping {
            out.push_str(l);
            out.push('\n');
        }
    }
    for (k, v) in fields {
        if !v.is_empty() {
            out.push_str(&line(k, v));
        }
    }
    out.push_str("---\n");
    out.push_str(body);
    out
}

/// Lines that look like credentials, as `line N: <kind>`. Errs on the side
/// of refusing: a false alarm costs an edit, a leaked key costs a rotation.
#[must_use]
pub fn scan_secrets(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if let Some(kind) = secret_kind(line) {
            out.push(format!("  line {}: {kind}", n + 1));
        }
    }
    out
}

fn secret_kind(line: &str) -> Option<&'static str> {
    let lower = line.to_ascii_lowercase();
    if line.contains("-----BEGIN") && line.contains("PRIVATE KEY") {
        return Some("private key");
    }
    if ["aws_secret_access_key", "aws_session_token"]
        .iter()
        .any(|k| lower.contains(k) && (line.contains('=') || line.contains(':')))
    {
        return Some("AWS secret");
    }
    let tokens: &[(&str, usize, &str)] = &[
        ("AKIA", 16, "AWS access key id"),
        ("ASIA", 16, "AWS access key id"),
        ("ghp_", 30, "GitHub token"),
        ("gho_", 30, "GitHub token"),
        ("ghs_", 30, "GitHub token"),
        ("github_pat_", 30, "GitHub token"),
        ("glpat-", 20, "GitLab token"),
        ("xoxb-", 20, "Slack token"),
        ("xoxp-", 20, "Slack token"),
        ("sk-", 32, "API key"),
    ];
    for (prefix, min, kind) in tokens {
        for (i, _) in line.match_indices(prefix) {
            let before_ok = line[..i]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
            let run = line[i + prefix.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .count();
            if before_ok && run >= *min {
                return Some(kind);
            }
        }
    }
    None
}

/// Who `author` is: `git config user.name`, else `$USER`.
#[must_use]
pub fn default_author() -> String {
    std::process::Command::new("git")
        .args(["config", "user.name"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_adds_and_replaces_fields() {
        let s = stamp(
            "---\ntitle: A\nauthor: old\n---\nbody\n",
            "A",
            &[("author", "Ann")],
        );
        assert_eq!(s, "---\ntitle: A\nauthor: \"Ann\"\n---\nbody\n");
        let s = stamp(
            "# Hi\nbody\n",
            "Hi",
            &[("author", "Ann"), ("source_project", "")],
        );
        assert_eq!(s, "---\ntitle: \"Hi\"\nauthor: \"Ann\"\n---\n# Hi\nbody\n");
    }

    #[test]
    fn stamp_reads_frontmatter_as_the_indexer_does() {
        // CRLF and a `...` terminator: one block, not a second one on top.
        let s = stamp(
            "---\r\ntitle: A\r\nkind: decision\r\npinned: true\r\n...\r\nbody\r\n",
            "A",
            &[("author", "Ann")],
        );
        assert_eq!(
            s,
            "---\ntitle: A\nkind: decision\nauthor: \"Ann\"\n---\nbody\r\n"
        );
        // A rule in the body is not the end of the frontmatter, and a
        // replaced key's continuation lines go with it.
        let s = stamp(
            "---\ntitle: A\nauthor:\n  - old\n---\nintro\n\n---\n\nmore\n",
            "A",
            &[("author", "Ann")],
        );
        assert_eq!(
            s,
            "---\ntitle: A\nauthor: \"Ann\"\n---\nintro\n\n---\n\nmore\n"
        );
    }

    #[test]
    fn a_file_left_by_an_interrupted_sync_is_removed() -> Result<()> {
        let remote = tempfile::tempdir()?;
        let local = tempfile::tempdir()?;
        // In the mirror but not in the state file, and gone from the store.
        std::fs::create_dir_all(local.path().join("p"))?;
        std::fs::write(local.path().join("p/orphan.md"), "x")?;
        let r = sync(&DirBackend::new(remote.path()), local.path())?;
        assert_eq!(r.removed, 1);
        assert!(!local.path().join("p/orphan.md").exists());
        Ok(())
    }

    #[test]
    fn a_missing_shared_directory_is_an_error_not_an_empty_store() -> Result<()> {
        let local = tempfile::tempdir()?;
        std::fs::create_dir_all(local.path().join("p"))?;
        std::fs::write(local.path().join("p/a.md"), "x")?;
        let gone = DirBackend::new(local.path().join("not-mounted"));
        assert!(sync(&gone, local.path()).is_err());
        assert!(local.path().join("p/a.md").exists());
        assert!(gone.put("p/a.md", b"x", &Condition::Absent).is_err());
        Ok(())
    }

    #[test]
    fn secrets_are_found() {
        assert!(secret_kind("key AKIAABCDEFGHIJKLMNOP here").is_some());
        assert!(secret_kind("aws_secret_access_key = abc").is_some());
        assert!(secret_kind("-----BEGIN OPENSSH PRIVATE KEY-----").is_some());
        assert!(secret_kind("token ghp_abcdefghijklmnopqrstuvwxyz0123456789").is_some());
        assert!(secret_kind("use the task-runner and sk-learn").is_none());
        assert!(secret_kind("AKIA is the prefix of AWS key ids").is_none());
    }

    #[test]
    fn sync_mirrors_adds_changes_and_deletes() -> Result<()> {
        let remote = tempfile::tempdir()?;
        let local = tempfile::tempdir()?;
        let store = DirBackend::new(remote.path());
        let put =
            |k: &str, b: &str, c: Condition| store.put(k, b.as_bytes(), &c).map_err(|_| err("put"));
        let e = put("p/a.md", "one", Condition::Absent)?;
        put("_global/b.md", "two", Condition::Absent)?;
        put("p/skip.txt", "x", Condition::Absent)?;
        let r = sync(&store, local.path())?;
        assert_eq!((r.fetched, r.removed, r.unchanged), (2, 0, 0));
        assert_eq!(r.skipped, vec!["p/skip.txt".to_owned()]);
        assert_eq!(std::fs::read_to_string(local.path().join("p/a.md"))?, "one");

        let e2 = put("p/a.md", "uno", Condition::Matches(e))?;
        store
            .delete("_global/b.md", blake3::hash(b"two").to_hex().as_str())
            .map_err(|_| err("del"))?;
        let r = sync(&store, local.path())?;
        assert_eq!((r.fetched, r.removed, r.unchanged), (1, 1, 0));
        assert!(!local.path().join("_global").exists());
        assert_eq!(State::load(local.path())?.etags["p/a.md"], e2);
        Ok(())
    }
}
