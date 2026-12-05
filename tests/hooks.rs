//! `kvault hook` end to end: stdin JSON in, JSON out, exit 0 always, notes
//! written where the design says.

#![allow(clippy::unwrap_used)]

mod common;

use std::path::Path;

use assert_cmd::Command;
use common::{Fixture, fixture, write};

struct Env {
    fx: Fixture,
    config: std::path::PathBuf,
    log: std::path::PathBuf,
}

fn env(fallback_dir: Option<&str>) -> Env {
    let mut fx = fixture();
    if let Some(d) = fallback_dir {
        d.clone_into(&mut fx.config.capture.fallback_dir);
    }
    let config = fx.base.join("config.toml");
    std::fs::write(&config, fx.config.to_toml().unwrap()).unwrap();
    let log = fx.base.join("hooks.log");
    Env { fx, config, log }
}

impl Env {
    fn kvault(&self) -> Command {
        let mut cmd = Command::cargo_bin("kvault").unwrap();
        cmd.env("KVAULT_CONFIG", &self.config);
        cmd.env("KVAULT_DB", self.fx.base.join("index.db"));
        cmd.env("KVAULT_LOG", &self.log);
        // Tests that exercise the update check turn it back on, pointed at
        // a local file; no test reaches crates.io.
        cmd.env("KVAULT_NO_UPDATE_CHECK", "1");
        cmd.env_remove("KVAULT_UPDATE_URL");
        cmd.env_remove("CLAUDE_PLUGIN_ROOT");
        for (var, _) in kvault::querylog::SESSION_ENVS {
            cmd.env_remove(var);
        }
        cmd
    }

    /// A hook as pi's adapter runs it: input as flags, nothing on stdin.
    fn pi_hook(&self, event: &str, flags: &[&str]) -> serde_json::Value {
        let out = self
            .kvault()
            .args(["hook", event, "--harness", "pi"])
            .args(flags)
            .assert()
            .success();
        let text = String::from_utf8(out.get_output().stdout.clone()).unwrap();
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text:?}"))
    }

    fn hook(&self, event: &str, stdin: &str) -> serde_json::Value {
        let out = self
            .kvault()
            .args(["hook", event])
            .write_stdin(stdin)
            .assert()
            .success();
        let text = String::from_utf8(out.get_output().stdout.clone()).unwrap();
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text:?}"))
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

fn transcript(path: &Path, cwd: &Path) {
    let lines = [
        serde_json::json!({"type":"mode","mode":"normal"}).to_string(),
        serde_json::json!({"parentUuid":null,"isSidechain":false,"type":"user","isMeta":true,
            "message":{"role":"user","content":"<local-command-caveat>x</local-command-caveat>"},
            "timestamp":"2026-10-28T16:45:25.275Z","cwd":cwd}).to_string(),
        serde_json::json!({"parentUuid":"a","isSidechain":false,"type":"user",
            "message":{"role":"user","content":"Switch the index to WAL mode please"},
            "timestamp":"2026-10-28T16:45:30.000Z","cwd":cwd}).to_string(),
        serde_json::json!({"parentUuid":"b","isSidechain":false,"type":"assistant",
            "message":{"role":"assistant","content":[
                {"type":"text","text":"Looking at the store."},
                {"type":"tool_use","id":"t1","name":"Read","input":{"file_path":cwd.join("src/store.rs")}}
            ]},"timestamp":"2026-10-28T16:45:40.000Z"}).to_string(),
        serde_json::json!({"parentUuid":"c","isSidechain":false,"type":"assistant",
            "message":{"role":"assistant","content":[
                {"type":"tool_use","id":"t2","name":"Edit","input":{"file_path":cwd.join("src/store.rs"),"old_string":"a","new_string":"b"}}
            ]},"timestamp":"2026-10-28T16:46:00.000Z"}).to_string(),
        serde_json::json!({"parentUuid":"d","isSidechain":false,"type":"assistant",
            "message":{"role":"assistant","content":[{"type":"text","text":"Done from the transcript."}]},
            "timestamp":"2026-10-28T16:46:10.000Z"}).to_string(),
    ];
    write(path, &(lines.join("\n") + "\n"));
}

#[test]
fn session_start_injects_the_brief_for_the_project() {
    let e = env(None);
    let cwd = e.fx.base.join("proj-a");
    let v = e.hook(
        "session-start",
        &serde_json::json!({"session_id":"s1","cwd":cwd,"source":"startup","hook_event_name":"SessionStart"}).to_string(),
    );
    let ctx = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_else(|| panic!("no additionalContext in {v}"));
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "SessionStart");
    assert!(ctx.contains("proj-a"), "{ctx}");
    assert!(ctx.contains("Architecture"), "pinned note missing: {ctx}");
    assert!(ctx.len() <= kvault::brief::MAX_BYTES);
    assert_eq!(e.log(), "", "hook logged an error");
}

#[test]
fn session_start_is_silent_on_resume_and_fork() {
    let e = env(None);
    for source in ["resume", "fork"] {
        let v = e.hook(
            "session-start",
            &serde_json::json!({"session_id":"s1","cwd":e.fx.base.join("proj-a"),"source":source})
                .to_string(),
        );
        assert_eq!(v, serde_json::json!({}), "{source}");
    }
}

#[test]
fn bad_input_exits_zero_prints_empty_object_and_logs() {
    let e = env(None);
    let v = e.hook("session-start", "this is not json");
    assert_eq!(v, serde_json::json!({}));
    let log = e.log();
    assert!(log.contains("session-start hook input"), "{log}");
    assert_eq!(log.lines().count(), 1);
}

