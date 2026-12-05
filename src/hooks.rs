//! Agent hook entry points: `kvault hook session-start|prompt|stop|pre-compact`.
//!
//! Contract: read the input (Claude Code's `JSON` on stdin, or flags from
//! another harness's adapter), print `JSON` on stdout, always exit 0. On
//! any failure print `{}` and append one line to the hook log so a week of
//! daily use can be audited. `SessionStart` output stays under Claude Code's
//! 10,000-character cap because the brief caps itself at
//! [`crate::brief::MAX_BYTES`]. Stop and `PreCompact` do no LLM work and
//! finish in milliseconds. `SessionStart` also carries upgrade notices from
//! [`crate::update`] in `systemMessage`, which the user sees and the model
//! does not; no hook waits on the network. `prompt` searches the user's
//! prompt in shadow (see [`crate::prompt`]): it logs what it found and
//! answers `{}`, so Claude Code runs it in the background.
//!
//! Claude Code gets its own response shape. Every other harness gets
//! `{"context": "<brief>", "notices": [...]}` from `SessionStart` and its
//! adapter decides how to put the brief in front of the model.

use std::collections::HashSet;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::brief::{self, BriefOptions};
use crate::capture::{self, CaptureInput};
use crate::cli::{Harness, HookArgs, HookEvent};
use crate::config::{Config, PromptSearchMode};
use crate::context::Loaded;
use crate::error::{Error, Result};
use crate::index::{self, IndexOptions};
use crate::pack::{ByteHeuristic, TokenCounter};
use crate::prompt;
use crate::querylog;
use crate::store::Store;
use crate::update;

/// Most stdin bytes a hook reads. Claude Code sends a few hundred; the
/// opencode plugin sends the session's messages and keeps them under
/// 3 MiB of `JSON`, leaving room to spare. Keep the two in step.
pub const STDIN_MAX: u64 = 4 << 20;

/// The fields of a hook's input kvault uses; the rest are ignored.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct HookInput {
    /// Never read from stdin: it comes from `--harness`.
    #[serde(skip)]
    pub harness: Harness,
    pub session_id: String,
    pub transcript_path: Option<std::path::PathBuf>,
    pub cwd: Option<std::path::PathBuf>,
    pub hook_event_name: Option<String>,
    /// `SessionStart` only: `startup`, `resume`, `clear`, `compact`, `fork`
    /// (Claude Code); `startup`, `new`, `reload`, `compact` (pi).
    pub source: Option<String>,
    /// `Stop` only: the assistant's final text for the turn.
    pub last_assistant_message: Option<String>,
    /// The version of the adapter that called the hook, when it is not
    /// Claude Code's plugin.
    pub adapter_version: Option<String>,
    /// Stop and `PreCompact`, from adapters of harnesses that keep no
    /// transcript file kvault can read (opencode): the session's messages.
    pub messages: Option<Vec<capture::Message>>,
    /// `messages` leaves out part of the session's middle.
    pub partial: bool,
    /// `UserPromptSubmit` only: the prompt the user sent.
    pub prompt: Option<String>,
}

impl HookInput {
    /// Overlay the fields given as flags.
    fn apply(&mut self, args: &HookArgs) {
        self.harness = args.harness;
        if let Some(v) = &args.session_id {
            v.clone_into(&mut self.session_id);
        }
        if let Some(v) = &args.cwd {
            self.cwd = Some(v.clone());
        }
        if let Some(v) = &args.source {
            self.source = Some(v.clone());
        }
        if let Some(v) = &args.transcript {
            self.transcript_path = Some(v.clone());
        }
        if let Some(v) = &args.adapter_version {
            self.adapter_version = Some(v.clone());
        }
        if let Some(v) = &args.prompt {
            self.prompt = Some(v.clone());
        }
    }
}

impl HookEvent {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionStart => "session-start",
            Self::Prompt => "prompt",
            Self::Stop => "stop",
            Self::PreCompact => "pre-compact",
        }
    }
}

