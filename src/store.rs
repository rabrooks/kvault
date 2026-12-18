//! `SQLite` store: schema, migrations, and the connection wrapper.
//!
//! The database is *derived*: deleting it and running `kvault index` must
//! reproduce it exactly. Schema changes bump `PRAGMA user_version` and add a
//! migration step; there is no down-migration, a rebuild is the rollback.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, params};

use crate::error::{Error, Result};

/// Current schema version. Bump with every DDL change.
pub const SCHEMA_VERSION: i64 = 9;

/// Minimum `SQLite` version: `FTS5` `contentless_delete` arrived in 3.43.0.
pub const MIN_SQLITE_VERSION: i32 = 3_043_000;

const SCHEMA_V1: &str = r#"
CREATE TABLE roots (
    id      INTEGER PRIMARY KEY,
    path    TEXT NOT NULL UNIQUE,
    kind    TEXT NOT NULL CHECK (kind IN ('memory','notes','reference','other')),
    weight  REAL NOT NULL DEFAULT 1.0,
    project TEXT
);

CREATE TABLE docs (
    id          INTEGER PRIMARY KEY,
    root_id     INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
    rel_path    TEXT NOT NULL,
    title       TEXT NOT NULL,
    blake3      TEXT NOT NULL,
    mtime_ns    INTEGER NOT NULL,
    size        INTEGER NOT NULL,
    frontmatter TEXT,
    kind        TEXT,
    created     TEXT,
    updated     TEXT,
    active      INTEGER NOT NULL DEFAULT 1,
    indexed_at  INTEGER NOT NULL,
    UNIQUE (root_id, rel_path)
);
CREATE INDEX docs_blake3 ON docs(blake3);
CREATE INDEX docs_updated ON docs(updated);
CREATE INDEX docs_title ON docs(title);

CREATE TABLE chunks (
    id           INTEGER PRIMARY KEY,
    doc_id       INTEGER NOT NULL REFERENCES docs(id) ON DELETE CASCADE,
    ordinal      INTEGER NOT NULL,
    heading_path TEXT NOT NULL DEFAULT '',
    level        INTEGER NOT NULL DEFAULT 0,
    start_line   INTEGER NOT NULL,
    end_line     INTEGER NOT NULL,
    byte_start   INTEGER NOT NULL,
    byte_end     INTEGER NOT NULL,
    tokens       INTEGER NOT NULL DEFAULT 0,
    blake3       TEXT NOT NULL,
    UNIQUE (doc_id, ordinal)
);
CREATE INDEX chunks_blake3 ON chunks(blake3);

CREATE VIRTUAL TABLE chunks_fts USING fts5(
    title, heading_path, body, path,
    content='', contentless_delete=1,
    tokenize="unicode61 remove_diacritics 2 tokenchars '/_-.'",
    prefix='2 3'
);

CREATE TABLE links (
    from_doc_id INTEGER NOT NULL REFERENCES docs(id) ON DELETE CASCADE,
    to_doc_id   INTEGER REFERENCES docs(id) ON DELETE SET NULL,
    target      TEXT NOT NULL,
    link_type   TEXT NOT NULL,
    line        INTEGER NOT NULL
);
CREATE INDEX links_from ON links(from_doc_id);
CREATE INDEX links_to ON links(to_doc_id);
CREATE INDEX links_target ON links(target);

CREATE TABLE tags (
    doc_id INTEGER NOT NULL REFERENCES docs(id) ON DELETE CASCADE,
    tag    TEXT NOT NULL,
    PRIMARY KEY (doc_id, tag)
);
CREATE INDEX tags_tag ON tags(tag);

CREATE TABLE observations (
    doc_id   INTEGER NOT NULL REFERENCES docs(id) ON DELETE CASCADE,
    chunk_id INTEGER REFERENCES chunks(id) ON DELETE CASCADE,
    line     INTEGER NOT NULL,
    category TEXT NOT NULL,
    text     TEXT NOT NULL
);

CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
"#;

/// v2: the v1 tokenizer kept `/ _ - .` inside tokens, so `cold-start` and
/// `simpler.` never matched a plain-word query. Paths stay findable as phrase
/// queries (`path:"aws/lambda.md"` matches the token sequence aws, lambda, md).
/// Rebuilding the contentless FTS table empties it, so every root is marked
/// for re-parse via the new per-root `parser_version` column.
const MIGRATE_V2: &str = r#"
DROP TABLE chunks_fts;
CREATE VIRTUAL TABLE chunks_fts USING fts5(
    title, heading_path, body, path,
    content='', contentless_delete=1,
    tokenize="unicode61 remove_diacritics 2",
    prefix='2 3'
);
ALTER TABLE roots ADD COLUMN parser_version TEXT;
"#;

/// v3: per-root demotion globs (JSON array, relative to the root) and the
/// authority factor applied to matching files. Written on every index run
/// from config, so no re-parse is needed.
const MIGRATE_V3: &str = "
ALTER TABLE roots ADD COLUMN demote TEXT;
ALTER TABLE roots ADD COLUMN demote_factor REAL NOT NULL DEFAULT 1.0;
";

/// v4: whether the root's directory was there on the last index run. A root
/// that is gone (unmounted, deleted, dropped from the config) keeps its rows
/// so its return costs nothing, but its documents are left out of every
/// result: they could only come back as unreadable hits.
const MIGRATE_V4: &str = "
ALTER TABLE roots ADD COLUMN present INTEGER NOT NULL DEFAULT 1;
";

/// The root-kind CHECK list as v1 wrote it, and as v6 widens it.
const ROOT_KINDS_V1: &str = "kind IN ('memory','notes','reference','other')";
const ROOT_KINDS_V6: &str = "kind IN ('memory','notes','reference','other','team')";

/// v5: `observations` is deleted from by document and cascaded to from
/// chunks; without these every deleted chunk scanned the whole table.
const MIGRATE_V5: &str = "
CREATE INDEX observations_doc ON observations(doc_id);
CREATE INDEX observations_chunk ON observations(chunk_id);
";

/// v7: stemming and typo tolerance (see [`crate::fuzzy`]). `chunks_stem`
/// holds each chunk's words as stems; the two `fts5vocab` tables list the
/// words and stems indexed, for spotting a query word that matches nothing
/// and finding its nearest neighbours. The new table starts empty, so every
/// root is marked for re-parse.
const MIGRATE_V7: &str = r#"
CREATE VIRTUAL TABLE chunks_stem USING fts5(
    title, heading_path, body,
    content='', contentless_delete=1,
    tokenize="unicode61 remove_diacritics 2"
);
CREATE VIRTUAL TABLE chunks_vocab USING fts5vocab(chunks_fts, row);
CREATE VIRTUAL TABLE chunks_stem_vocab USING fts5vocab(chunks_stem, row);
UPDATE roots SET parser_version = NULL;
"#;

/// v8: why a document's frontmatter was ignored, when it did not parse. The
/// column starts empty, so every root is marked for re-parse.
const MIGRATE_V8: &str = "
ALTER TABLE docs ADD COLUMN frontmatter_error TEXT;
UPDATE roots SET parser_version = NULL;
";

/// v9: a document's other names (`aliases:` frontmatter, one per line) and
/// the synonym groups of notes of `kind: synonyms`, one row per member.
/// Both start empty, so every root is marked for re-parse.
const MIGRATE_V9: &str = "
ALTER TABLE docs ADD COLUMN aliases TEXT;
CREATE TABLE synonyms (
    doc_id INTEGER NOT NULL REFERENCES docs(id) ON DELETE CASCADE,
    grp    INTEGER NOT NULL,
    term   TEXT NOT NULL
);
CREATE INDEX synonyms_doc ON synonyms(doc_id);
UPDATE roots SET parser_version = NULL;
";

