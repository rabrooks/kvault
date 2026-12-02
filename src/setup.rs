//! `kvault setup <harness>`: install kvault's adapter and skill into a coding
//! agent other than Claude Code, which gets them from its plugin instead.
//!
//! Both files are built into the binary, so what `setup` writes always
//! matches the binary that wrote it; running `setup` again after an upgrade
//! brings them up to date. Each written file carries [`MARKER`], and `setup`
//! replaces or removes only files that carry it, unless forced.
//!
//! The skill goes to `~/.agents/skills/kvault`, which pi and opencode both
//! read, so one copy serves every harness `setup` knows, and uninstalling one
//! harness leaves it for the others. It is not written to `~/.claude/skills`:
//! Claude Code already has the skill from the plugin, and opencode, which
//! reads both directories, would load it twice.

use std::path::{Path, PathBuf};

use crate::cli::Harness;
use crate::config::expand_tilde;
use crate::error::{Error, Result};
use crate::update;

/// Text every file `setup` writes contains.
pub const MARKER: &str = "kvault-managed";

/// Replaced by the binary's version in the files `setup` writes.
const VERSION_SLOT: &str = "__KVAULT_VERSION__";

const PI_EXTENSION: &str = include_str!("../integrations/pi/kvault.ts");
const OPENCODE_PLUGIN: &str = include_str!("../integrations/opencode/kvault.ts");
const SKILL: &str = include_str!("../skills/kvault/SKILL.md");

/// Harnesses `setup` installs into.
const HARNESSES: [Harness; 2] = [Harness::Pi, Harness::Opencode];

/// Where each harness keeps what `setup` writes. Worked out from the
/// environment once by [`Dirs::from_env`], so the rest of this module, and
/// its tests, never read the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dirs {
    /// pi's agent directory: `PI_CODING_AGENT_DIR`, else `~/.pi/agent`.
    pub pi_agent: PathBuf,
    /// opencode's global config directory: `OPENCODE_CONFIG_DIR`, else
    /// `$XDG_CONFIG_HOME/opencode`, else `~/.config/opencode`, on every
    /// platform.
    pub opencode_config: PathBuf,
    /// The shared Agent Skills directory, `~/.agents/skills`.
    pub skills: PathBuf,
}

impl Dirs {
    /// The directories for a user whose home is `home`. An environment
    /// variable that is set but empty counts as unset, and a leading `~` in
    /// one is expanded, as a shell would have done for a typed path.
    #[must_use]
    pub fn from_env(home: &Path) -> Self {
        let env = |var| {
            std::env::var_os(var)
                .filter(|v| !v.is_empty())
                .map(|v| expand_tilde(&v.to_string_lossy()))
        };
        Self {
            pi_agent: env("PI_CODING_AGENT_DIR").unwrap_or_else(|| home.join(".pi/agent")),
            opencode_config: env("OPENCODE_CONFIG_DIR").unwrap_or_else(|| {
                env("XDG_CONFIG_HOME")
                    .unwrap_or_else(|| home.join(".config"))
                    .join("opencode")
            }),
            skills: home.join(".agents/skills"),
        }
    }

    /// Every directory under `root`, for tests and for callers that keep
    /// everything in one place.
    #[must_use]
    pub fn under(root: &Path) -> Self {
        Self {
            pi_agent: root.join(".pi/agent"),
            opencode_config: root.join(".config/opencode"),
            skills: root.join(".agents/skills"),
        }
    }
}

/// One file `setup` writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub path: PathBuf,
    pub text: String,
}

/// What `setup` writes for a harness: its adapter and the shared skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Install {
    pub adapter: File,
    pub skill: File,
}

impl Install {
    fn files(&self) -> [&File; 2] {
        [&self.adapter, &self.skill]
    }
}

/// What a `setup` run did, one line per file.
#[derive(Debug, Default)]
pub struct Outcome {
    pub lines: Vec<String>,
}

