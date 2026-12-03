//! What a harness puts in front of the model before it does anything: the
//! instruction files of the working directory and its ancestors, the user's
//! global one and, in Claude Code, the project's memory index.
//!
//! The brief leaves these files out, since the model already has them, and
//! the query log does not credit the brief for a note one of them names: the
//! agent would have found that note without the brief.

use std::path::{Path, PathBuf};

use crate::cli::Harness;
use crate::roots::path_slug;

/// A relative name shorter than this is too likely to match by accident.
const MIN_RELATIVE_LEN: usize = 12;

/// The files a harness loads at session start, with their text.
#[derive(Debug, Clone, Default)]
pub struct Loaded {
    /// Canonical path and text of each file.
    files: Vec<(PathBuf, String)>,
    /// Directories a relative path in those files may be relative to: the
    /// working directory and each loaded file's own directory. A memory
    /// index also speaks relative to the project directory it belongs to.
    bases: Vec<PathBuf>,
}

impl Loaded {
    /// What `harness` loads for a session started in `cwd`.
    ///
    /// Per directory, from `cwd` up to the root: Claude Code reads
    /// `CLAUDE.md`, `CLAUDE.local.md` and `.claude/CLAUDE.md`; pi and
    /// opencode read `AGENTS.md`, or `CLAUDE.md` when there is none. Then the
    /// global file: `~/.claude/CLAUDE.md`, `~/.pi/agent/AGENTS.md`, or
    /// `~/.config/opencode/AGENTS.md`. Claude Code also loads the `MEMORY.md`
    /// of the nearest directory that has a memory dir.
    #[must_use]
    pub fn for_session(cwd: &Path, harness: Harness) -> Self {
        let home = directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf());
        let claude_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".claude")));
        let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let mut paths: Vec<PathBuf> = Vec::new();
        let mut bases = vec![cwd.clone()];
        for dir in cwd.ancestors() {
            match harness {
                Harness::Claude => {
                    for name in ["CLAUDE.md", "CLAUDE.local.md", ".claude/CLAUDE.md"] {
                        paths.push(dir.join(name));
                    }
                }
                Harness::Pi | Harness::Opencode => {
                    let agents = dir.join("AGENTS.md");
                    paths.push(if agents.is_file() {
                        agents
                    } else {
                        dir.join("CLAUDE.md")
                    });
                }
            }
        }
        let global = match harness {
            Harness::Claude => claude_dir.as_ref().map(|d| d.join("CLAUDE.md")),
            Harness::Pi => home.as_ref().map(|h| h.join(".pi/agent/AGENTS.md")),
            Harness::Opencode => home.as_ref().map(|h| h.join(".config/opencode/AGENTS.md")),
        };
        paths.extend(global);
        if harness == Harness::Claude
            && let Some(projects) = claude_dir.map(|d| d.join("projects"))
            && let Some((dir, index)) = cwd.ancestors().find_map(|dir| {
                let index = projects.join(path_slug(dir)).join("memory/MEMORY.md");
                index.is_file().then(|| (dir.to_path_buf(), index))
            })
        {
            bases.push(dir);
            paths.push(index);
        }
        let mut files = Vec::new();
        for path in paths {
            if let Ok(text) = std::fs::read_to_string(&path) {
                let path = std::fs::canonicalize(&path).unwrap_or(path);
                if files.iter().any(|(p, _)| *p == path) {
                    continue;
                }
                bases.extend(path.parent().map(Path::to_path_buf));
                files.push((path, text));
            }
        }
        Self { files, bases }
    }

    /// The loaded files, canonical.
    #[must_use]
    pub fn paths(&self) -> Vec<PathBuf> {
        self.files.iter().map(|(p, _)| p.clone()).collect()
    }

    /// Whether `file` is one of the loaded files.
    #[must_use]
    pub fn contains(&self, file: &Path) -> bool {
        let file = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
        self.files.iter().any(|(p, _)| *p == file)
    }

    /// Whether a loaded file names `file`, or the directory it is in.
    #[must_use]
    pub fn points_to(&self, file: &Path) -> bool {
        let names = names_for(file, &self.bases);
        self.files
            .iter()
            .any(|(_, text)| names.iter().any(|n| names_whole(text, n)))
    }
}

