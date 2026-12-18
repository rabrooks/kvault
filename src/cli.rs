//! Command-line surface. The CLI *is* the API; hooks and MCP wrap it.

use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(name = "kvault", version, about = "Shared memory for coding agents")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Write a config with suggested roots, then index
    Init {
        /// Overwrite an existing config
        #[arg(long)]
        force: bool,
        /// A notes directory, or a quoted glob of them such as
        /// '~/code/*/notes'. Repeat for several. Added alongside the
        /// usual locations that exist
        #[arg(long, value_name = "PATH")]
        notes: Vec<String>,
    },
    /// Change which directories are indexed
    Root {
        #[command(subcommand)]
        command: RootCommand,
    },
    /// Incrementally (re)index all configured roots
    Index {
        /// Re-hash every file, ignoring the mtime/size fast path
        #[arg(long)]
        full: bool,
        /// Only this root path
        #[arg(long)]
        root: Option<String>,
        /// Drop the index rows of roots that no longer exist (their
        /// documents are already hidden from results)
        #[arg(long)]
        prune: bool,
        #[arg(long, short)]
        quiet: bool,
    },
    /// Ranked search over chunks
    Search(SearchArgs),
    /// Search and pack results into a token budget (what agents call)
    Recall {
        /// The question. Give 2 to 3 phrasings of it (the user's words, the
        /// technical term, a broader term) as separate arguments to search
        /// them together: one budget, each note once, and notes several
        /// phrasings find rank higher.
        #[arg(required = true, num_args = 1.., value_name = "QUERY")]
        query: Vec<String>,
        #[arg(long, default_value_t = 1500)]
        budget: usize,
        #[arg(long)]
        project: Option<String>,
        /// A frontmatter condition: `key=value`, `key!=value`, or `key` (set).
        /// Values match any list element, ignoring case. Repeat to require all
        #[arg(long = "where", value_name = "KEY[=VALUE]")]
        conditions: Vec<String>,
        #[arg(long, value_enum, default_value_t = RecallFormat::Md)]
        format: RecallFormat,
    },
    /// Print a chunk by id, a file by path, or a line window `path:from:count`
    Get {
        target: String,
        /// Print the whole document instead of the chunk
        #[arg(long)]
        doc: bool,
    },
    /// What the `SessionStart` hook injects for a working directory
    Brief {
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        budget: Option<usize>,
    },
    /// Write a note into a root and index it
    Add {
        #[arg(long)]
        title: String,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        tags: Option<String>,
        #[arg(long)]
        root: Option<String>,
        /// Read content from a file instead of stdin
        #[arg(long)]
        file: Option<String>,
        /// Refuse to overwrite unless the existing file's blake3 matches
        #[arg(long)]
        expected_hash: Option<String>,
        /// More frontmatter, e.g. `--field for=nic --field due=2026-12-20`;
        /// repeat a key for a list
        #[arg(long = "field", value_name = "KEY=VALUE")]
        fields: Vec<String>,
    },
    /// List indexed documents, newest first
    List {
        #[command(flatten)]
        scope: DocScope,
        #[arg(long, short = 'n')]
        limit: Option<usize>,
        /// Frontmatter keys to add as columns, e.g. `--show for,due`
        #[arg(
            long,
            value_delimiter = ',',
            value_name = "KEYS",
            conflicts_with = "json"
        )]
        show: Vec<String>,
        /// One `JSON` object per document, with its whole frontmatter
        #[arg(long)]
        json: bool,
    },
    /// Which frontmatter keys documents use, or, given a key, which values
    /// it holds, each with how many documents
    Fields {
        /// A key such as `kind`, `for` or `metadata.type`; omit to list keys
        key: Option<String>,
        #[command(flatten)]
        scope: DocScope,
    },
    /// The synonym groups searches expand, with the note each comes from.
    /// Groups are written in notes of `kind: synonyms`, one per list item:
    /// `- s3, object storage`
    Synonyms,
    /// Share notes with your team through the team store
    Team {
        #[command(subcommand)]
        command: TeamCommand,
    },
    /// Show link neighbours of a document
    Links {
        target: String,
        #[arg(long, conflicts_with = "out")]
        r#in: bool,
        #[arg(long)]
        out: bool,
    },
    /// Roots, counts, index age, database size
    Status,
    /// What the query log says about a period of use: counts and rates
    /// only, safe to hand to someone else
    Report {
        /// Only events since then, e.g. `7d`, `2026-11-20`
        #[arg(long)]
        since: Option<String>,
        /// The summary as `JSON`, for pooling several people's reports
        #[arg(long, conflicts_with = "full")]
        json: bool,
        /// The log lines themselves, which include query text and file
        /// paths: read before sharing
        #[arg(long)]
        full: bool,
    },
    /// Run a retrieval benchmark file (JSON lines: query, expected, note)
    Bench {
        file: String,
        /// Also score a case-insensitive grep over the same files
        #[arg(long)]
        baseline: bool,
        /// Fail (exit 1) if hit@5 falls below this
        #[arg(long)]
        min_hit5: Option<f64>,
        /// Results considered per query
        #[arg(long, short = 'n', default_value_t = 10)]
        limit: usize,
        /// List every miss with the top paths returned
        #[arg(long, short)]
        verbose: bool,
    },
    /// Agent hook entry points (`JSON` out, always exit 0). Claude Code sends
    /// its input as `JSON` on stdin; other harnesses pass it as flags
    Hook {
        #[arg(value_enum)]
        event: HookEvent,
        #[command(flatten)]
        args: HookArgs,
    },
    /// Install kvault's extension and skill into another coding agent
    Setup(SetupArgs),
    /// Ask crates.io now whether a newer kvault release exists
    UpdateCheck {
        /// Print nothing (how the `SessionStart` hook runs it)
        #[arg(long, short)]
        quiet: bool,
    },
    /// Start the MCP stdio server
    #[cfg(feature = "mcp")]
    Serve,
}