/// The files `setup` installs for `harness`.
///
/// # Errors
/// Returns an error for Claude Code, whose integration is the plugin.
pub fn plan(harness: Harness, dirs: &Dirs) -> Result<Install> {
    let version = update::current();
    let (path, source) = match harness {
        Harness::Claude => {
            return Err(Error::Other(anyhow::anyhow!(
                "Claude Code gets kvault from its plugin: /plugin marketplace add rabrooks/kvault, \
                 then /plugin install kvault@kvault"
            )));
        }
        Harness::Pi => (dirs.pi_agent.join("extensions/kvault.ts"), PI_EXTENSION),
        Harness::Opencode => (
            dirs.opencode_config.join("plugins/kvault.ts"),
            OPENCODE_PLUGIN,
        ),
    };
    Ok(Install {
        adapter: File {
            path,
            text: source.replace(VERSION_SLOT, version),
        },
        skill: File {
            path: dirs.skills.join("kvault/SKILL.md"),
            text: mark_skill(SKILL, version),
        },
    })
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

/// Write the adapter and the skill.
///
/// # Errors
/// Returns an error, before writing anything, if a file exists that `setup`
/// did not write and `force` is off; or if a file cannot be written.
pub fn install(install: &Install, force: bool) -> Result<Outcome> {
    for f in install.files() {
        refuse_foreign(&f.path, force)?;
    }
    let mut out = Outcome::default();
    for f in install.files() {
        let old = std::fs::read(&f.path).ok();
        let needs_write = old.as_deref() != Some(f.text.as_bytes());
        if needs_write {
            if let Some(dir) = f.path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&f.path, &f.text)?;
        }
        let verb = match (needs_write, old.is_some()) {
            (false, _) => "unchanged",
            (true, true) => "updated",
            (true, false) => "wrote",
        };
        out.lines.push(format!("{verb} {}", f.path.display()));
    }
    Ok(out)
}

/// Remove `harness`'s adapter, and the shared skill unless another
/// harness's adapter written by `setup` is still installed.
///
/// # Errors
/// Returns an error for Claude Code; or, before removing anything, if a file
/// exists that `setup` did not write and `force` is off; or if a file cannot
/// be removed.
pub fn uninstall(harness: Harness, dirs: &Dirs, force: bool) -> Result<Outcome> {
    let install = plan(harness, dirs)?;
    for f in install.files() {
        refuse_foreign(&f.path, force)?;
    }
    let mut out = Outcome::default();
    if install.adapter.path.exists() {
        std::fs::remove_file(&install.adapter.path)?;
        out.lines
            .push(format!("removed {}", install.adapter.path.display()));
    }
    let skill = &install.skill.path;
    if !skill.exists() {
        return Ok(out);
    }
    let users: Vec<&str> = HARNESSES
        .into_iter()
        .filter(|&h| h != harness)
        .filter(|&h| plan(h, dirs).is_ok_and(|p| is_ours(&p.adapter.path)))
        .map(Harness::as_str)
        .collect();
    if users.is_empty() {
        std::fs::remove_file(skill)?;
        out.lines.push(format!("removed {}", skill.display()));
        if let Some(dir) = skill.parent() {
            // Fails, as it should, when the directory holds anything else.
            let _ = std::fs::remove_dir(dir);
        }
    } else {
        out.lines.push(format!(
            "kept {} (still used by {})",
            skill.display(),
            users.join(", ")
        ));
    }
    Ok(out)
}

/// Whether `path` is a file `setup` wrote.
fn is_ours(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|t| t.contains(MARKER))
}

