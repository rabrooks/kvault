//! Roots: the directories kvault indexes in place.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};

use serde::{Deserialize, Serialize};

use directories::BaseDirs;

use crate::config::{Config, GLOBAL_SESSIONS_DIR, ProjectFrom, RootConfig, expand_tilde};

/// What kind of knowledge a root holds. Drives ranking authority and defaults.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum RootKind {
    /// Claude Code auto-memory dirs: one fact per file, frontmatter, wikilinks.
    Memory,
    /// Project `notes/` dirs: long heading-structured research and plans.
    #[default]
    Notes,
    /// Reference material, ranked slightly below the others.
    Reference,
    Other,
    /// The local mirror of the shared team store.
    Team,
}

impl RootKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Notes => "notes",
            Self::Reference => "reference",
            Self::Other => "other",
            Self::Team => "team",
        }
    }
}

/// A concrete root directory after glob expansion.
#[derive(Debug, Clone, PartialEq)]
pub struct Root {
    pub path: PathBuf,
    pub kind: RootKind,
    pub weight: f64,
    pub project: Option<String>,
    /// Globs relative to the root whose files are demoted; see [`demote_set`].
    pub demote: Vec<String>,
    pub demote_factor: f64,
}

/// The directories a config indexes, see [`Config::effective_roots`].
#[must_use]
pub fn expand_config(config: &Config) -> Vec<Root> {
    expand(&config.effective_roots(), &config.project_aliases())
}

/// Expand every configured root pattern into existing directories.
///
/// Patterns may start with `~/` and may contain glob metacharacters. Missing
/// directories are skipped silently: a temporarily absent root is never an
/// error and never a mass delete. A derived project name found in `aliases`
/// (alias → canonical, from [`crate::config::Config::project_aliases`]) is
/// replaced by its canonical name.
#[must_use]
pub fn expand(configs: &[RootConfig], aliases: &BTreeMap<String, String>) -> Vec<Root> {
    let mut out = Vec::new();
    for cfg in configs {
        let pattern = expand_tilde(&cfg.path);
        for dir in glob_dirs(&pattern) {
            let project = derive_project(&dir, cfg.project_from)
                .map(|p| aliases.get(&p).cloned().unwrap_or(p));
            out.push(Root {
                path: dir,
                kind: cfg.kind,
                weight: cfg.weight,
                project,
                demote: cfg.demote.clone(),
                demote_factor: cfg.demote_factor,
            });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out.dedup_by(|a, b| a.path == b.path);
    out
}

fn glob_dirs(pattern: &Path) -> Vec<PathBuf> {
    let Some(s) = pattern.to_str() else {
        return Vec::new();
    };
    let has_meta = s.contains(['*', '?', '[']);
    if !has_meta {
        return if pattern.is_dir() {
            vec![pattern.to_path_buf()]
        } else {
            Vec::new()
        };
    }
    glob::glob(s)
        .map(|paths| {
            paths
                .filter_map(Result::ok)
                .filter(|p| p.is_dir())
                .collect()
        })
        .unwrap_or_default()
}

/// Compile one demotion glob. `*` stays within a path segment and `**/`
/// also matches zero directories, so `**/archive/**` covers `archive/x.md`
/// at the top of the root as well as `plans/archive/x.md`.
///
/// # Errors
/// Returns the parse error for a malformed pattern.
pub fn demote_glob(pattern: &str) -> std::result::Result<Glob, globset::Error> {
    GlobBuilder::new(pattern).literal_separator(true).build()
}

/// Compile a root's demotion globs, skipping malformed ones (config
/// validation reports those before anything is indexed).
#[must_use]
pub fn demote_set(patterns: &[String]) -> GlobSet {
    let mut b = GlobSetBuilder::new();
    for p in patterns {
        if let Ok(g) = demote_glob(p) {
            b.add(g);
        }
    }
    b.build().unwrap_or_else(|_| GlobSet::empty())
}

/// Derive a project name for a root directory.
#[must_use]
pub fn derive_project(dir: &Path, from: ProjectFrom) -> Option<String> {
    match from {
        ProjectFrom::None => None,
        ProjectFrom::Parent => dir
            .parent()
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned()),
        ProjectFrom::Dir => dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| n != GLOBAL_SESSIONS_DIR),
        ProjectFrom::ClaudeSlug => dir
            .parent()
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned())
            .and_then(|slug| claude_slug_project(&slug)),
    }
}