/// How long `SessionStart` waits for another process's write lock on the
/// index before skipping its own index run. The hook has five seconds in
/// all, and the index's usual busy timeout is the same five: left alone, a
/// busy index would use up the hook's whole time and the session would get
/// no brief at all, where a slightly stale one was there for the reading.
const SESSION_START_BUSY_TIMEOUT: Duration = Duration::from_secs(1);

/// Run a hook end to end, input to the string to print. Never fails: an
/// error, or a panic, is logged and `{}` returned.
#[must_use]
pub fn run(event: HookEvent, args: &HookArgs) -> String {
    let outcome =
        std::panic::catch_unwind(|| read_input(args).and_then(|input| handle(event, &input)));
    match outcome {
        Ok(Ok(v)) => v.to_string(),
        Ok(Err(e)) => {
            log(event, &format!("{e:#}"));
            "{}".to_owned()
        }
        Err(panic) => {
            let what = panic
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown".to_owned());
            log(event, &format!("panic: {what}"));
            "{}".to_owned()
        }
    }
}

/// Claude Code writes its input to stdin. Other harnesses pass flags, and
/// their stdin is left alone: an adapter's child may inherit the agent's
/// terminal, where a read would wait for a key press.
fn read_input(args: &HookArgs) -> Result<HookInput> {
    let mut input = match args.harness {
        Harness::Claude | Harness::Opencode => read_stdin()?,
        Harness::Pi => HookInput::default(),
    };
    input.apply(args);
    Ok(input)
}

fn read_stdin() -> Result<HookInput> {
    let mut buf = String::new();
    std::io::stdin()
        .lock()
        .take(STDIN_MAX + 1)
        .read_to_string(&mut buf)?;
    // Cut off, the JSON would fail to parse with a message about its end;
    // say what actually happened.
    if buf.len() as u64 > STDIN_MAX {
        return Err(Error::Other(anyhow::anyhow!(
            "hook input is over {STDIN_MAX} bytes; not read"
        )));
    }
    if buf.trim().is_empty() {
        return Ok(HookInput::default());
    }
    serde_json::from_str(&buf).map_err(|e| Error::Other(anyhow::anyhow!("hook input: {e}")))
}

/// Handle one event with already-parsed input, loading config and index
/// from their usual locations.
///
/// # Errors
/// Returns an error if the config or index cannot be opened, or the event
/// handler fails; `run` turns that into a log line.
pub fn handle(event: HookEvent, input: &HookInput) -> Result<Value> {
    let config = Config::load()?;
    let db = Config::db_path()
        .ok_or_else(|| Error::Other(anyhow::anyhow!("no data directory available")))?;
    let mut store = Store::open(&db)?;
    let cwd = match &input.cwd {
        Some(p) => p.clone(),
        None => std::env::current_dir()?,
    };
    match event {
        HookEvent::SessionStart => session_start(&config, &mut store, input, &cwd),
        HookEvent::Prompt => {
            prompt_search(&config, &store, input, &cwd)?;
            Ok(json!({}))
        }
        HookEvent::Stop | HookEvent::PreCompact => {
            capture_session(event, &config, &mut store, input, &cwd);
            Ok(json!({}))
        }
    }
}

