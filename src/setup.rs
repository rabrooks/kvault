//! `kvault setup <harness>`: install kvault's adapter and skill into a coding
//! agent other than Claude Code, which gets them from its plugin instead.
//!
//! Both files are built into the binary, so what `setup` writes always
//! matches the binary that wrote it; running `setup` again after an upgrade
//! brings them up to date. Each written file carries [`MARKER`], and `setup`
//! replaces or removes only files that carry it, unless forced.
//!
//! The skill goes to `~/.agents/skills/kvault`, which pi and opencode both
//! read, so one copy serves every harness `setup` knows. It is not written
//! to `~/.claude/skills`: Claude Code already has the skill from the plugin,
//! and opencode, which reads both directories, would load it twice.

use std::path::{Path, PathBuf};

use crate::cli::Harness;
use crate::error::{Error, Result};
use crate::update;

/// Text every file `setup` writes contains.
pub const MARKER: &str = "kvault-managed";

/// Replaced by the binary's version in the files `setup` writes.
const VERSION_SLOT: &str = "__KVAULT_VERSION__";

const PI_EXTENSION: &str = include_str!("../integrations/pi/kvault.ts");
const OPENCODE_PLUGIN: &str = include_str!("../integrations/opencode/kvault.ts");
const SKILL: &str = include_str!("../skills/kvault/SKILL.md");

/// What `setup` writes for a harness, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Install {
    pub files: Vec<(PathBuf, String)>,
}

/// What a `setup` run did, one line per file.
#[derive(Debug, Default)]
pub struct Outcome {
    pub lines: Vec<String>,
}

/// The files `setup` installs for `harness` under `home`.
///
/// # Errors
/// Returns an error for Claude Code, whose integration is the plugin.
pub fn plan(harness: Harness, home: &Path) -> Result<Install> {
    let version = update::current();
    let skill = (
        home.join(".agents/skills/kvault/SKILL.md"),
        mark_skill(SKILL, version),
    );
    match harness {
        Harness::Claude => Err(Error::Other(anyhow::anyhow!(
            "Claude Code gets kvault from its plugin: /plugin marketplace add rabrooks/kvault, \
             then /plugin install kvault@kvault"
        ))),
        Harness::Pi => {
            let agent_dir = std::env::var_os("PI_CODING_AGENT_DIR")
                .map_or_else(|| home.join(".pi/agent"), PathBuf::from);
            Ok(Install {
                files: vec![
                    (
                        agent_dir.join("extensions/kvault.ts"),
                        PI_EXTENSION.replace(VERSION_SLOT, version),
                    ),
                    skill,
                ],
            })
        }
        Harness::Opencode => Ok(Install {
            files: vec![
                (
                    opencode_config_dir(home).join("plugins/kvault.ts"),
                    OPENCODE_PLUGIN.replace(VERSION_SLOT, version),
                ),
                skill,
            ],
        }),
    }
}

/// opencode's global config directory: `OPENCODE_CONFIG_DIR`, else
/// `$XDG_CONFIG_HOME/opencode`, else `~/.config/opencode`, on every platform.
fn opencode_config_dir(home: &Path) -> PathBuf {
    let env = |var| std::env::var_os(var).filter(|v| !v.is_empty());
    env("OPENCODE_CONFIG_DIR").map_or_else(
        || {
            env("XDG_CONFIG_HOME")
                .map_or_else(|| home.join(".config"), PathBuf::from)
                .join("opencode")
        },
        PathBuf::from,
    )
}

/// The skill with a `metadata` entry naming who wrote it and from which
/// version. Agent Skills frontmatter allows a `metadata` map, and both
/// harnesses ignore keys they do not know.
fn mark_skill(skill: &str, version: &str) -> String {
    let Some(body) = skill.strip_prefix("---\n") else {
        return skill.to_owned();
    };
    format!("---\nmetadata:\n  {MARKER}: \"{version}\"\n{body}")
}

