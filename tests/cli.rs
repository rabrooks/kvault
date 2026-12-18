//! End-to-end CLI smoke tests for the M0 skeleton.

#![allow(clippy::unwrap_used)]

use assert_cmd::Command;
use predicates::prelude::*;

fn kvault() -> Command {
    let mut cmd = Command::cargo_bin("kvault").unwrap();
    // Never touch the developer's real config or index.
    cmd.env("KVAULT_CONFIG", "/nonexistent/kvault-config.toml");
    cmd.env("KVAULT_DB", "/nonexistent/kvault-index.db");
    // Nor the session notes and logs under their home directory.
    cmd.env("HOME", "/nonexistent/home");
    // Nor crates.io, nor an installed plugin's manifest.
    cmd.env("KVAULT_NO_UPDATE_CHECK", "1");
    cmd.env_remove("CLAUDE_PLUGIN_ROOT");
    for var in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"] {
        cmd.env_remove(var);
    }
    cmd
}

#[test]
fn help_lists_the_v0_surface() {
    let out = kvault().arg("--help").assert().success();
    let text = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    for sub in [
        "init", "index", "search", "recall", "get", "brief", "add", "list", "links", "status",
        "bench", "hook",
    ] {
        assert!(text.contains(sub), "missing subcommand {sub} in help");
    }
}

#[test]
fn status_runs_with_defaults() {
    kvault()
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::contains("roots:   0 configured"))
        .stdout(predicate::str::contains("not built"));
}

#[test]
fn status_reads_config_and_expands_roots() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("p1/notes")).unwrap();
    std::fs::create_dir_all(tmp.path().join("p2/notes")).unwrap();
    let cfg = tmp.path().join("config.toml");
    std::fs::write(
        &cfg,
        format!(
            "[[roots]]\npath = \"{}/*/notes\"\nkind = \"notes\"\nproject_from = \"parent\"\n",
            tmp.path().display()
        ),
    )
    .unwrap();
    kvault()
        .env("KVAULT_CONFIG", &cfg)
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::contains("1 configured, 2 present"))
        .stdout(predicate::str::contains("p1"))
        .stdout(predicate::str::contains("p2"));
}

#[test]
fn status_opens_db_when_present() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("index.db");
    kvault::store::Store::open(&db).unwrap();
    kvault()
        .env("KVAULT_DB", &db)
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::contains("0 roots, 0 docs, 0 chunks"));
}

#[test]
fn unimplemented_commands_exit_3_with_milestone() {
    kvault()
        .args(["links", "anything"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("M5"));
}

#[test]
fn hooks_exit_zero_even_when_nothing_is_configured() {
    let tmp = tempfile::tempdir().unwrap();
    for event in ["session-start", "stop", "pre-compact"] {
        kvault()
            .env("KVAULT_DB", tmp.path().join("index.db"))
            .env("KVAULT_LOG", tmp.path().join("hooks.log"))
            .args(["hook", event])
            .write_stdin("{}")
            .assert()
            .success()
            .stdout(predicate::str::starts_with("{"));
    }
    // Nothing configured is not an error worth a log line.
    assert!(!tmp.path().join("hooks.log").exists());
}

#[test]
fn bad_config_is_a_clear_error() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = tmp.path().join("config.toml");
    std::fs::write(&cfg, "[brief]\nbudgett = 1\n").unwrap();
    kvault()
        .env("KVAULT_CONFIG", &cfg)
        .arg("status")
        .assert()
        .failure()
        .stderr(predicate::str::contains("config file"))
        .stderr(predicate::str::contains("budgett"));
}

/// A home directory for `init`: config, index and logs all land inside it.
fn at_home(home: &std::path::Path) -> Command {
    let mut cmd = Command::cargo_bin("kvault").unwrap();
    cmd.env("HOME", home);
    cmd.env("KVAULT_NO_UPDATE_CHECK", "1");
    cmd.env_remove("CLAUDE_PLUGIN_ROOT");
    for var in [
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "KVAULT_CONFIG",
        "KVAULT_DB",
        "KVAULT_LOG",
        "KVAULT_QUERY_LOG",
    ] {
        cmd.env_remove(var);
    }
    cmd
}

fn note(path: &std::path::Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[test]
fn init_with_no_notes_anywhere_says_how_to_add_them() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    at_home(home)
        .arg("init")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "add    ~/.claude/projects/*/memory      (nothing there yet)",
        ))
        .stdout(predicate::str::contains("skip   ~/Projects/*/notes"))
        .stdout(predicate::str::contains("kvault root add <dir>"));
    let config = std::fs::read_to_string(home.join(".config/kvault/config.toml")).unwrap();
    assert_eq!(config.matches("[[roots]]").count(), 1, "{config}");
    // A second init does not clobber the config.
    at_home(home)
        .arg("init")
        .assert()
        .failure()
        .stderr(predicate::str::contains("kvault root add"));
}

