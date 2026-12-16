//! Frontmatter fields: `--where` conditions on any key, the values a key
//! holds across the index (`kvault fields`), and a key's value for display
//! (`kvault list --show`).
//!
//! Keys name a path through the frontmatter, with `.` between levels
//! (`metadata.type`); a label that itself holds a dot is quoted
//! (`"app.version"`). A key's values are its scalar, or the scalars of its
//! list; objects, nested lists, nulls and blank strings are not values. The
//! `SQL` filter and the readers below apply that one rule, so a key
//! `kvault fields` shows is one `--where` and `--show` can use. Values
//! compare case-insensitively (Unicode, after trimming), so `for=nic` finds
//! `Nic` too; `kvault fields` shows them as written, which is how a team
//! spots two spellings of one name.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, ToSql};
use serde_json::Value;

use crate::error::{Error, Result};

/// Name of the `SQL` function [`register_sql_functions`] adds.
const FOLD_FN: &str = "kv_fold";

/// One `--where` condition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Condition {
    /// Path segments: `metadata.type` is `["metadata", "type"]`.
    pub key: Vec<String>,
    pub test: Test,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Test {
    /// `key`: the key has at least one value.
    Present,
    /// `key=value`: the value, or an element of the list, equals this.
    Equals(String),
    /// `key!=value`: no value equals this; a missing key passes.
    NotEquals(String),
}

impl Condition {
    /// Parse `key`, `key=value` or `key!=value`. The first `=` splits key
    /// from value, so a value may itself hold `=` or `!=`.
    ///
    /// # Errors
    /// Returns an error for a key that cannot be a path, or an empty value.
    pub fn parse(s: &str) -> Result<Self> {
        let Some(eq) = s.find('=') else {
            return Ok(Self {
                key: parse_key(s)?,
                test: Test::Present,
            });
        };
        let value = s[eq + 1..].trim();
        let (key, negated) = match s[..eq].strip_suffix('!') {
            Some(key) => (key, true),
            None => (&s[..eq], false),
        };
        if value.is_empty() {
            return Err(Error::Other(anyhow::anyhow!(
                "--where {s:?} has no value; to ask whether the key is set, give it \
                 alone: --where {}",
                key.trim()
            )));
        }
        let value = value.to_owned();
        Ok(Self {
            key: parse_key(key)?,
            test: if negated {
                Test::NotEquals(value)
            } else {
                Test::Equals(value)
            },
        })
    }

    /// An `SQL` fragment (starting ` AND`) over `docs d`, and its parameters.
    pub fn push_sql(&self, sql: &mut String, params: &mut Vec<Box<dyn ToSql>>) {
        // `json_each` on a path yields one row for a scalar (key NULL), one
        // per element for a list (integer keys), and one per member for an
        // object (text keys). Members are not values, nor are nested lists.
        let leaves = "SELECT 1 FROM json_each(d.frontmatter, ?) je \
                      WHERE (je.key IS NULL OR typeof(je.key) = 'integer') \
                      AND je.type NOT IN ('object', 'array', 'null')";
        let text = format!(
            "{FOLD_FN}(CASE je.type WHEN 'true' THEN 'true' WHEN 'false' THEN 'false' \
             ELSE CAST(je.value AS TEXT) END)"
        );
        params.push(Box::new(json_path(&self.key)));
        match &self.test {
            Test::Present => {
                let _ = write!(sql, " AND EXISTS ({leaves} AND {text} <> '')");
            }
            Test::Equals(v) => {
                let _ = write!(sql, " AND EXISTS ({leaves} AND {text} = ?)");
                params.push(Box::new(fold(v)));
            }
            Test::NotEquals(v) => {
                let _ = write!(sql, " AND NOT EXISTS ({leaves} AND {text} = ?)");
                params.push(Box::new(fold(v)));
            }
        }
    }
}

/// Parse every `--where` given.
///
/// # Errors
/// Returns the first condition that does not parse.
pub fn parse_all(conditions: &[String]) -> Result<Vec<Condition>> {
    conditions.iter().map(|c| Condition::parse(c)).collect()
}

/// How values compare: trimmed, Unicode lower case. `SQLite`'s own `lower`
/// folds ASCII only, so `É` would not match `é`.
pub(crate) fn fold(s: &str) -> String {
    s.trim().to_lowercase()
}

/// Add `kv_fold(text)`, [`fold`] in `SQL`, to a connection.
///
/// # Errors
/// Returns an error if `SQLite` refuses the function.
pub fn register_sql_functions(conn: &Connection) -> Result<()> {
    conn.create_scalar_function(
        FOLD_FN,
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| Ok(ctx.get::<Option<String>>(0)?.map(|s| fold(&s))),
    )?;
    Ok(())
}

