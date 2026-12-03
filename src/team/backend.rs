//! Where team notes live: a small object-store interface and its backends.
//!
//! Every write is conditional on the object's `ETag`, so two people saving
//! the same key cannot silently overwrite each other: the loser gets
//! [`PutError::Conflict`], re-reads, and decides.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// One object as listed: its key and `ETag`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub key: String,
    pub etag: String,
}

/// The condition a write or delete must meet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Condition {
    /// The key must not exist yet.
    Absent,
    /// The key must exist with this `ETag`.
    Matches(String),
}

/// Why a conditional write or delete did not happen.
#[derive(Debug)]
pub enum PutError {
    /// The object is not in the state the condition named.
    Conflict,
    Other(Error),
}

impl From<Error> for PutError {
    fn from(e: Error) -> Self {
        Self::Other(e)
    }
}

/// The operations the team store needs from a backend.
pub trait Backend {
    /// Every object under the store's prefix, keys relative to it.
    ///
    /// # Errors
    /// Returns an error if the store cannot be reached or read.
    fn list(&self) -> Result<Vec<Object>>;

    /// The object's bytes and `ETag`, or `None` when it does not exist.
    ///
    /// # Errors
    /// Returns an error if the store cannot be reached or read.
    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, String)>>;

    /// Write the object if `cond` holds; returns the new `ETag`.
    ///
    /// # Errors
    /// [`PutError::Conflict`] when `cond` does not hold.
    fn put(
        &self,
        key: &str,
        bytes: &[u8],
        cond: &Condition,
    ) -> std::result::Result<String, PutError>;

    /// Delete the object if it still has `etag`.
    ///
    /// # Errors
    /// [`PutError::Conflict`] when the object changed or is gone.
    fn delete(&self, key: &str, etag: &str) -> std::result::Result<(), PutError>;
}

/// A team store in a shared directory (a network mount, a synced folder).
///
/// The `ETag` is the `BLAKE3` of the bytes. The check and the write are not
/// atomic across machines, so two writes in the same instant can both pass;
/// use an object store when that matters.
#[derive(Debug, Clone)]
pub struct DirBackend {
    root: PathBuf,
}

impl DirBackend {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn path(&self, key: &str) -> Result<PathBuf> {
        self.present()?;
        Ok(self.root.join(checked_key(key)?))
    }

    /// A missing directory is an unmounted share or a typo, never an empty
    /// store: treating it as empty would remove every mirrored note, and
    /// writing to it would "share" onto the local disk.
    fn present(&self) -> Result<()> {
        if self.root.is_dir() {
            Ok(())
        } else {
            Err(Error::Other(anyhow::anyhow!(
                "team store directory {} is not there (not mounted?)",
                self.root.display()
            )))
        }
    }

    fn current(&self, key: &str) -> Result<Option<String>> {
        Ok(self.get(key)?.map(|(_, etag)| etag))
    }
}

fn etag_of(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

impl Backend for DirBackend {
    fn list(&self) -> Result<Vec<Object>> {
        self.present()?;
        let mut out = Vec::new();
        walk(&self.root, &self.root, &mut out)?;
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }

    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, String)>> {
        match std::fs::read(self.path(key)?) {
            Ok(bytes) => {
                let etag = etag_of(&bytes);
                Ok(Some((bytes, etag)))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn put(
        &self,
        key: &str,
        bytes: &[u8],
        cond: &Condition,
    ) -> std::result::Result<String, PutError> {
        let path = self.path(key)?;
        let ok = match (cond, self.current(key)?) {
            (Condition::Absent, None) => true,
            (Condition::Matches(want), Some(have)) => *want == have,
            _ => false,
        };
        if !ok {
            return Err(PutError::Conflict);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(Error::from)?;
        }
        write_atomic(&path, bytes).map_err(Error::from)?;
        Ok(etag_of(bytes))
    }

    fn delete(&self, key: &str, etag: &str) -> std::result::Result<(), PutError> {
        if self.current(key)?.as_deref() != Some(etag) {
            return Err(PutError::Conflict);
        }
        std::fs::remove_file(self.path(key)?).map_err(Error::from)?;
        Ok(())
    }
}

fn walk(base: &Path, dir: &Path, out: &mut Vec<Object>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        if entry.file_type()?.is_dir() {
            walk(base, &path, out)?;
        } else if let Ok(rel) = path.strip_prefix(base) {
            out.push(Object {
                key: key_from_rel(rel),
                etag: etag_of(&std::fs::read(&path)?),
            });
        }
    }
    Ok(())
}

/// The key of a file at `rel` under the store or mirror root.
#[must_use]
pub fn key_from_rel(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Write through a temporary file and rename, so a reader never sees half a note.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// A key is relative, `/`-separated, and made of ordinary names: no `..`,
/// no empty or hidden parts. Keys come from other people's machines, so a
/// key that could step outside the mirror is refused, never cleaned up.
///
/// # Errors
/// Returns an error naming the key when it is not of that form.
pub fn checked_key(key: &str) -> Result<&str> {
    let ok = !key.is_empty()
        && !key.contains('\\')
        && key
            .split('/')
            .all(|p| !p.is_empty() && !p.starts_with('.') && p != "..");
    if ok {
        Ok(key)
    } else {
        Err(Error::Other(anyhow::anyhow!(
            "unsafe team store key {key:?}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_that_leave_the_mirror_are_refused() {
        for bad in [
            "",
            "../x.md",
            "a/../../x.md",
            "/abs.md",
            "a//b.md",
            ".hidden/x.md",
            "a\\b.md",
        ] {
            assert!(checked_key(bad).is_err(), "{bad}");
        }
        assert!(checked_key("proj/x.md").is_ok());
        assert!(checked_key("_global/x.md").is_ok());
    }

    #[test]
    fn dir_backend_refuses_stale_writes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let b = DirBackend::new(dir.path());
        let e1 = b
            .put("p/a.md", b"one", &Condition::Absent)
            .map_err(unwrap_put)?;
        assert!(matches!(
            b.put("p/a.md", b"two", &Condition::Absent),
            Err(PutError::Conflict)
        ));
        let e2 = b
            .put("p/a.md", b"two", &Condition::Matches(e1.clone()))
            .map_err(unwrap_put)?;
        assert!(matches!(
            b.put("p/a.md", b"three", &Condition::Matches(e1.clone())),
            Err(PutError::Conflict)
        ));
        assert!(matches!(b.delete("p/a.md", &e1), Err(PutError::Conflict)));
        assert_eq!(
            b.list()?,
            vec![Object {
                key: "p/a.md".into(),
                etag: e2.clone()
            }]
        );
        b.delete("p/a.md", &e2).map_err(unwrap_put)?;
        assert!(b.list()?.is_empty());
        Ok(())
    }

    fn unwrap_put(e: PutError) -> Error {
        match e {
            PutError::Conflict => Error::Other(anyhow::anyhow!("unexpected conflict")),
            PutError::Other(e) => e,
        }
    }
}