#[test]
fn init_takes_notes_paths_and_root_add_appends_more() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    note(
        &home.join("code/app/notes/deploy.md"),
        "# Deploy\n\nThe app deploys through the blue green pipeline.\n",
    );
    note(
        &home.join("code/site/notes/dns.md"),
        "# DNS\n\nThe site zone lives in the shared account.\n",
    );
    note(
        &home.join("work/handbook/oncall.md"),
        "# On call\n\nThe pager rotates weekly between the engineers.\n",
    );
    at_home(home)
        .args(["init", "--notes"])
        .arg(home.join("code/*/notes"))
        .assert()
        .success()
        .stdout(predicate::str::contains("add    ~/code/*/notes"))
        .stdout(predicate::str::contains("(2 dirs: app, site)"))
        .stdout(predicate::str::contains("2 files"))
        .stdout(predicate::str::contains("kvault root add <dir>").not());
    at_home(home)
        .args([
            "search",
            "pipeline",
            "--project",
            "app",
            "--format",
            "paths",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("app/notes/deploy.md"));

    at_home(home)
        .args(["root", "add"])
        .arg(home.join("work/handbook"))
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "added  ~/work/handbook (notes, project from dir; 1 dir: handbook)",
        ))
        .stdout(predicate::str::contains("3 files"));
    at_home(home)
        .args([
            "search",
            "pager",
            "--project",
            "handbook",
            "--format",
            "paths",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("handbook/handbook/oncall.md"));
    let config = std::fs::read_to_string(home.join(".config/kvault/config.toml")).unwrap();
    assert!(
        config.ends_with(
            "\n[[roots]]\npath = \"~/work/handbook\"\nkind = \"notes\"\nproject_from = \"dir\"\n"
        ),
        "{config}"
    );

    // Already there; and a directory that does not exist yet is accepted.
    at_home(home)
        .args(["root", "add"])
        .arg(home.join("work/handbook/"))
        .assert()
        .failure()
        .stderr(predicate::str::contains("already a configured root"));
    at_home(home)
        .args([
            "root",
            "add",
            "--kind",
            "reference",
            "--project-from",
            "none",
            "--weight",
            "0.8",
        ])
        .arg(home.join("later"))
        .assert()
        .success()
        .stdout(predicate::str::contains("nothing matches yet"));
    let config = std::fs::read_to_string(home.join(".config/kvault/config.toml")).unwrap();
    assert!(
        config.contains("kind = \"reference\"\nweight = 0.8\nproject_from = \"none\""),
        "{config}"
    );
}

#[test]
fn root_add_needs_a_config() {
    let tmp = tempfile::tempdir().unwrap();
    at_home(tmp.path())
        .args(["root", "add", "/somewhere"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("kvault init"));
}

#[test]
fn plugin_manifest_version_matches_the_crate() {
    // The hooks compare the two: a release that bumps one must bump both.
    // Between releases the crate carries a pre-release version (`0.5.1-dev`)
    // while the plugin stays at the last release, because the marketplace
    // serves the plugin from the default branch: a plugin newer than the
    // released binary would tell every user to upgrade to a release that
    // does not exist yet.
    use kvault::update::Version;
    let text = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".claude-plugin/plugin.json"),
    )
    .unwrap();
    let manifest: serde_json::Value = serde_json::from_str(&text).unwrap();
    let plugin_text = manifest["version"].as_str().unwrap();
    let crate_text = env!("CARGO_PKG_VERSION");
    let plugin = Version::parse(plugin_text).unwrap();
    let krate = Version::parse(crate_text).unwrap();
    if krate.is_prerelease() {
        assert!(
            !plugin.is_prerelease(),
            "plugin {plugin} should be the last release"
        );
        assert!(
            plugin < krate,
            "plugin {plugin} is not older than crate {krate}"
        );
    } else {
        assert_eq!(plugin_text, crate_text);
    }
}