/// Split a dotted key into path segments; `"…"` quotes a segment that
/// holds a dot (`"app.version"`, `meta."a.b".c`).
///
/// # Errors
/// Returns an error for an empty key or segment, an unclosed quote, or a
/// `"`, `=` or `!` inside a label.
pub fn parse_key(key: &str) -> Result<Vec<String>> {
    let key = key.trim();
    let bad = |why: &str| Error::Other(anyhow::anyhow!("bad frontmatter key {key:?}: {why}"));
    if key.is_empty() {
        return Err(bad("empty"));
    }
    let mut segments = Vec::new();
    let mut rest = key;
    loop {
        let (segment, after) = if let Some(quoted) = rest.strip_prefix('"') {
            let close = quoted.find('"').ok_or_else(|| bad("unclosed '\"'"))?;
            (&quoted[..close], &quoted[close + 1..])
        } else {
            let end = rest.find('.').unwrap_or(rest.len());
            let segment = rest[..end].trim();
            if segment.contains('"') {
                return Err(bad("'\"' may only quote a whole segment"));
            }
            (segment, &rest[end..])
        };
        if segment.is_empty() {
            return Err(bad("empty segment"));
        }
        if segment.contains(['=', '!']) {
            return Err(bad("keys cannot contain '=' or '!'"));
        }
        segments.push(segment.to_owned());
        if after.is_empty() {
            return Ok(segments);
        }
        rest = after
            .strip_prefix('.')
            .ok_or_else(|| bad("expected '.' after a quoted segment"))?;
    }
}