/// `meta` key holding the configured project aliases as a JSON object,
/// alias → canonical name. Written by `index` so readers that never load
/// the config (search, list, brief) resolve names the same way.
pub const PROJECT_ALIASES_KEY: &str = "project_aliases";

/// An open index database.
pub struct Store {
    conn: Connection,
    path: PathBuf,
}

impl Store {
    /// Open (creating and migrating if needed) the database at `path`.
    ///
    /// # Errors
    /// Returns [`Error::Store`] if the file cannot be opened, `SQLite` is too
    /// old, or migration fails.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE;
        let conn = Connection::open_with_flags(path, flags).map_err(|e| Error::Store {
            path: path.to_path_buf(),
            source: e,
        })?;
        let store = Self {
            conn,
            path: path.to_path_buf(),
        };
        store.init()?;
        Ok(store)
    }

    /// Open an in-memory database (tests).
    ///
    /// # Errors
    /// Returns an error if `SQLite` cannot create the database or migrate it.
    pub fn open_in_memory() -> Result<Self> {
        let store = Self {
            conn: Connection::open_in_memory()?,
            path: PathBuf::from(":memory:"),
        };
        store.init()?;
        Ok(store)
    }

    fn init(&self) -> Result<()> {
        if rusqlite::version_number() < MIN_SQLITE_VERSION {
            return Err(Error::Other(anyhow::anyhow!(
                "SQLite {} is older than the required 3.43.0",
                rusqlite::version()
            )));
        }
        self.conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        crate::fields::register_sql_functions(&self.conn)?;
        self.migrate()
    }

    /// Apply pending migrations inside one `IMMEDIATE` transaction so two
    /// processes opening a fresh database serialise, and a crash mid-DDL
    /// rolls back instead of leaving a partial schema.
    fn migrate(&self) -> Result<()> {
        let current: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if current == SCHEMA_VERSION {
            return Ok(());
        }
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = self.migrate_locked();
        if result.is_ok() {
            self.conn.execute_batch("COMMIT")?;
        } else {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
        result
    }

    fn migrate_locked(&self) -> Result<()> {
        let mut current: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if current > SCHEMA_VERSION {
            return Err(Error::Other(anyhow::anyhow!(
                "index schema v{current} is newer than this kvault (v{SCHEMA_VERSION}); \
                 upgrade kvault or delete {}",
                self.path.display()
            )));
        }
        if current == 0 {
            self.conn.execute_batch(SCHEMA_V1)?;
            current = 1;
        }
        if current == 1 {
            self.conn.execute_batch(MIGRATE_V2)?;
            current = 2;
        }
        if current == 2 {
            self.conn.execute_batch(MIGRATE_V3)?;
            current = 3;
        }
        if current == 3 {
            self.conn.execute_batch(MIGRATE_V4)?;
            current = 4;
        }
        if current == 4 {
            self.conn.execute_batch(MIGRATE_V5)?;
            current = 5;
        }
        if current == 5 {
            self.migrate_v6()?;
            current = 6;
        }
        if current == 6 {
            self.conn.execute_batch(MIGRATE_V7)?;
            current = 7;
        }
        if current == 7 {
            self.conn.execute_batch(MIGRATE_V8)?;
            current = 8;
        }
        if current == 8 {
            self.conn.execute_batch(MIGRATE_V9)?;
            current = 9;
        }
        debug_assert_eq!(current, SCHEMA_VERSION);
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES ('schema_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![SCHEMA_VERSION.to_string()],
        )?;
        self.conn
            .pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(())
    }

    /// v6: roots may be of kind `team`. `SQLite` cannot alter a CHECK
    /// constraint, and rebuilding `roots` would cascade-delete every document,
    /// so the constraint text is widened in place, the way the `SQLite` docs
    /// describe for CHECK changes that existing rows already satisfy.
    fn migrate_v6(&self) -> Result<()> {
        let version: i64 = self
            .conn
            .query_row("PRAGMA schema_version", [], |r| r.get(0))?;
        self.conn.execute_batch("PRAGMA writable_schema = ON")?;
        let updated = self.conn.execute(
            "UPDATE sqlite_schema SET sql = replace(sql, ?1, ?2)
             WHERE type = 'table' AND name = 'roots'",
            params![ROOT_KINDS_V1, ROOT_KINDS_V6],
        );
        self.conn
            .execute_batch(&format!("PRAGMA schema_version = {}", version + 1))?;
        self.conn.execute_batch("PRAGMA writable_schema = OFF")?;
        updated?;
        Ok(())
    }

    #[must_use]
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Row counts for `kvault status`.
    ///
    /// # Errors
    /// Returns an error if a count query fails.
    pub fn counts(&self) -> Result<Counts> {
        let count = |table: &str| -> Result<i64> {
            Ok(self
                .conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?)
        };
        Ok(Counts {
            roots: count("roots WHERE present = 1")?,
            docs: count(
                "docs WHERE active = 1 AND root_id IN (SELECT id FROM roots WHERE present = 1)",
            )?,
            chunks: count(
                "chunks WHERE doc_id IN (SELECT d.id FROM docs d JOIN roots r ON r.id = d.root_id
                                         WHERE d.active = 1 AND r.present = 1)",
            )?,
            links: count("links")?,
            tags: count("tags")?,
        })
    }

    /// Roots whose directory was gone on the last index run, with how many
    /// documents each still holds.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn absent_roots(&self) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.path, (SELECT COUNT(*) FROM docs d WHERE d.root_id = r.id AND d.active = 1)
             FROM roots r WHERE r.present = 0 ORDER BY r.path",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// The indexed documents whose frontmatter did not parse.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn bad_frontmatter(&self) -> Result<Vec<BadFrontmatter>> {
        bad_frontmatter(&self.conn)
    }

    /// Read a `meta` value.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        use rusqlite::OptionalExtension;
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// The project aliases recorded by the last `index` run.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn project_aliases(&self) -> Result<BTreeMap<String, String>> {
        Ok(self
            .meta(PROJECT_ALIASES_KEY)?
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default())
    }

    /// The canonical name for a project name a user typed or a directory
    /// is called: its alias target if it is an alias, else itself.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn canonical_project(&self, name: &str) -> Result<String> {
        Ok(self
            .project_aliases()?
            .remove(name)
            .unwrap_or_else(|| name.to_owned()))
    }
}