#[test]
fn update_check_reports_a_newer_release_and_status_shows_it() {
    let tmp = tempfile::tempdir().unwrap();
    let index = tmp.path().join("index-file");
    std::fs::write(
        &index,
        r#"{"name":"kvault","vers":"99.0.0","yanked":false}
{"name":"kvault","vers":"100.0.0","yanked":true}"#,
    )
    .unwrap();
    let log = tmp.path().join("hooks.log");
    let url = format!("file://{}", index.display());
    kvault()
        .env("KVAULT_LOG", &log)
        .env("KVAULT_UPDATE_URL", &url)
        .arg("update-check")
        .assert()
        .success()
        .stdout(predicate::str::contains("kvault 99.0.0 is available"));
    kvault()
        .env("KVAULT_LOG", &log)
        .env_remove("KVAULT_NO_UPDATE_CHECK")
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "99.0.0 is available: cargo install kvault",
        ));
    kvault()
        .env("KVAULT_LOG", &log)
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::contains("(release check off)"));
}

#[test]
fn update_check_fails_cleanly_when_the_fetch_fails() {
    let tmp = tempfile::tempdir().unwrap();
    kvault()
        .env("KVAULT_LOG", tmp.path().join("hooks.log"))
        .env(
            "KVAULT_UPDATE_URL",
            format!("file://{}/missing", tmp.path().display()),
        )
        .arg("update-check")
        .assert()
        .failure()
        .stderr(predicate::str::contains("update check"));
}

#[test]
fn setup_pi_ignores_an_empty_agent_dir_and_expands_a_tilde() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    for (value, expected) in [
        ("", home.path().join(".pi/agent/extensions/kvault.ts")),
        (
            "~/pi-work",
            home.path().join("pi-work/extensions/kvault.ts"),
        ),
    ] {
        kvault()
            .current_dir(cwd.path())
            .env("HOME", home.path())
            .env("PI_CODING_AGENT_DIR", value)
            .args(["setup", "pi"])
            .assert()
            .success();
        assert!(expected.is_file(), "{value:?}: no {}", expected.display());
    }
    assert_eq!(
        std::fs::read_dir(cwd.path()).unwrap().count(),
        0,
        "nothing written relative to the working directory"
    );
}

#[test]
fn index_names_notes_whose_frontmatter_does_not_parse_and_hooks_stay_quiet() {
    let tmp = tempfile::tempdir().unwrap();
    let notes = tmp.path().join("p/notes");
    note(&notes.join("good.md"), "---\ntitle: Good\n---\nbody\n");
    let bad = notes.join("bad.md");
    note(
        &bad,
        "---\ntitle: Bad\ndescription: Step 2): next\n---\nbody\n",
    );
    let cfg = tmp.path().join("config.toml");
    std::fs::write(
        &cfg,
        format!(
            "[[roots]]\npath = \"{}\"\nkind = \"notes\"\n",
            notes.display()
        ),
    )
    .unwrap();
    let db = tmp.path().join("index.db");
    let log = tmp.path().join("hooks.log");
    let run = |args: &[&str]| {
        kvault()
            .env("KVAULT_CONFIG", &cfg)
            .env("KVAULT_DB", &db)
            .env("KVAULT_LOG", &log)
            .args(args)
            .write_stdin("{}")
            .assert()
            .success()
    };

    let quiet = run(&["index", "--quiet"]);
    assert!(quiet.get_output().stdout.is_empty());
    assert!(quiet.get_output().stderr.is_empty());

    // Reported again although nothing changed since the quiet run.
    let out = run(&["index"]);
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(stdout.contains("2 unchanged"), "{stdout}");
    assert!(
        stdout.contains("1 note with frontmatter that does not parse"),
        "{stdout}"
    );
    assert!(
        stderr.contains(&format!(
            "warning: {}: frontmatter does not parse",
            bad.display()
        )),
        "{stderr}"
    );
    assert!(stderr.contains("at line 3 column"), "{stderr}");
    assert!(
        stderr.contains("hint: put the value on that line in double quotes"),
        "{stderr}"
    );
    assert!(!stderr.contains("good.md"), "{stderr}");

    run(&["status"]).stdout(predicate::str::contains(
        "1 note with frontmatter that does not parse; `kvault index` lists it",
    ));

    let hook = run(&["hook", "session-start"]);
    let stdout = String::from_utf8_lossy(&hook.get_output().stdout).into_owned();
    assert!(!stdout.contains("frontmatter"), "{stdout}");
    assert!(hook.get_output().stderr.is_empty());
    assert!(!log.exists(), "a frontmatter problem is not a hook error");

    std::fs::write(
        &bad,
        "---\ntitle: Bad\ndescription: \"Step 2): next\"\n---\nbody\n",
    )
    .unwrap();
    let out = run(&["index"]);
    assert!(out.get_output().stderr.is_empty());
    run(&["status"]).stdout(predicate::str::contains("frontmatter").not());
}