/// Claude Code's memory slug is the absolute path with every character that
/// is not an ASCII letter or digit replaced by `-`.
/// Map it to a project name relative to the home directory:
/// `-Users-abrooks-Projects-work-mas` → `work-mas`,
/// `-Users-abrooks-dotfiles-nvim` → `dotfiles-nvim`,
/// `-Users-abrooks` (the home dir itself) → `None`.
#[must_use]
pub fn claude_slug_project(slug: &str) -> Option<String> {
    let home_slug = BaseDirs::new().map(|b| path_slug(b.home_dir()));
    claude_slug_project_with_home(slug, home_slug.as_deref())
}

fn claude_slug_project_with_home(slug: &str, home_slug: Option<&str>) -> Option<String> {
    let s = match home_slug.and_then(|h| slug.strip_prefix(h)) {
        Some(rest) => rest,
        // Not under this home (another user, a test fixture): fall back to the
        // tail after the last `-Projects-`, else the whole slug.
        None => slug
            .rsplit_once("-Projects-")
            .map_or(slug, |(_, tail)| tail),
    };
    let s = s.strip_prefix('-').unwrap_or(s);
    // Inside `~/Projects/<name>` the project is `<name>`; elsewhere keep the path tail.
    let s = s.strip_prefix("Projects-").unwrap_or(s);
    if s.is_empty() {
        None
    } else {
        Some(s.to_owned())
    }
}

/// `/Users/karl.meiser` → `-Users-karl-meiser` (Claude Code's directory slug).
#[must_use]
pub fn path_slug(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::config::RootConfig;

    #[test]
    fn claude_slug_extracts_project_tail() {
        assert_eq!(
            claude_slug_project("-Users-abrooks-Projects-work-mas").as_deref(),
            Some("work-mas")
        );
        assert_eq!(
            claude_slug_project("-Users-x-foo").as_deref(),
            Some("Users-x-foo")
        );
        assert_eq!(claude_slug_project("-"), None);
    }

    #[test]
    fn path_slug_replaces_non_alphanumerics() {
        assert_eq!(
            path_slug(Path::new("/Users/karl.meiser")),
            "-Users-karl-meiser"
        );
        assert_eq!(
            path_slug(Path::new("/Users/karl.meiser/.claude")),
            "-Users-karl-meiser--claude"
        );
        assert_eq!(path_slug(Path::new("/a/field_ops")), "-a-field-ops");
    }

    #[test]
    fn claude_slug_strips_dotted_home() {
        let home = path_slug(Path::new("/Users/karl.meiser"));
        assert_eq!(
            claude_slug_project_with_home("-Users-karl-meiser-data-pipeline", Some(&home))
                .as_deref(),
            Some("data-pipeline")
        );
        assert_eq!(
            claude_slug_project_with_home("-Users-karl-meiser", Some(&home)),
            None
        );
    }

    #[test]
    fn expand_globs_existing_dirs_only() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        std::fs::create_dir_all(base.join("a/notes")).unwrap();
        std::fs::create_dir_all(base.join("b/notes")).unwrap();
        std::fs::write(base.join("c"), "file, not dir").unwrap();
        let cfg = RootConfig::new(
            format!("{}/*/notes", base.display()),
            RootKind::Notes,
            ProjectFrom::Parent,
        );
        let roots = expand(std::slice::from_ref(&cfg), &BTreeMap::new());
        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0].project.as_deref(), Some("a"));
        assert_eq!(roots[1].project.as_deref(), Some("b"));

        let aliases = BTreeMap::from([("b".to_owned(), "a".to_owned())]);
        let roots = expand(&[cfg], &aliases);
        assert_eq!(
            roots[1].project.as_deref(),
            Some("a"),
            "alias resolves to canonical"
        );
    }

    #[test]
    fn expand_skips_missing_plain_path() {
        let cfg = RootConfig::new("/definitely/not/here", RootKind::Other, ProjectFrom::None);
        assert!(expand(&[cfg], &BTreeMap::new()).is_empty());
    }

    #[test]
    fn default_demote_matches_archive_at_any_depth() {
        let set = demote_set(&["**/archive/**".to_owned()]);
        assert!(set.is_match("archive/old.md"));
        assert!(set.is_match("plans/archive/old.md"));
        assert!(set.is_match("a/b/archive/c/old.md"));
        assert!(!set.is_match("plans/live.md"));
        assert!(!set.is_match("plans/archived.md"));
        assert!(!set.is_match("archive.md"));
        let star = demote_set(&["drafts/*.md".to_owned()]);
        assert!(star.is_match("drafts/x.md"));
        assert!(
            !star.is_match("drafts/sub/x.md"),
            "* stays within a segment"
        );
    }
}