fn session_start(
    config: &Config,
    store: &mut Store,
    input: &HookInput,
    cwd: &Path,
) -> Result<Value> {
    // A resumed or forked session already has its context; re-injecting
    // would only break the cached prompt prefix.
    if matches!(input.source.as_deref(), Some("resume" | "fork")) {
        return Ok(respond(input.harness, None, &[]));
    }
    let notices = upgrade_notices(config, input);
    let _ = crate::team::start_background_sync(config);
    store.conn().busy_timeout(SESSION_START_BUSY_TIMEOUT)?;
    if !config.effective_roots().is_empty()
        && let Err(e) = index::run(
            config,
            store,
            &IndexOptions {
                quiet: true,
                ..IndexOptions::default()
            },
        )
    {
        // A stale brief beats none.
        log(HookEvent::SessionStart, &format!("index: {e:#}"));
    }
    let loaded = Loaded::for_session(cwd, input.harness);
    let brief = brief::build(
        store,
        &BriefOptions {
            cwd: cwd.to_path_buf(),
            budget: config.brief.budget,
            recent_days: config.brief.recent_days,
            skip: loaded.paths(),
        },
    )?;
    if brief.text.trim().is_empty() {
        return Ok(respond(input.harness, None, &notices));
    }
    let counts = store.counts()?;
    querylog::record_brief(
        config,
        querylog::BriefEvent {
            at: jiff::Timestamp::now().to_string(),
            version: querylog::version(),
            session: input.session_id.clone(),
            harness: Some(input.harness.as_str().to_owned()),
            source: input.source.clone(),
            project: brief.project,
            cwd: Some(cwd.to_path_buf()),
            tokens: ByteHeuristic.count(&brief.text),
            docs: counts.docs,
            chunks: counts.chunks,
            roots: counts.roots,
            hits: brief
                .items
                .into_iter()
                .map(|i| querylog::LoggedHit {
                    known: loaded.points_to(&i.file),
                    id: i.id,
                    path: i.path,
                    file: i.file,
                    found_by: Vec::new(),
                })
                .collect(),
        },
    );
    Ok(respond(input.harness, Some(&brief.text), &notices))
}

/// Search the user's prompt and log what was found. Nothing is returned for
/// the agent: the search runs in shadow.
fn prompt_search(config: &Config, store: &Store, input: &HookInput, cwd: &Path) -> Result<()> {
    let Some(prompt) = input.prompt.as_deref() else {
        return Ok(());
    };
    if config.prompt_search.mode == PromptSearchMode::Off
        || !config.query_log.enabled
        || input.session_id.is_empty()
    {
        return Ok(());
    }
    let Some(log_path) = Config::query_log_path() else {
        return Ok(());
    };
    let started = std::time::Instant::now();
    let briefed: HashSet<PathBuf> = querylog::read_session(&log_path, &input.session_id)?
        .into_iter()
        .filter_map(|e| match e {
            querylog::Event::Brief(b) if b.session == input.session_id => Some(b.hits),
            _ => None,
        })
        .flatten()
        .map(|h| h.file)
        .collect();
    let loaded = Loaded::for_session(cwd, input.harness);
    let outcome = prompt::run(
        store,
        prompt,
        &prompt::Session {
            id: &input.session_id,
            briefed: &briefed,
            loaded: &loaded,
        },
    )?;
    let would_add = outcome.would_add();
    querylog::record_prompt(
        config,
        querylog::PromptEvent {
            at: jiff::Timestamp::now().to_string(),
            version: querylog::version(),
            session: input.session_id.clone(),
            harness: Some(input.harness.as_str().to_owned()),
            project: brief::project_for(store, cwd)?,
            cwd: Some(cwd.to_path_buf()),
            chars: prompt.chars().count(),
            skipped: outcome.skipped.map(|s| s.as_str().to_owned()),
            terms: outcome.terms,
            would_add,
            ms: Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)),
            hits: outcome.hits,
        },
    );
    Ok(())
}

/// The `SessionStart` response for `harness`.
#[must_use]
pub fn respond(harness: Harness, brief: Option<&str>, notices: &[String]) -> Value {
    match harness {
        Harness::Claude => with_notices(
            brief.map_or_else(|| json!({}), session_start_output),
            notices,
        ),
        Harness::Pi | Harness::Opencode => {
            json!({ "context": brief.unwrap_or_default(), "notices": notices })
        }
    }
}