/// Refuse a file that exists and is not one `setup` wrote. A file that
/// exists but cannot be read as text cannot be shown to be ours either.
fn refuse_foreign(path: &Path, force: bool) -> Result<()> {
    if force {
        return Ok(());
    }
    match std::fs::read_to_string(path) {
        Ok(text) if text.contains(MARKER) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(Error::Other(anyhow::anyhow!(
            "{} exists and was not written by kvault setup; move it aside or pass --force",
            path.display()
        ))),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn written_files_carry_the_marker_and_version() {
        let home = tempfile::tempdir().unwrap();
        for harness in HARNESSES {
            let plan = plan(harness, &Dirs::under(home.path())).unwrap();
            for f in plan.files() {
                assert!(f.text.contains(MARKER), "{}", f.path.display());
                assert!(f.text.contains(update::current()), "{}", f.path.display());
                assert!(!f.text.contains(VERSION_SLOT), "{}", f.path.display());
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
        let dirs = Dirs::under(home.path());
        let plan = plan(Harness::Pi, &dirs).unwrap();
        let first = install(&plan, false).unwrap();
        assert!(first.lines.iter().all(|l| l.starts_with("wrote ")));
        let again = install(&plan, false).unwrap();
        assert!(again.lines.iter().all(|l| l.starts_with("unchanged ")));
        uninstall(Harness::Pi, &dirs, false).unwrap();
        for f in plan.files() {
            assert!(!f.path.exists());
        }
        assert!(!dirs.skills.join("kvault").exists());
    }

    #[test]
    fn the_skill_stays_while_another_harness_uses_it() {
        let home = tempfile::tempdir().unwrap();
        let dirs = Dirs::under(home.path());
        let pi = plan(Harness::Pi, &dirs).unwrap();
        let opencode = plan(Harness::Opencode, &dirs).unwrap();
        install(&pi, false).unwrap();
        install(&opencode, false).unwrap();

        let out = uninstall(Harness::Pi, &dirs, false).unwrap();
        assert!(!pi.adapter.path.exists());
        assert!(pi.skill.path.exists(), "opencode still uses it");
        assert!(
            out.lines
                .iter()
                .any(|l| l.contains("still used by opencode")),
            "{:?}",
            out.lines
        );

        uninstall(Harness::Opencode, &dirs, false).unwrap();
        assert!(!opencode.adapter.path.exists());
        assert!(!opencode.skill.path.exists(), "the last user removes it");
    }

    #[test]
    fn a_file_setup_did_not_write_is_left_alone_unless_forced() {
        let home = tempfile::tempdir().unwrap();
        let dirs = Dirs::under(home.path());
        let plan = plan(Harness::Pi, &dirs).unwrap();
        let skill = &plan.skill.path;
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(skill, "---\nname: kvault\n---\nmine").unwrap();
        assert!(install(&plan, false).is_err());
        assert!(
            !plan.adapter.path.exists(),
            "nothing written after a refusal"
        );
        assert!(uninstall(Harness::Pi, &dirs, false).is_err());
        assert_eq!(
            std::fs::read_to_string(skill).unwrap(),
            "---\nname: kvault\n---\nmine"
        );
        install(&plan, true).unwrap();
        assert!(std::fs::read_to_string(skill).unwrap().contains(MARKER));
    }

    #[test]
    fn a_file_that_is_not_text_is_not_taken_for_ours() {
        let home = tempfile::tempdir().unwrap();
        let dirs = Dirs::under(home.path());
        let plan = plan(Harness::Pi, &dirs).unwrap();
        let skill = &plan.skill.path;
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        // Latin-1 "café": not UTF-8, so it cannot be read as text.
        std::fs::write(skill, b"caf\xe9").unwrap();
        assert!(install(&plan, false).is_err());
        assert!(uninstall(Harness::Pi, &dirs, false).is_err());
        assert_eq!(std::fs::read(skill).unwrap(), b"caf\xe9");
    }

    #[test]
    fn claude_is_pointed_at_the_plugin() {
        let err = plan(Harness::Claude, &Dirs::under(Path::new("/h")))
            .unwrap_err()
            .to_string();
        assert!(err.contains("/plugin install"), "{err}");
    }
}