#[derive(Debug, Subcommand)]
pub enum TeamCommand {
    /// Fetch new and changed team notes into the local mirror and index them
    Sync {
        #[arg(long, short)]
        quiet: bool,
        /// Run as the session-start sync: errors go to the hook log, exit 0
        #[arg(long, hide = true)]
        background: bool,
    },
    /// Upload a note to the team store. A person approves this: agents run
    /// `--propose` and show its output first
    Share {
        /// Chunk id or path of the note
        target: String,
        /// Share under this project instead of the note's own
        #[arg(long, conflicts_with = "global")]
        project: Option<String>,
        /// Share for every project
        #[arg(long)]
        global: bool,
        /// Print the key and the exact text that would be uploaded; upload nothing
        #[arg(long)]
        propose: bool,
    },
    /// Remove a note from the team store
    Unshare {
        /// Chunk id, path, or key (`project/file.md`) of a team note
        target: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum RootCommand {
    /// Add a directory (or a quoted glob of directories) to the config and
    /// index it
    Add {
        path: String,
        #[arg(long, value_enum, default_value_t = KindArg::Notes)]
        kind: KindArg,
        /// How files under it get their project name; worked out from the
        /// path when omitted
        #[arg(long, value_enum)]
        project_from: Option<ProjectFromArg>,
        /// Ranking weight; 1.0 is neutral
        #[arg(long)]
        weight: Option<f64>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum KindArg {
    Notes,
    Memory,
    Reference,
    Other,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum ProjectFromArg {
    /// The directory above the root: `<project>/notes`
    Parent,
    /// The root's own name
    Dir,
    /// A Claude Code memory directory
    ClaudeSlug,
    /// No project
    None,
}

/// Which documents `list` and `fields` look at.
#[derive(Debug, Clone, Default, Args)]
pub struct DocScope {
    #[arg(long)]
    pub root: Option<String>,
    /// Root kind (memory, notes, reference) or frontmatter kind
    #[arg(long)]
    pub kind: Option<String>,
    #[arg(long)]
    pub tag: Option<String>,
    #[arg(long)]
    pub project: Option<String>,
    /// Only documents updated in the last N days
    #[arg(long)]
    pub recent: Option<u32>,
    /// A frontmatter condition: `key=value`, `key!=value`, or `key` (set).
    /// Values match any list element, ignoring case. Repeat to require all
    #[arg(long = "where", value_name = "KEY[=VALUE]")]
    pub conditions: Vec<String>,
}

#[derive(Debug, Args)]
pub struct SearchArgs {
    pub query: String,
    #[arg(long, short = 'n', default_value_t = 10)]
    pub limit: usize,
    #[arg(long)]
    pub project: Option<String>,
    #[arg(long)]
    pub root: Option<String>,
    #[arg(long)]
    pub kind: Option<String>,
    #[arg(long)]
    pub tag: Vec<String>,
    #[arg(long)]
    pub path: Option<String>,
    /// A frontmatter condition: `key=value`, `key!=value`, or `key` (set).
    /// Values match any list element, ignoring case. Repeat to require all
    #[arg(long = "where", value_name = "KEY[=VALUE]")]
    pub conditions: Vec<String>,
    /// e.g. `30d`, `2026-10-01`
    #[arg(long)]
    pub since: Option<String>,
    #[arg(long, value_enum, default_value_t = SearchFormat::Cli)]
    pub format: SearchFormat,
    /// Show per-stream ranks and timings for each hit
    #[arg(long)]
    pub explain: bool,
    /// Return every matching chunk instead of the best chunk per document
    #[arg(long)]
    pub per_chunk: bool,
    /// Reserved for the link-neighbour stream, which does not exist yet:
    /// accepted so existing callers keep working, hidden because it does
    /// nothing.
    #[arg(long, hide = true)]
    pub no_graph: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum SearchFormat {
    Cli,
    Json,
    Md,
    Paths,
    Ids,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum RecallFormat {
    Md,
    Json,
}

#[derive(Debug, Clone, Args)]
pub struct SetupArgs {
    #[arg(value_enum)]
    pub harness: Harness,
    /// Remove what `setup` installed instead
    #[arg(long)]
    pub uninstall: bool,
    /// Replace or remove files that `setup` did not write
    #[arg(long)]
    pub force: bool,
}

/// Hook input given as flags, by harnesses whose adapters cannot write to
/// the hook's stdin (pi). Claude Code and opencode send `JSON` on stdin, and
/// a flag overrides the field it names.
#[derive(Debug, Clone, Default, Args)]
pub struct HookArgs {
    /// The agent calling the hook
    #[arg(long, value_enum, default_value_t = Harness::Claude)]
    pub harness: Harness,
    #[arg(long)]
    pub session_id: Option<String>,
    #[arg(long)]
    pub cwd: Option<std::path::PathBuf>,
    /// Why the session started: `startup`, `new`, `clear`, `compact`,
    /// `resume`, `fork`
    #[arg(long)]
    pub source: Option<String>,
    /// The session's transcript file
    #[arg(long)]
    pub transcript: Option<std::path::PathBuf>,
    /// Version of the adapter calling the hook, for the upgrade notice
    #[arg(long)]
    pub adapter_version: Option<String>,
    /// The prompt the user sent, for `prompt`
    #[arg(long)]
    pub prompt: Option<String>,
}

/// A coding agent kvault integrates with.
#[derive(Debug, Clone, Copy, Default, ValueEnum, PartialEq, Eq, Hash)]
pub enum Harness {
    /// Claude Code
    #[default]
    Claude,
    /// The pi coding agent
    Pi,
    /// opencode, V1 and V2
    Opencode,
}

impl Harness {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Pi => "pi",
            Self::Opencode => "opencode",
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum HookEvent {
    SessionStart,
    /// The user sent a prompt
    Prompt,
    Stop,
    PreCompact,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clap_definition_is_valid() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