#[test]
fn empty_input_still_answers() {
    let e = env(None);
    // No cwd in the input: the brief is for the process cwd, which belongs
    // to no project, so it is the global brief.
    let v = e.hook("stop", "");
    assert_eq!(v, serde_json::json!({}));
    assert_eq!(e.log(), "");
}

#[test]
fn stop_writes_one_session_note_per_session_and_indexes_it() {
    let e = env(None);
    let cwd = e.fx.base.join("proj-a");
    let t = e.fx.base.join("transcript.jsonl");
    transcript(&t, &cwd);
    let input = serde_json::json!({
        "session_id":"deadbeef-1234-5678","cwd":cwd,"transcript_path":t,
        "hook_event_name":"Stop","stop_hook_active":false,
        "last_assistant_message":"Switched to WAL mode. <private>password hunter2</private> AKIAIOSFODNN7EXAMPLE was in the env."
    })
    .to_string();

    let v = e.hook("stop", &input);
    assert_eq!(v, serde_json::json!({}));
    assert_eq!(e.log(), "", "hook logged an error");

    let sessions = cwd.join("notes/sessions");
    let files: Vec<_> = std::fs::read_dir(&sessions)
        .unwrap()
        .map(|d| d.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let path = &files[0];
    let name = path.file_name().unwrap().to_string_lossy();
    assert!(name.ends_with("-deadbeef.md"), "{name}");
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.starts_with("---\ntitle: Switch the index to WAL mode please\nkind: session\nproject: proj-a\nsession: deadbeef\n"), "{text}");
    assert!(text.contains("files_touched:\n- src/store.rs\n"), "{text}");
    assert!(
        text.contains("## Last response\n\nSwitched to WAL mode.  [redacted] was in the env.\n"),
        "{text}"
    );
    assert!(!text.contains("hunter2"));
    assert!(
        text.contains("- src/store.rs (edited ×1, read ×1)"),
        "{text}"
    );

    // Indexed: searchable right away, scoped to the project.
    e.kvault()
        .args([
            "search",
            "WAL mode",
            "--project",
            "proj-a",
            "--format",
            "paths",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("sessions/"));

    // A second Stop in the same session rewrites the same file.
    e.hook("stop", &input);
    assert_eq!(std::fs::read_dir(&sessions).unwrap().count(), 1);
}

#[test]
fn pre_compact_uses_the_transcript_for_the_last_message() {
    let e = env(None);
    let cwd = e.fx.base.join("proj-a");
    let t = e.fx.base.join("transcript.jsonl");
    transcript(&t, &cwd);
    e.hook(
        "pre-compact",
        &serde_json::json!({"session_id":"cafe0001","cwd":cwd,"transcript_path":t,"trigger":"auto"}).to_string(),
    );
    assert_eq!(e.log(), "");
    let dir = cwd.join("notes/sessions");
    let path = std::fs::read_dir(&dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let text = std::fs::read_to_string(path).unwrap();
    assert!(
        text.contains("## Last response\n\nDone from the transcript.\n"),
        "{text}"
    );
}

#[test]
fn stop_falls_back_when_the_project_has_no_notes_dir() {
    let fallback_holder = tempfile::tempdir().unwrap();
    let fallback = fallback_holder.path().join("sessions");
    let e = env(Some(&fallback.to_string_lossy()));
    let cwd = e.fx.base.join("loose");
    std::fs::create_dir_all(&cwd).unwrap();
    let t = e.fx.base.join("transcript.jsonl");
    transcript(&t, &cwd);
    e.hook(
        "stop",
        &serde_json::json!({"session_id":"abcd0000","cwd":cwd,"transcript_path":t,"last_assistant_message":"ok"}).to_string(),
    );
    assert_eq!(e.log(), "");
    let dir = fallback.join("loose");
    let names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|d| d.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(names[0].ends_with("-abcd0000.md"));
    assert!(!e.fx.base.join("loose/notes").exists());
    // No root was configured for it, yet the note is indexed under the
    // project the directory is named for.
    e.kvault()
        .args(["list", "--project", "loose"])
        .assert()
        .success()
        .stdout(predicates::str::contains(names[0].as_str()))
        .stdout(predicates::str::contains("1 documents"));
    e.kvault()
        .args(["search", "WAL mode", "--format", "paths"])
        .assert()
        .success()
        .stdout(predicates::str::contains(format!(
            "loose/loose/{}",
            names[0]
        )));
}

/// The log lines as `JSON` values.
fn query_log(e: &Env) -> Vec<serde_json::Value> {
    std::fs::read_to_string(e.fx.base.join("queries.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn queries_are_logged_and_stop_marks_the_results_that_were_used() {
    let e = env(None);
    let cwd = e.fx.base.join("proj-a");
    for (command, session) in [("recall", Some("sess-0001")), ("search", None)] {
        let mut cmd = e.kvault();
        cmd.current_dir(&cwd).args([command, "lambda cold start"]);
        match session {
            Some(s) => cmd.env("CLAUDE_CODE_SESSION_ID", s),
            None => cmd.env_remove("CLAUDE_CODE_SESSION_ID"),
        };
        cmd.assert().success();
    }
    let log = query_log(&e);
    assert_eq!(log.len(), 2, "{log:?}");
    let recall = &log[0];
    assert_eq!(recall["event"], "query");
    assert_eq!(recall["command"], "recall");
    assert_eq!(recall["query"], "lambda cold start");
    assert_eq!(recall["budget"], 1500);
    assert_eq!(recall["session"], "sess-0001");
    assert!(log[1].get("session").is_none(), "run outside a session");
    let hits = recall["hits"].as_array().unwrap();
    assert!(hits.len() >= 2, "{hits:?}");
    let plan = hits
        .iter()
        .find(|h| h["path"].as_str().unwrap().ends_with("notes/plan.md"))
        .unwrap();
    let fact = hits
        .iter()
        .find(|h| h["path"].as_str().unwrap().ends_with("lambda-timeouts.md"))
        .unwrap();

    // The session then fetches one hit by id and reads the other's file.
    let t = e.fx.base.join("transcript.jsonl");
    let later = "2999-01-01T00:00:00.000Z";
    let lines = [
        serde_json::json!({"type":"user","message":{"role":"user","content":"why is it slow"},
            "timestamp":"2026-10-28T16:45:30.000Z"}).to_string(),
        serde_json::json!({"type":"assistant","timestamp":later,"message":{"role":"assistant","content":[
            {"type":"tool_use","id":"t1","name":"Bash","input":{"command":format!("kvault get {}", fact["id"].as_str().unwrap())}},
            {"type":"tool_use","id":"t2","name":"Read","input":{"file_path":plan["file"]}}
        ]}}).to_string(),
    ];
    write(&t, &(lines.join("\n") + "\n"));
    let input = serde_json::json!({"session_id":"sess-0001","cwd":cwd,"transcript_path":t,
        "last_assistant_message":"done"})
    .to_string();
    e.hook("stop", &input);
    e.hook("stop", &input);
    assert_eq!(e.log(), "");
    let mut uses: Vec<(String, String)> = query_log(&e)
        .iter()
        .filter(|l| l["event"] == "use")
        .map(|l| {
            assert_eq!(l["session"], "sess-0001");
            assert_eq!(l["query_at"], recall["at"]);
            (
                l["id"].as_str().unwrap().to_owned(),
                l["how"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    uses.sort();
    let mut expected = vec![
        (fact["id"].as_str().unwrap().to_owned(), "get".to_owned()),
        (plan["id"].as_str().unwrap().to_owned(), "file".to_owned()),
    ];
    expected.sort();
    assert_eq!(uses, expected, "each use once, however often Stop runs");
}

#[test]
fn briefs_and_sessions_are_logged_and_report_summarises_them() {
    let e = env(None);
    let cwd = e.fx.base.join("proj-a");
    let start =
        serde_json::json!({"session_id":"sess-0002","cwd":cwd,"source":"startup"}).to_string();
    e.hook("session-start", &start);
    let log = query_log(&e);
    assert_eq!(log.len(), 1, "{log:?}");
    let brief = &log[0];
    assert_eq!(brief["event"], "brief");
    assert_eq!(brief["session"], "sess-0002");
    assert_eq!(brief["project"], "proj-a");
    assert_eq!(brief["source"], "startup");
    assert!(brief["tokens"].as_u64().unwrap() > 0);
    assert!(brief["docs"].as_i64().unwrap() >= 8);
    assert!(brief["version"].is_string());
    let listed = brief["hits"].as_array().unwrap();
    assert!(!listed.is_empty());

    // The session reads a note the brief listed, and never searches.
    let t = e.fx.base.join("transcript.jsonl");
    let lines = [
        serde_json::json!({"type":"user","message":{"role":"user","content":"carry on"},
            "timestamp":"2026-10-28T16:45:30.000Z"}).to_string(),
        serde_json::json!({"type":"assistant","timestamp":"2999-01-01T00:00:00.000Z","message":{"role":"assistant","content":[
            {"type":"tool_use","id":"t1","name":"Read","input":{"file_path":listed[0]["file"]}}
        ]}}).to_string(),
    ];
    write(&t, &(lines.join("\n") + "\n"));
    let stop = serde_json::json!({"session_id":"sess-0002","cwd":cwd,"transcript_path":t,
        "last_assistant_message":"done"})
    .to_string();
    e.hook("stop", &stop);
    e.hook("stop", &stop);
    assert_eq!(e.log(), "");
    let log = query_log(&e);
    let of = |kind: &str| log.iter().filter(|l| l["event"] == kind).count();
    assert_eq!(
        (of("brief"), of("session"), of("use"), of("query")),
        (1, 1, 1, 0)
    );
    let used = log.iter().find(|l| l["event"] == "use").unwrap();
    assert_eq!(used["from"], "brief");
    assert_eq!(used["how"], "file");
    assert_eq!(used["query_at"], brief["at"]);

    let out = e.kvault().args(["report"]).assert().success();
    let text = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(
        text.contains("sessions  1 given a brief, 1 completed a turn"),
        "{text}"
    );
    assert!(
        text.contains(
            "0 searched (0%), 0 used a result (0%), 1 used a note only the brief named (100%)"
        ),
        "{text}"
    );
    assert!(text.contains("uses      brief:file 1"), "{text}");
    assert!(
        !text.contains("proj-a"),
        "no project names in the summary:\n{text}"
    );
    let json = e.kvault().args(["report", "--json"]).assert().success();
    let v: serde_json::Value = serde_json::from_slice(&json.get_output().stdout).unwrap();
    assert_eq!(v["sessions"]["followed_the_brief"], 1);
    assert_eq!(v["briefs"]["injected"], 1);
    e.kvault()
        .args(["report", "--full", "--since", "1d"])
        .assert()
        .success()
        .stdout(predicates::str::contains("\"event\":\"brief\""));
    e.kvault()
        .args(["report", "--since", "soon"])
        .assert()
        .failure();
}

#[test]
fn query_log_can_be_disabled() {
    let mut e = env(None);
    e.fx.config.query_log.enabled = false;
    std::fs::write(&e.config, e.fx.config.to_toml().unwrap()).unwrap();
    e.kvault().args(["recall", "lambda"]).assert().success();
    assert!(query_log(&e).is_empty());
}

#[test]
fn stop_writes_nothing_without_a_session_or_content() {
    let e = env(None);
    let cwd = e.fx.base.join("proj-a");
    e.hook(
        "stop",
        &serde_json::json!({"session_id":"","cwd":cwd,"last_assistant_message":"x"}).to_string(),
    );
    e.hook(
        "stop",
        &serde_json::json!({"session_id":"s2","cwd":cwd}).to_string(),
    );
    assert!(!cwd.join("notes/sessions").exists());
    assert_eq!(e.log(), "");
}

#[test]
fn capture_can_be_disabled() {
    let mut e = env(None);
    e.fx.config.capture.enabled = false;
    std::fs::write(&e.config, e.fx.config.to_toml().unwrap()).unwrap();
    let cwd = e.fx.base.join("proj-a");
    e.hook(
        "stop",
        &serde_json::json!({"session_id":"s3","cwd":cwd,"last_assistant_message":"x"}).to_string(),
    );
    assert!(!cwd.join("notes/sessions").exists());
}

/// A `notes/` directory no configured root covers belongs to someone else
/// (a third-party checkout): the session note goes to the fallback, where it
/// is indexed, and nothing is written into their repository.
#[test]
fn stop_does_not_write_into_a_notes_dir_that_is_not_indexed() {
    let fallback_holder = tempfile::tempdir().unwrap();
    let fallback = fallback_holder.path().join("sessions");
    let e = env(Some(&fallback.to_string_lossy()));
    // Two levels down, so the fixture's `*/notes` root does not reach it.
    let cwd = e.fx.base.join("vendor/upstream");
    std::fs::create_dir_all(cwd.join(".git")).unwrap();
    write(&cwd.join("notes/RELEASE.md"), "# Their release notes\n");
    let t = e.fx.base.join("transcript.jsonl");
    transcript(&t, &cwd);
    e.hook(
        "stop",
        &serde_json::json!({"session_id":"abcd1111","cwd":cwd,"transcript_path":t,"last_assistant_message":"ok"}).to_string(),
    );
    assert_eq!(e.log(), "");
    assert!(!cwd.join("notes/sessions").exists());
    let names: Vec<_> = std::fs::read_dir(fallback.join("upstream"))
        .unwrap()
        .map(|d| d.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(names[0].ends_with("-abcd1111.md"));
}

/// The session note and the use tracking are independent: when the note
/// cannot be written, the turn is still recorded.
#[test]
fn a_failed_capture_does_not_skip_use_tracking() {
    let e = env(None);
    let cwd = e.fx.base.join("proj-a");
    // A file where the sessions directory should be.
    std::fs::write(cwd.join("notes/sessions"), "in the way").unwrap();
    let t = e.fx.base.join("transcript.jsonl");
    transcript(&t, &cwd);
    let v = e.hook(
        "stop",
        &serde_json::json!({"session_id":"abcd2222","cwd":cwd,"transcript_path":t,"last_assistant_message":"ok"}).to_string(),
    );
    assert_eq!(v, serde_json::json!({}));
    let log = e.log();
    assert!(log.contains(" stop capture: "), "{log}");
    let sessions: Vec<_> = query_log(&e)
        .into_iter()
        .filter(|l| l["event"] == "session" && l["session"] == "abcd2222")
        .collect();
    assert_eq!(sessions.len(), 1, "{:?}", query_log(&e));
}

/// Another process holding the index's write lock must not cost the session
/// its brief: the hook has five seconds in all.
#[test]
fn session_start_gives_a_stale_brief_when_the_index_is_locked() {
    let e = env(None);
    let cwd = e.fx.base.join("proj-a");
    e.fx.store.conn().execute_batch("BEGIN IMMEDIATE").unwrap();
    let began = std::time::Instant::now();
    let v = e.hook(
        "session-start",
        &serde_json::json!({"session_id":"abcd3333","cwd":cwd,"source":"startup"}).to_string(),
    );
    let took = began.elapsed();
    e.fx.store.conn().execute_batch("ROLLBACK").unwrap();
    let text = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_else(|| panic!("no brief: {v}"));
    assert!(text.starts_with("# kvault: proj-a"), "{text}");
    assert!(e.log().contains(" session-start index: "), "{}", e.log());
    assert!(
        took < std::time::Duration::from_millis(3500),
        "waited {took:?} for the lock"
    );
}

fn start_input(e: &Env) -> String {
    serde_json::json!({"session_id":"s1","cwd":e.fx.base.join("proj-a"),"source":"startup"})
        .to_string()
}

fn write_plugin(dir: &Path, version: &str) {
    write(
        &dir.join(".claude-plugin/plugin.json"),
        &format!(r#"{{"name":"kvault","version":"{version}"}}"#),
    );
}

#[test]
fn session_start_says_when_the_plugin_is_newer_than_the_binary() {
    let e = env(None);
    let plugin = e.fx.base.join("plugin");
    write_plugin(&plugin, "99.0.0");
    let out = e
        .kvault()
        .env("CLAUDE_PLUGIN_ROOT", &plugin)
        .args(["hook", "session-start"])
        .write_stdin(start_input(&e))
        .assert()
        .success();
    let v: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    let msg = v["systemMessage"].as_str().unwrap_or_else(|| panic!("{v}"));
    assert!(msg.contains("plugin is 99.0.0"), "{msg}");
    assert!(msg.contains("cargo install kvault"), "{msg}");
    // The brief is still there, and the notice is not in it.
    let ctx = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(!ctx.contains("cargo install"), "{ctx}");

    write_plugin(&plugin, env!("CARGO_PKG_VERSION"));
    let out = e
        .kvault()
        .env("CLAUDE_PLUGIN_ROOT", &plugin)
        .args(["hook", "session-start"])
        .write_stdin(start_input(&e))
        .assert()
        .success();
    let v: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert!(v.get("systemMessage").is_none(), "{v}");
}

/// A sparse-index file served from disk in place of crates.io.
fn local_index(e: &Env, versions: &[&str]) -> String {
    let lines: Vec<String> = versions
        .iter()
        .map(|v| serde_json::json!({"name":"kvault","vers":v,"yanked":false}).to_string())
        .collect();
    let path = e.fx.base.join("index-file");
    std::fs::write(&path, lines.join("\n")).unwrap();
    format!("file://{}", path.display())
}

#[test]
fn session_start_refreshes_in_the_background_then_tells_once() {
    let e = env(None);
    let url = local_index(&e, &["0.1.0", "99.0.0"]);
    let cache = e.fx.base.join("latest-release.json");
    let hook = || {
        let out = e
            .kvault()
            .env_remove("KVAULT_NO_UPDATE_CHECK")
            .env("KVAULT_UPDATE_URL", &url)
            .args(["hook", "session-start"])
            .write_stdin(start_input(&e))
            .assert()
            .success();
        serde_json::from_slice::<serde_json::Value>(&out.get_output().stdout).unwrap()
    };

    // First session: nothing known yet, so no notice; a refresh starts.
    assert!(hook().get("systemMessage").is_none());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !std::fs::read_to_string(&cache)
        .unwrap_or_default()
        .contains("99.0.0")
    {
        assert!(
            std::time::Instant::now() < deadline,
            "background refresh never wrote the cache"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // Next session: told once, then not again.
    let v = hook();
    let msg = v["systemMessage"].as_str().unwrap_or_else(|| panic!("{v}"));
    assert!(msg.contains("kvault 99.0.0 is available"), "{msg}");
    assert!(hook().get("systemMessage").is_none());
    assert_eq!(e.log(), "", "hook logged an error");
}

#[test]
fn turned_off_the_release_check_writes_and_spawns_nothing() {
    let e = env(None);
    let url = local_index(&e, &["99.0.0"]);
    let cache = e.fx.base.join("latest-release.json");
    // Off by environment variable (the harness sets it)...
    e.kvault()
        .env("KVAULT_UPDATE_URL", &url)
        .args(["hook", "session-start"])
        .write_stdin(start_input(&e))
        .assert()
        .success();
    // ...and by config.
    let mut config = e.fx.config.clone();
    config.update_check.enabled = false;
    std::fs::write(&e.config, config.to_toml().unwrap()).unwrap();
    e.kvault()
        .env_remove("KVAULT_NO_UPDATE_CHECK")
        .env("KVAULT_UPDATE_URL", &url)
        .args(["hook", "session-start"])
        .write_stdin(start_input(&e))
        .assert()
        .success();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!cache.exists(), "the release check ran while turned off");
}

/// A pi session file: the header, the kvault brief the extension injected,
/// a bare command, the first prompt, tool calls with paths relative to the
/// session's cwd, and a final answer.
fn pi_session(path: &Path, cwd: &Path) {
    let msg = |id: &str, at: &str, message: serde_json::Value| {
        serde_json::json!({"type":"message","id":id,"parentId":null,"timestamp":at,"message":message})
            .to_string()
    };
    let lines = [
        serde_json::json!({"type":"session","version":3,"id":"019ad6f2-7c3e-7b4a-9d1e-5f0c2a8b4e61",
            "timestamp":"2026-12-01T18:00:00.000Z","cwd":cwd}).to_string(),
        serde_json::json!({"type":"custom_message","id":"a0","parentId":null,"timestamp":"2026-12-01T18:00:01.000Z",
            "customType":"kvault-brief","content":"# kvault: brief","display":false}).to_string(),
        msg("a1", "2026-12-01T18:00:02.000Z", serde_json::json!({"role":"user",
            "content":[{"type":"text","text":"/model"}],"timestamp":1})),
        msg("a2", "2026-12-01T18:00:03.000Z", serde_json::json!({"role":"user",
            "content":[{"type":"text","text":"Make the store use WAL mode"}],"timestamp":2})),
        msg("a3", "2026-12-01T18:00:04.000Z", serde_json::json!({"role":"assistant","content":[
            {"type":"thinking","thinking":"hm"},
            {"type":"toolCall","id":"t1","name":"read","arguments":{"path":"src/store.rs"}},
            {"type":"toolCall","id":"t2","name":"bash","arguments":{"command":"kvault get 1a2b3c4d"}}
        ],"stopReason":"toolUse","timestamp":3})),
        msg("a4", "2026-12-01T18:00:05.000Z", serde_json::json!({"role":"toolResult","toolCallId":"t1",
            "toolName":"read","content":[{"type":"text","text":"fn open() {}"}],"isError":false,"timestamp":4})),
        msg("a5", "2026-12-01T18:00:06.000Z", serde_json::json!({"role":"assistant","content":[
            {"type":"toolCall","id":"t3","name":"edit","arguments":{"path":"src/store.rs",
                "edits":[{"oldText":"a","newText":"b"}]}}
        ],"timestamp":5})),
        msg("a6", "2026-12-01T18:00:07.000Z", serde_json::json!({"role":"assistant","content":[
            {"type":"text","text":"WAL is on, from the pi transcript."}],"stopReason":"stop","timestamp":6})),
    ];
    write(path, &(lines.join("\n") + "\n"));
}

#[test]
fn pi_session_start_returns_the_brief_as_context() {
    let e = env(None);
    let cwd = e.fx.base.join("proj-a");
    let cwd = cwd.to_str().unwrap();
    let v = e.pi_hook(
        "session-start",
        &[
            "--session-id",
            "019ad6f2",
            "--cwd",
            cwd,
            "--source",
            "startup",
        ],
    );
    let ctx = v["context"]
        .as_str()
        .unwrap_or_else(|| panic!("no context in {v}"));
    assert!(
        ctx.contains("proj-a") && ctx.contains("Architecture"),
        "{ctx}"
    );
    assert_eq!(v["notices"], serde_json::json!([]));
    assert!(v.get("hookSpecificOutput").is_none(), "Claude's shape: {v}");
    assert_eq!(e.log(), "", "hook logged an error");

    let brief = query_log(&e)
        .into_iter()
        .find(|l| l["event"] == "brief")
        .unwrap();
    assert_eq!(brief["harness"], "pi");
    assert_eq!(brief["session"], "019ad6f2");

    let v = e.pi_hook(
        "session-start",
        &[
            "--session-id",
            "019ad6f2",
            "--cwd",
            cwd,
            "--source",
            "resume",
        ],
    );
    assert_eq!(v, serde_json::json!({"context": "", "notices": []}));
}

#[test]
fn pi_session_start_says_when_the_extension_is_older_than_the_binary() {
    let e = env(None);
    let cwd = e.fx.base.join("proj-a");
    let flags = [
        "--session-id",
        "s",
        "--cwd",
        cwd.to_str().unwrap(),
        "--source",
        "startup",
    ];
    let v = e.pi_hook(
        "session-start",
        &[&flags[..], &["--adapter-version", "0.0.1"]].concat(),
    );
    let notices = v["notices"].as_array().unwrap();
    assert_eq!(notices.len(), 1, "{v}");
    assert!(
        notices[0].as_str().unwrap().contains("kvault setup pi"),
        "{v}"
    );
    let current = env!("CARGO_PKG_VERSION");
    let v = e.pi_hook(
        "session-start",
        &[&flags[..], &["--adapter-version", current]].concat(),
    );
    assert_eq!(v["notices"], serde_json::json!([]));
}

#[test]
fn pi_stop_writes_the_session_note_from_the_pi_transcript() {
    let e = env(None);
    let cwd = e.fx.base.join("proj-a");
    let t = e.fx.base.join("2026-12-01T18-00-00-000Z_019ad6f2.jsonl");
    pi_session(&t, &cwd);
    let v = e.pi_hook(
        "stop",
        &[
            "--session-id",
            "019ad6f2-7c3e-7b4a-9d1e-5f0c2a8b4e61",
            "--cwd",
            cwd.to_str().unwrap(),
            "--transcript",
            t.to_str().unwrap(),
        ],
    );
    assert_eq!(v, serde_json::json!({}));
    assert_eq!(e.log(), "", "hook logged an error");

    let sessions = cwd.join("notes/sessions");
    let files: Vec<_> = std::fs::read_dir(&sessions)
        .unwrap()
        .map(|d| d.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let name = files[0].file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(name, "2026-12-01-2a8b4e61.md");
    let text = std::fs::read_to_string(&files[0]).unwrap();
    assert!(
        text.contains("title: Make the store use WAL mode\n"),
        "{text}"
    );
    assert!(text.contains("files_touched:\n- src/store.rs\n"), "{text}");
    assert!(
        text.contains("- src/store.rs (edited ×1, read ×1)"),
        "{text}"
    );
    assert!(
        text.contains("WAL is on, from the pi transcript."),
        "{text}"
    );
    assert!(
        !text.contains("# kvault: brief"),
        "the injected brief is not a prompt: {text}"
    );
    assert!(!text.contains("/model"), "{text}");
}

#[test]
fn pi_queries_carry_the_session_from_pi_session_id() {
    let e = env(None);
    let cwd = e.fx.base.join("proj-a");
    e.kvault()
        .current_dir(&cwd)
        .env("PI_SESSION_ID", "019ad6f2")
        .args(["recall", "lambda cold start"])
        .assert()
        .success();
    let q = query_log(&e)
        .into_iter()
        .find(|l| l["event"] == "query")
        .unwrap();
    assert_eq!(q["session"], "019ad6f2");
    assert_eq!(q["harness"], "pi");
}

/// The messages the opencode plugin sends: V1 tools with `filePath`, a V2
/// relative `path`, a patch, the shell under both names, and a final answer.
fn opencode_messages(cwd: &Path) -> serde_json::Value {
    serde_json::json!([
        {"role":"user","at":"2026-12-02T09:00:00.000Z","text":"Make the store use WAL mode","tools":[]},
        {"role":"assistant","at":"2026-12-02T09:00:01.000Z","text":"Looking.","tools":[
            {"name":"read","input":{"filePath": cwd.join("src/store.rs")}},
            {"name":"bash","input":{"command":"kvault get 1a2b3c4d"}}
        ]},
        {"role":"assistant","at":"2026-12-02T09:00:02.000Z","text":"","tools":[
            {"name":"edit","input":{"path":"src/store.rs"}},
            {"name":"apply_patch","input":{"patchText":"*** Begin Patch\n*** Update File: src/index.rs\n@@\n-a\n+b\n*** Add File: src/wal.rs\n+x\n*** End Patch"}},
            {"name":"shell","input":{"command":"cargo test"}}
        ]},
        {"role":"assistant","at":"2026-12-02T09:00:03.000Z","text":"WAL is on, from opencode.","tools":[]}
    ])
}

fn opencode_hook(e: &Env, event: &str, input: &serde_json::Value) -> serde_json::Value {
    let out = e
        .kvault()
        .args(["hook", event, "--harness", "opencode"])
        .write_stdin(input.to_string())
        .assert()
        .success();
    let text = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("{err}: {text:?}"))
}

#[test]
fn opencode_session_start_returns_the_brief_as_context() {
    let e = env(None);
    let cwd = e.fx.base.join("proj-a");
    let v = opencode_hook(
        &e,
        "session-start",
        &serde_json::json!({"session_id":"ses_4f2a1c0e9ffeAbCdEfGhIjKlMn","cwd":cwd,"source":"startup",
            "adapter_version":"0.0.1"}),
    );
    let ctx = v["context"]
        .as_str()
        .unwrap_or_else(|| panic!("no context in {v}"));
    assert!(ctx.contains("Architecture"), "{ctx}");
    assert!(
        v["notices"][0]
            .as_str()
            .unwrap()
            .contains("kvault setup opencode"),
        "{v}"
    );
    assert_eq!(e.log(), "", "hook logged an error");
    let brief = query_log(&e)
        .into_iter()
        .find(|l| l["event"] == "brief")
        .unwrap();
    assert_eq!(brief["harness"], "opencode");
}

#[test]
fn opencode_stop_writes_the_session_note_from_the_messages() {
    let e = env(None);
    let cwd = e.fx.base.join("proj-a");
    for id in [
        "ses_4f2a1c0e9ffeAbCdEfGhIjKlMn",
        "ses_4f2a1c0e9ffeZyXwVuTsRqPoNm",
    ] {
        let v = opencode_hook(
            &e,
            "stop",
            &serde_json::json!({"session_id":id,"cwd":cwd,"messages":opencode_messages(&cwd)}),
        );
        assert_eq!(v, serde_json::json!({}));
    }
    assert_eq!(e.log(), "", "hook logged an error");

    let mut names: Vec<_> = std::fs::read_dir(cwd.join("notes/sessions"))
        .unwrap()
        .map(|d| d.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    // Ids begun the same moment share their start; the tail tells them apart.
    assert_eq!(names, ["2026-12-02-GhIjKlMn.md", "2026-12-02-TsRqPoNm.md"]);
    let text = std::fs::read_to_string(cwd.join("notes/sessions").join(&names[0])).unwrap();
    assert!(
        text.contains("title: Make the store use WAL mode\n"),
        "{text}"
    );
    assert!(
        text.contains("- src/store.rs (edited ×1, read ×1)"),
        "{text}"
    );
    assert!(text.contains("- src/index.rs (edited ×1)"), "{text}");
    assert!(text.contains("- src/wal.rs (edited ×1)"), "{text}");
    assert!(text.contains("WAL is on, from opencode."), "{text}");
}

#[test]
fn input_over_the_stdin_cap_is_refused_by_name() {
    let e = env(None);
    let big = format!(
        "{{\"session_id\":\"ses_x\",\"messages\":[{{\"role\":\"user\",\"text\":\"{}\"}}]}}",
        "a".repeat(usize::try_from(kvault::hooks::STDIN_MAX).unwrap())
    );
    let v = opencode_hook(&e, "stop", &serde_json::from_str(&big).unwrap());
    assert_eq!(v, serde_json::json!({}));
    assert!(e.log().contains("hook input is over"), "{}", e.log());
}

#[test]
fn an_agent_started_from_claude_code_keeps_its_own_session() {
    let e = env(None);
    for (var, id, harness) in [
        ("PI_SESSION_ID", "019ad6f2-inner", "pi"),
        ("OPENCODE_SESSION_ID", "ses_inner", "opencode"),
    ] {
        e.kvault()
            .current_dir(e.fx.base.join("proj-a"))
            .env("CLAUDE_CODE_SESSION_ID", "outer-claude-session")
            .env(var, id)
            .args(["recall", "lambda cold start"])
            .assert()
            .success();
        let q = query_log(&e)
            .into_iter()
            .rfind(|l| l["event"] == "query")
            .unwrap();
        assert_eq!(q["session"], id);
        assert_eq!(q["harness"], harness);
    }
}

#[test]
fn opencode_queries_carry_the_session_from_opencode_session_id() {
    let e = env(None);
    e.kvault()
        .current_dir(e.fx.base.join("proj-a"))
        .env("OPENCODE_SESSION_ID", "ses_4f2a1c0e9ffeAbCdEfGhIjKlMn")
        .args(["recall", "lambda cold start"])
        .assert()
        .success();
    let q = query_log(&e)
        .into_iter()
        .find(|l| l["event"] == "query")
        .unwrap();
    assert_eq!(q["harness"], "opencode");
}

/// The model already has the instruction files of its working directory:
/// the brief does not list them, and a note one of them names is logged as
/// pointed to, so the report does not credit the brief for it.
#[test]
fn the_brief_skips_loaded_files_and_marks_notes_they_name() {
    let e = env(None);
    let cwd = e.fx.base.join("proj-a/notes");
    let arch = std::fs::canonicalize(cwd.join("sub/arch.md")).unwrap();
    write(
        &cwd.join("CLAUDE.md"),
        &format!(
            "# Rules\n\nRead {} before changing storage.\n",
            arch.display()
        ),
    );
    let start =
        serde_json::json!({"session_id":"sess-0003","cwd":cwd,"source":"startup"}).to_string();
    let v = e.hook("session-start", &start);
    let ctx = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(!ctx.contains("CLAUDE.md"), "{ctx}");
    let log = query_log(&e);
    let hits = log[0]["hits"].as_array().unwrap();
    let known: Vec<&str> = hits
        .iter()
        .filter(|h| h["known"] == true)
        .map(|h| h["path"].as_str().unwrap())
        .collect();
    assert_eq!(known.len(), 1, "{hits:?}");
    assert!(known[0].ends_with("sub/arch.md"), "{known:?}");
}

#[test]
fn prompt_is_searched_in_shadow_and_a_later_use_is_reported() {
    let e = env(None);
    let cwd = e.fx.base.join("proj-b");
    let session = "sess-prompt";
    let prompt =
        |text: &str| serde_json::json!({"session_id":session,"cwd":cwd,"prompt":text}).to_string();
    // Nothing for the agent, whatever the prompt.
    let topic = "How should we tune lambda cold start with provisioned concurrency?";
    assert_eq!(e.hook("prompt", &prompt(topic)), serde_json::json!({}));
    assert_eq!(
        e.hook("prompt", &prompt("yes continue")),
        serde_json::json!({})
    );
    assert_eq!(e.hook("prompt", &prompt("/clear")), serde_json::json!({}));
    assert_eq!(e.log(), "");

    let log = query_log(&e);
    assert_eq!(log.len(), 3, "{log:?}");
    let searched = &log[0];
    assert_eq!(searched["event"], "prompt");
    assert_eq!(searched["project"], "proj-b");
    assert!(searched.get("prompt").is_none(), "the prompt is not kept");
    assert_eq!(searched["chars"], topic.chars().count());
    assert_eq!(searched["would_add"], true, "{searched}");
    let plan = searched["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| {
            h["path"]
                .as_str()
                .unwrap()
                .ends_with("proj-a/notes/plan.md")
        })
        .unwrap_or_else(|| panic!("{searched}"));
    assert_eq!(plan["project"], "proj-a");
    assert_eq!(plan["add"], true);
    assert_eq!(log[1]["skipped"], "short");
    assert_eq!(log[2]["skipped"], "command");

    // The agent finds the plan on its own.
    let t = e.fx.base.join("transcript.jsonl");
    let lines = [
        serde_json::json!({"type":"user","message":{"role":"user","content":topic},
            "timestamp":"2026-10-28T16:45:30.000Z"})
        .to_string(),
        serde_json::json!({"type":"assistant","timestamp":"2999-01-01T00:00:00.000Z",
            "message":{"role":"assistant","content":[
            {"type":"tool_use","id":"t1","name":"Read","input":{"file_path":plan["file"]}}
        ]}})
        .to_string(),
    ];
    write(&t, &(lines.join("\n") + "\n"));
    e.hook(
        "stop",
        &serde_json::json!({"session_id":session,"cwd":cwd,"transcript_path":t,
            "last_assistant_message":"done"})
        .to_string(),
    );
    let used: Vec<_> = query_log(&e)
        .into_iter()
        .filter(|l| l["event"] == "use")
        .collect();
    assert_eq!(used.len(), 1, "{used:?}");
    assert_eq!(used[0]["from"], "prompt");
    assert_eq!(used[0]["id"], plan["id"]);

    let out = e.kvault().args(["report"]).assert().success();
    let text = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(
        text.contains("prompts   3 seen, 1 searched in shadow (skipped: 1 commands, 1 short"),
        "{text}"
    );
    assert!(
        text.contains(
            "1 would have added a note (100% of searched; 1 with one from another project)"
        ),
        "{text}"
    );
    assert!(
        text.contains("1 of those notes the session used anyway (1 from another project)"),
        "{text}"
    );
}

#[test]
fn a_prompt_with_typos_is_scored_as_corrected() {
    let e = env(None);
    let prompt = serde_json::json!({"session_id":"sess-typo","cwd":e.fx.base.join("proj-b"),
        "prompt":"How should we tune lambda cold strat with provisoned concurency?"})
    .to_string();
    assert_eq!(e.hook("prompt", &prompt), serde_json::json!({}));
    let log = query_log(&e);
    let searched = &log[0];
    assert_eq!(searched["would_add"], true, "{searched}");
    let plan = searched["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| {
            h["path"]
                .as_str()
                .unwrap()
                .ends_with("proj-a/notes/plan.md")
        })
        .unwrap_or_else(|| panic!("{searched}"));
    assert_eq!(plan["add"], true, "{plan}");
}

#[test]
fn prompt_search_can_be_turned_off() {
    let mut fx = fixture();
    fx.config.prompt_search.mode = kvault::config::PromptSearchMode::Off;
    let config = fx.base.join("config.toml");
    std::fs::write(&config, fx.config.to_toml().unwrap()).unwrap();
    let log = fx.base.join("hooks.log");
    let e = Env { fx, config, log };
    let input = serde_json::json!({"session_id":"s","cwd":e.fx.base.join("proj-a"),
        "prompt":"tune lambda cold start provisioned concurrency"})
    .to_string();
    assert_eq!(e.hook("prompt", &input), serde_json::json!({}));
    assert!(query_log(&e).is_empty());
}