/// Write every file of `install`.
///
/// # Errors
/// Returns an error, before writing anything, if a file exists that `setup`
/// did not write and `force` is off; or if a file cannot be written.
pub fn install(install: &Install, force: bool) -> Result<Outcome> {
    for (path, _) in &install.files {
        refuse_foreign(path, force)?;
    }
    let mut out = Outcome::default();
    for (path, text) in &install.files {
        let verb = match std::fs::read_to_string(path) {
            Ok(old) if old == *text => "unchanged",
            Ok(_) => "updated",
            Err(_) => "wrote",
        };
        if verb != "unchanged" {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(path, text)?;
        }
        out.lines.push(format!("{verb} {}", path.display()));
    }
    Ok(out)
}

/// Remove every file of `install`, and the skill's directory when that
/// leaves it empty.
///
/// # Errors
/// Returns an error, before removing anything, if a file exists that `setup`
/// did not write and `force` is off; or if a file cannot be removed.
pub fn uninstall(install: &Install, force: bool) -> Result<Outcome> {
    for (path, _) in &install.files {
        refuse_foreign(path, force)?;
    }
    let mut out = Outcome::default();
    for (path, _) in &install.files {
        if !path.exists() {
            continue;
        }
        std::fs::remove_file(path)?;
        out.lines.push(format!("removed {}", path.display()));
        if path.file_name().is_some_and(|n| n == "SKILL.md")
            && let Some(dir) = path.parent()
        {
            // Fails, as it should, when the directory holds anything else.
            let _ = std::fs::remove_dir(dir);
        }
    }
    Ok(out)
}

fn refuse_foreign(path: &Path, force: bool) -> Result<()> {
    match std::fs::read_to_string(path) {
        Ok(text) if !force && !text.contains(MARKER) => Err(Error::Other(anyhow::anyhow!(
            "{} exists and was not written by kvault setup; move it aside or pass --force",
            path.display()
        ))),
        _ => Ok(()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn written_files_carry_the_marker_and_version() {
        let home = tempfile::tempdir().unwrap();
        for harness in [Harness::Pi, Harness::Opencode] {
            let plan = plan(harness, home.path()).unwrap();
            for (path, text) in &plan.files {
                assert!(text.contains(MARKER), "{}", path.display());
                assert!(text.contains(update::current()), "{}", path.display());
                assert!(!text.contains(VERSION_SLOT), "{}", path.display());
            }
        }
    }

    #[test]
    fn skill_frontmatter_stays_valid() {
        let skill = mark_skill(SKILL, "9.9.9");
        let front = skill
            .strip_prefix("---\n")
            .and_then(|s| s.split_once("\n---\n"))
            .unwrap()
            .0;
        let v: serde_norway::Value = serde_norway::from_str(front).unwrap();
        assert_eq!(v["name"].as_str(), Some("kvault"));
        assert_eq!(v["metadata"][MARKER].as_str(), Some("9.9.9"));
    }

    #[test]
    fn install_twice_then_uninstall() {
        let home = tempfile::tempdir().unwrap();
        let plan = plan(Harness::Pi, home.path()).unwrap();
        let first = install(&plan, false).unwrap();
        assert!(first.lines.iter().all(|l| l.starts_with("wrote ")));
        let again = install(&plan, false).unwrap();
        assert!(again.lines.iter().all(|l| l.starts_with("unchanged ")));
        uninstall(&plan, false).unwrap();
        for (path, _) in &plan.files {
            assert!(!path.exists());
        }
        assert!(!home.path().join(".agents/skills/kvault").exists());
    }

    #[test]
    fn a_file_setup_did_not_write_is_left_alone_unless_forced() {
        let home = tempfile::tempdir().unwrap();
        let plan = plan(Harness::Pi, home.path()).unwrap();
        let (skill, _) = &plan.files[1];
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(skill, "---\nname: kvault\n---\nmine").unwrap();
        assert!(install(&plan, false).is_err());
        assert!(!plan.files[0].0.exists(), "nothing written after a refusal");
        assert!(uninstall(&plan, false).is_err());
        assert_eq!(
            std::fs::read_to_string(skill).unwrap(),
            "---\nname: kvault\n---\nmine"
        );
        install(&plan, true).unwrap();
        assert!(std::fs::read_to_string(skill).unwrap().contains(MARKER));
    }

    #[test]
    fn claude_is_pointed_at_the_plugin() {
        let err = plan(Harness::Claude, Path::new("/h"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("/plugin install"), "{err}");
    }
}