/// Whether `text` holds `name` as a whole path: not the tail of a longer
/// name, and not followed by more of a path, so that `notes/plans/` is not
/// found in `notes/plans/a.md`.
fn names_whole(text: &str, name: &str) -> bool {
    let path_char = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '/');
    text.match_indices(name).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + name.len()..].chars().next();
        !before.is_some_and(|c| path_char(c) || c == '.') && !after.is_some_and(path_char)
    })
}

/// The ways a text might name `file`: its absolute path, its path from `~`,
/// its path relative to each base, and the same for its directory with a
/// trailing `/`. A relative name must be long enough not to match by
/// accident, and a directory must be more than one component deep, so that
/// `notes/` is not taken as pointing at every note.
#[must_use]
pub fn names_for(file: &Path, bases: &[PathBuf]) -> Vec<String> {
    let file = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let home = directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf());
    let mut names = Vec::new();
    let mut add = |path: &Path, dir: bool| {
        let s = path.to_string_lossy();
        let s = if dir { format!("{s}/") } else { s.into_owned() };
        if !names.contains(&s) {
            names.push(s);
        }
    };
    let parent = file.parent().filter(|p| p.components().count() > 1);
    for (path, dir) in [(Some(file.as_path()), false), (parent, true)] {
        let Some(path) = path else { continue };
        add(path, dir);
        if let Some(rest) = home.as_ref().and_then(|h| path.strip_prefix(h).ok()) {
            add(&Path::new("~").join(rest), dir);
        }
        for base in bases {
            if let Ok(rel) = path.strip_prefix(base) {
                let deep_enough = !dir || rel.components().count() > 1;
                if deep_enough && rel.to_string_lossy().len() >= MIN_RELATIVE_LEN {
                    add(rel, dir);
                }
            }
        }
    }
    names
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn instruction_files_up_the_tree_are_loaded_and_point_at_notes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let proj = root.join("proj");
        let cwd = proj.join("app");
        std::fs::create_dir_all(&cwd).unwrap();
        write(
            &proj.join("CLAUDE.md"),
            "Plans live in `notes/plans/billing-exit/`. Start with notes/START_HERE.md.\n",
        );
        write(&cwd.join("AGENTS.md"), "for other agents\n");
        let loaded = Loaded::for_session(&cwd, Harness::Claude);
        assert!(loaded.contains(&proj.join("CLAUDE.md")));
        assert!(!loaded.contains(&cwd.join("AGENTS.md")));

        let pointed = proj.join("notes/START_HERE.md");
        let in_dir = proj.join("notes/plans/billing-exit/README.md");
        let elsewhere = proj.join("notes/plans/other/README.md");
        for f in [&pointed, &in_dir, &elsewhere] {
            write(f, "x");
        }
        assert!(loaded.points_to(&pointed));
        assert!(loaded.points_to(&in_dir), "named by its directory");
        assert!(!loaded.points_to(&elsewhere));

        let pi = Loaded::for_session(&cwd, Harness::Pi);
        assert!(pi.contains(&cwd.join("AGENTS.md")));
        assert!(
            pi.contains(&proj.join("CLAUDE.md")),
            "CLAUDE.md when no AGENTS.md"
        );
    }

    #[test]
    fn a_name_counts_only_as_a_whole_path() {
        assert!(names_whole("see `notes/plans/` first", "notes/plans/"));
        assert!(!names_whole("see notes/plans/a.md", "notes/plans/"));
        assert!(names_whole("read notes/plans/a.md.", "notes/plans/a.md"));
        assert!(!names_whole(
            "read old-notes/plans/a.md",
            "notes/plans/a.md"
        ));
    }

    #[test]
    fn a_shallow_directory_is_not_a_pointer() {
        let base = PathBuf::from("/w/proj");
        let names = names_for(Path::new("/w/proj/notes/a-long-note-name.md"), &[base]);
        assert!(names.contains(&"notes/a-long-note-name.md".to_owned()));
        assert!(!names.contains(&"notes/".to_owned()));
        assert!(names.contains(&"/w/proj/notes/".to_owned()));
    }
}