/// Segments joined back into the key a user types: plain labels with dots
/// between, a label holding a dot quoted.
#[must_use]
pub fn format_key(key: &[String]) -> String {
    key.iter()
        .map(|s| {
            if s.contains('.') {
                format!("\"{s}\"")
            } else {
                s.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// `["metadata", "type"]` as `$."metadata"."type"`: every label quoted, so
/// keys with `-`, spaces or dots need no special case.
fn json_path(key: &[String]) -> String {
    let mut path = String::from("$");
    for segment in key {
        path.push_str(".\"");
        path.push_str(segment);
        path.push('"');
    }
    path
}

/// The values at `key` in one document's frontmatter, as text: its scalar,
/// or the scalars of its list. Empty when the key is absent or holds no
/// value.
#[must_use]
pub fn values_at(frontmatter: &Value, key: &[String]) -> Vec<String> {
    let mut node = frontmatter;
    for segment in key {
        match node.get(segment) {
            Some(next) => node = next,
            None => return Vec::new(),
        }
    }
    match node {
        Value::Array(items) => items.iter().filter_map(scalar_text).collect(),
        other => scalar_text(other).into_iter().collect(),
    }
}

/// A scalar as text, trimmed; `None` for objects, lists, null and blanks.
fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.trim().to_owned()).filter(|s| !s.is_empty()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

/// Every key with a value in one document, as [`format_key`] writes it.
/// Objects are walked; lists are not, since the keys of objects inside a
/// list cannot be addressed. Labels that [`parse_key`] would refuse are
/// skipped for the same reason.
fn key_paths(value: &Value, prefix: &mut Vec<String>, out: &mut BTreeSet<String>) {
    let Value::Object(map) = value else {
        if !prefix.is_empty() && !values_at(value, &[]).is_empty() {
            out.insert(format_key(prefix));
        }
        return;
    };
    for (k, v) in map {
        if k.contains(['"', '=', '!']) || k.trim().is_empty() {
            continue;
        }
        prefix.push(k.clone());
        key_paths(v, prefix, out);
        prefix.pop();
    }
}

/// How many documents use each key, or hold each value of one key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    /// `(key or value, documents)`, most documents first, then by name.
    pub rows: Vec<(String, usize)>,
    /// Documents looked at.
    pub docs: usize,
    /// Documents with at least one key, or one value of the key.
    pub with_any: usize,
}

/// Count, over the given frontmatter, how many documents use each key
/// (`key` is `None`) or hold each value of `key`. A document counts once
/// per key or value however often it repeats it. Values keep their
/// spelling: `nic` and `Nic` are counted apart, so variants show.
#[must_use]
pub fn count<'a>(docs: impl IntoIterator<Item = &'a Value>, key: Option<&[String]>) -> Counts {
    let mut tally: BTreeMap<String, usize> = BTreeMap::new();
    let mut n = 0;
    let mut with_any = 0;
    for fm in docs {
        n += 1;
        let seen: BTreeSet<String> = if let Some(key) = key {
            values_at(fm, key).into_iter().collect()
        } else {
            let mut keys = BTreeSet::new();
            key_paths(fm, &mut Vec::new(), &mut keys);
            keys
        };
        with_any += usize::from(!seen.is_empty());
        for s in seen {
            *tally.entry(s).or_default() += 1;
        }
    }
    let mut rows: Vec<(String, usize)> = tally.into_iter().collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Counts {
        rows,
        docs: n,
        with_any,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_the_three_forms() {
        let c = Condition::parse("for=Nic").unwrap();
        assert_eq!(c.key, vec!["for"]);
        assert_eq!(c.test, Test::Equals("Nic".into()));
        let c = Condition::parse("status!=answered").unwrap();
        assert_eq!(c.test, Test::NotEquals("answered".into()));
        let c = Condition::parse("metadata.type").unwrap();
        assert_eq!(c.key, vec!["metadata", "type"]);
        assert_eq!(c.test, Test::Present);
        // The first `=` splits, so a value may hold `=` or `!=`.
        let c = Condition::parse("q=a=b").unwrap();
        assert_eq!(c.test, Test::Equals("a=b".into()));
        let c = Condition::parse("summary=a!=b").unwrap();
        assert_eq!(c.key, vec!["summary"]);
        assert_eq!(c.test, Test::Equals("a!=b".into()));
        let c = Condition::parse("title!=Why != How").unwrap();
        assert_eq!(c.test, Test::NotEquals("Why != How".into()));
        let c = Condition::parse(r#""app.version"=2"#).unwrap();
        assert_eq!(c.key, vec!["app.version"]);
        let c = Condition::parse(r#"meta."a.b".c"#).unwrap();
        assert_eq!(c.key, vec!["meta", "a.b", "c"]);
    }

    #[test]
    fn an_empty_value_points_at_the_bare_key() {
        let e = Condition::parse("for=").unwrap_err().to_string();
        assert!(e.contains("--where for"), "{e}");
        assert!(Condition::parse("status!= ").is_err());
    }

    #[test]
    fn rejects_keys_that_are_not_paths() {
        assert!(Condition::parse("=x").is_err());
        assert!(Condition::parse("a..b=x").is_err());
        assert!(Condition::parse("a\"b=x").is_err());
        assert!(Condition::parse(r#""a.b=x"#).is_err());
        assert!(Condition::parse(r#""a"b=x"#).is_err());
        assert!(Condition::parse("a!b=x").is_err());
    }

    #[test]
    fn format_key_round_trips() {
        for key in [
            vec!["for".to_owned()],
            vec!["metadata".to_owned(), "type".to_owned()],
            vec!["app.version".to_owned()],
            vec!["m".to_owned(), "a.b".to_owned(), "c".to_owned()],
        ] {
            assert_eq!(parse_key(&format_key(&key)).unwrap(), key);
        }
    }

    #[test]
    fn fold_is_unicode_and_trims() {
        assert_eq!(fold("  ÉMILE "), "émile");
    }

    #[test]
    fn paths_quote_every_label() {
        assert_eq!(
            json_path(&["source-project".into(), "a b".into()]),
            r#"$."source-project"."a b""#
        );
    }

    #[test]
    fn values_are_scalars_or_list_scalars() {
        let fm = json!({
            "for": ["nic", "Karl", "", ["deep"], {"o": 1}, null],
            "n": 3, "ok": true, "m": {"t": "x"}, "blank": "  ",
        });
        assert_eq!(values_at(&fm, &["for".into()]), vec!["nic", "Karl"]);
        assert_eq!(values_at(&fm, &["n".into()]), vec!["3"]);
        assert_eq!(values_at(&fm, &["ok".into()]), vec!["true"]);
        assert_eq!(values_at(&fm, &["m".into(), "t".into()]), vec!["x"]);
        assert!(values_at(&fm, &["missing".into()]).is_empty());
        assert!(values_at(&fm, &["m".into()]).is_empty());
        assert!(values_at(&fm, &["blank".into()]).is_empty());
    }

    #[test]
    fn counts_keys_and_values_once_per_document() {
        let docs = [
            json!({"kind": "question", "for": "nic", "tags": ["a", "a"]}),
            json!({"kind": "question", "for": "Nic", "metadata": {"type": "x"}}),
            json!({"kind": "answer", "for": ["nic", "nic"],
                   "people": [{"name": "x"}], "app.version": 2, "a=b": 1, "blank": ""}),
        ];
        let keys = count(&docs, None);
        assert_eq!((keys.docs, keys.with_any), (3, 3));
        assert_eq!(
            keys.rows,
            vec![
                ("for".into(), 3),
                ("kind".into(), 3),
                ("\"app.version\"".into(), 1),
                ("metadata.type".into(), 1),
                ("tags".into(), 1),
            ]
        );
        let values = count(&docs, Some(&["for".into()]));
        assert_eq!(values.rows, vec![("nic".into(), 2), ("Nic".into(), 1)]);
        let absent = count(&docs, Some(&["due".into()]));
        assert_eq!((absent.docs, absent.with_any), (3, 0));
    }
}