/// A document whose frontmatter block was ignored because it did not parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadFrontmatter {
    pub root: PathBuf,
    pub rel_path: String,
    /// The YAML error, with line numbers counted from the top of the file.
    pub error: String,
}

impl BadFrontmatter {
    #[must_use]
    pub fn abs_path(&self) -> PathBuf {
        self.root.join(&self.rel_path)
    }
}

/// [`Store::bad_frontmatter`] on any connection, so the indexer can ask
/// inside its own transaction. Documents under absent roots are left out,
/// as they are from every other query, and so are team mirrors: a mirrored
/// note is fixed at its source, and a local edit would be overwritten by the
/// next sync.
pub(crate) fn bad_frontmatter(conn: &Connection) -> Result<Vec<BadFrontmatter>> {
    let mut stmt = conn.prepare(
        "SELECT r.path, d.rel_path, d.frontmatter_error FROM docs d
         JOIN roots r ON r.id = d.root_id
         WHERE d.active = 1 AND r.present = 1 AND r.kind != 'team'
           AND d.frontmatter_error IS NOT NULL
         ORDER BY r.path, d.rel_path",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(BadFrontmatter {
            root: PathBuf::from(r.get::<_, String>(0)?),
            rel_path: r.get(1)?,
            error: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub roots: i64,
    pub docs: i64,
    pub chunks: i64,
    pub links: i64,
    pub tags: i64,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn bundled_sqlite_is_new_enough() {
        assert!(
            rusqlite::version_number() >= MIN_SQLITE_VERSION,
            "{}",
            rusqlite::version()
        );
    }

    #[test]
    fn fresh_db_has_current_schema() {
        let s = Store::open_in_memory().unwrap();
        let v: i64 = s
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        assert_eq!(s.meta("schema_version").unwrap().as_deref(), Some("9"));
        let indexes: i64 = s
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index'
                 AND name IN ('observations_doc', 'observations_chunk')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(indexes, 2);
        let tables: Vec<String> = s
            .conn()
            .prepare("SELECT name FROM sqlite_master WHERE type IN ('table') ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        for t in [
            "roots",
            "docs",
            "chunks",
            "chunks_fts",
            "chunks_stem",
            "chunks_vocab",
            "chunks_stem_vocab",
            "links",
            "tags",
            "observations",
            "meta",
        ] {
            assert!(tables.contains(&t.to_owned()), "missing {t} in {tables:?}");
        }
        assert_eq!(s.counts().unwrap(), Counts::default());
    }

    #[test]
    fn contentless_fts_round_trips_a_query() {
        let s = Store::open_in_memory().unwrap();
        s.conn()
            .execute(
                "INSERT INTO chunks_fts(rowid, title, heading_path, body, path)
                 VALUES (7, 'Lambda patterns', 'AWS / Lambda', 'cold start mitigations', 'aws/lambda.md')",
                [],
            )
            .unwrap();
        let rowid: i64 = s
            .conn()
            .query_row(
                "SELECT rowid FROM chunks_fts WHERE chunks_fts MATCH 'cold' ORDER BY bm25(chunks_fts)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rowid, 7);
        // tokenchars keeps '/' so path tokens are searchable as written
        let hit: i64 = s
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH 'path:\"aws/lambda.md\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hit, 1);
        // contentless_delete: deleting by rowid works without a content table
        s.conn()
            .execute("DELETE FROM chunks_fts WHERE rowid = 7", [])
            .unwrap();
        let left: i64 = s
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH 'cold'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn punctuation_does_not_glue_words_together() {
        let s = Store::open_in_memory().unwrap();
        s.conn()
            .execute(
                "INSERT INTO chunks_fts(rowid, title, heading_path, body, path)
                 VALUES (1, 't', '', 'It is simpler. Use cold-start tuning and snake_case names.', 'p.md')",
                [],
            )
            .unwrap();
        for term in ["simpler", "cold", "start", "snake", "case"] {
            let n: i64 = s
                .conn()
                .query_row(
                    &format!("SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH '{term}'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "{term} should match");
        }
    }

    #[test]
    fn v1_database_migrates_to_current() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.execute("INSERT INTO roots(path, kind) VALUES ('/r', 'notes')", [])
                .unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
        }
        let s = Store::open(&path).unwrap();
        let v: i64 = s
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        let pv: Option<String> = s
            .conn()
            .query_row(
                "SELECT parser_version FROM roots WHERE path = '/r'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pv, None, "migrated roots are marked for re-parse");
        let errors: i64 = s
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM docs WHERE frontmatter_error IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(errors, 0);
        let plan: String = s
            .conn()
            .query_row(
                "EXPLAIN QUERY PLAN DELETE FROM observations WHERE doc_id = 1",
                [],
                |r| r.get(3),
            )
            .unwrap();
        assert!(plan.contains("observations_doc"), "{plan}");
        s.conn()
            .execute("INSERT INTO roots(path, kind) VALUES ('/t', 'team')", [])
            .unwrap();
        let ok: String = s
            .conn()
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ok, "ok");
    }

    #[test]
    fn open_on_disk_creates_parent_and_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nested/dir/index.db");
        Store::open(&path).unwrap();
        let again = Store::open(&path).unwrap();
        let v: i64 = again
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
    }
}