/// Upgrade notices for this session: the integration and the binary out of
/// step, else a newer release from the cached check. Starts the background
/// refresh when the cached answer is a day old.
///
/// Claude Code's plugin updates on its own, so the plugin can get ahead of
/// the binary (read from `CLAUDE_PLUGIN_ROOT`, set for plugin hooks). An
/// adapter written by `kvault setup` changes only when `setup` runs again,
/// so it falls behind the binary instead.
fn upgrade_notices(config: &Config, input: &HookInput) -> Vec<String> {
    let mismatch = match input.harness {
        Harness::Claude => std::env::var_os("CLAUDE_PLUGIN_ROOT")
            .and_then(|root| update::plugin_notice(Path::new(&root))),
        harness @ (Harness::Pi | Harness::Opencode) => input
            .adapter_version
            .as_deref()
            .and_then(|v| update::adapter_notice(harness, v)),
    };
    let mut notices: Vec<String> = mismatch.into_iter().collect();
    if update::enabled(config)
        && let Some(path) = update::cache_path()
    {
        // The plugin notice already says to upgrade; the release notice
        // waits for a session that does not have it.
        let check = update::session_check(&path, jiff::Timestamp::now(), notices.is_empty());
        if check.refresh {
            update::spawn_refresh();
        }
        notices.extend(check.notice);
    }
    notices
}

/// `response` with `notices` as its `systemMessage`, when there are any.
#[must_use]
pub fn with_notices(mut response: Value, notices: &[String]) -> Value {
    if !notices.is_empty() {
        response["systemMessage"] = Value::String(notices.join("\n"));
    }
    response
}

/// The `SessionStart` response that injects `text` as context.
#[must_use]
pub fn session_start_output(text: &str) -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "SessionStart",
            "additionalContext": text,
        }
    })
}

/// Write the session note and record which listed notes were used. The two
/// are independent: a note that cannot be written (read-only directory, full
/// disk, busy index) must not cost the turn its use tracking, so each
/// failure is logged and the other half still runs.
fn capture_session(
    event: HookEvent,
    config: &Config,
    store: &mut Store,
    input: &HookInput,
    cwd: &Path,
) {
    if config.capture.enabled
        && let Err(e) = write_session_note(config, store, input, cwd)
    {
        log(event, &format!("capture: {e:#}"));
    }
    if config.query_log.enabled
        && let Some(log_path) = Config::query_log_path()
        && has_transcript(input)
        && let Err(e) = capture::read_transcript(&capture_input(input, cwd))
            .and_then(|scan| querylog::mark_used(&log_path, &input.session_id, Some(cwd), &scan))
    {
        log(event, &format!("query log: {e:#}"));
    }
}

fn has_transcript(input: &HookInput) -> bool {
    input.messages.is_some() || input.transcript_path.as_deref().is_some_and(Path::is_file)
}

fn capture_input<'a>(input: &'a HookInput, cwd: &'a Path) -> CaptureInput<'a> {
    CaptureInput {
        harness: input.harness,
        session_id: &input.session_id,
        cwd,
        transcript_path: input.transcript_path.as_deref(),
        messages: input.messages.as_deref(),
        partial: input.partial,
        last_assistant_message: input.last_assistant_message.as_deref(),
    }
}

fn write_session_note(
    config: &Config,
    store: &mut Store,
    input: &HookInput,
    cwd: &Path,
) -> Result<()> {
    let written = capture::run(config, store, &capture_input(input, cwd))?;
    if let Some(path) = written {
        index::reindex_root_containing(config, store, &path)?;
    }
    Ok(())
}

/// Append one line to the hook log. Logging failures are ignored: a hook
/// must never fail because its log could not be written.
pub fn log(event: HookEvent, message: &str) {
    let Some(path) = Config::hook_log_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(
            f,
            "{} {} {}",
            jiff::Timestamp::now(),
            event.as_str(),
            message.replace('\n', " ")
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn input_ignores_unknown_fields_and_defaults_the_rest() {
        let v: HookInput = serde_json::from_str(
            r#"{"session_id":"abc","cwd":"/x","hook_event_name":"Stop","stop_hook_active":false,"permission_mode":"default"}"#,
        )
        .unwrap();
        assert_eq!(v.session_id, "abc");
        assert_eq!(v.cwd.as_deref(), Some(Path::new("/x")));
        assert!(v.source.is_none());
        assert!(v.last_assistant_message.is_none());
    }

    #[test]
    fn session_start_output_shape() {
        let v = session_start_output("hello");
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "SessionStart");
        assert_eq!(v["hookSpecificOutput"]["additionalContext"], "hello");
    }
}
