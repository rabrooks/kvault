//! The team store in an S3-compatible bucket (AWS, R2, `MinIO`, GCS interop).
//!
//! Requests are presigned with `rusty-s3` and sent with blocking `ureq`, so
//! the binary needs no async runtime. Writes use `If-None-Match: *` to
//! create and `If-Match: <etag>` to replace or delete; a refused condition
//! (412, or 409 when S3 sees two conditional writes at once) is a conflict.
//!
//! Credentials, first found wins: `AWS_ACCESS_KEY_ID` and friends (unless a
//! profile is configured); the profile's keys in `~/.aws/credentials`; then
//! `aws configure export-credentials`, which covers SSO and every other
//! provider the AWS CLI knows.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use rusty_s3::actions::{DeleteObject, GetObject, ListObjectsV2, PutObject};
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};

use super::backend::{Backend, Condition, Object, PutError};
use crate::config::TeamConfig;
use crate::error::{Error, Result};

/// How long a presigned request stays valid; it is sent at once.
const SIGN_FOR: Duration = Duration::from_mins(5);
/// Whole-request timeout; a session-start sync must not hang.
const TIMEOUT: Duration = Duration::from_secs(20);

pub struct S3Backend {
    bucket: Bucket,
    credentials: Credentials,
    /// Key prefix inside the bucket, empty or ending in `/`.
    prefix: String,
    agent: ureq::Agent,
}

fn err(msg: impl std::fmt::Display) -> Error {
    Error::Other(anyhow::anyhow!("team store: {msg}"))
}

impl S3Backend {
    /// # Errors
    /// Returns an error if the bucket is not set, the endpoint is not a
    /// valid URL, or no credentials can be found.
    pub fn new(team: &TeamConfig) -> Result<Self> {
        let name = team
            .bucket
            .clone()
            .filter(|b| !b.is_empty())
            .ok_or_else(|| err("`bucket` is not set in [team]"))?;
        let profile = team
            .profile
            .clone()
            .or_else(|| std::env::var("AWS_PROFILE").ok())
            .unwrap_or_else(|| "default".to_owned());
        let region = team
            .region
            .clone()
            .or_else(|| std::env::var("AWS_REGION").ok())
            .or_else(|| std::env::var("AWS_DEFAULT_REGION").ok())
            .or_else(|| {
                profile_value(
                    aws_config_file().as_ref(),
                    &format!("profile {profile}"),
                    "region",
                )
            })
            .or_else(|| {
                (profile == "default")
                    .then(|| profile_value(aws_config_file().as_ref(), "default", "region"))
                    .flatten()
            })
            .unwrap_or_else(|| "us-east-1".to_owned());
        let (endpoint, style) = match &team.endpoint {
            Some(e) => (
                e.clone(),
                if team.virtual_host {
                    UrlStyle::VirtualHost
                } else {
                    UrlStyle::Path
                },
            ),
            // A dotted bucket name is not covered by the wildcard
            // certificate as a host name: address it by path, as the SDKs do.
            None => (
                format!("https://s3.{region}.amazonaws.com"),
                if name.contains('.') {
                    UrlStyle::Path
                } else {
                    UrlStyle::VirtualHost
                },
            ),
        };
        let endpoint = endpoint
            .parse()
            .map_err(|e| err(format!("endpoint {endpoint}: {e}")))?;
        let bucket = Bucket::new(endpoint, style, name, region).map_err(err)?;
        let credentials = credentials(team.profile.is_some(), &profile)?;
        let prefix = match team.prefix.trim_matches('/') {
            "" => String::new(),
            p => format!("{p}/"),
        };
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(TIMEOUT))
            .build()
            .into();
        Ok(Self {
            bucket,
            credentials,
            prefix,
            agent,
        })
    }

    /// `bucket/prefix`, for errors about the whole store.
    fn place(&self) -> String {
        format!("{}/{}", self.bucket.name(), self.prefix)
    }

    fn full(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }
}

/// S3 quotes `ETag`s; kvault stores them bare and quotes them on the wire.
fn bare(etag: &str) -> String {
    etag.trim()
        .trim_start_matches("W/")
        .trim_matches('"')
        .to_owned()
}

fn quoted(etag: &str) -> String {
    format!("\"{etag}\"")
}

fn header_etag(resp: &ureq::http::Response<ureq::Body>) -> Option<String> {
    resp.headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(bare)
}

fn failure(op: &str, key: &str, mut resp: ureq::http::Response<ureq::Body>) -> Error {
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    let code = between(&body, "<Code>", "</Code>").unwrap_or("");
    let message = between(&body, "<Message>", "</Message>").unwrap_or("");
    err(format!("{op} {key}: HTTP {status} {code} {message}").trim_end())
}

fn between<'a>(s: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = s.find(open)? + open.len();
    let len = s[start..].find(close)?;
    Some(&s[start..start + len])
}

fn transport(op: &str, key: &str, e: &ureq::Error) -> Error {
    err(format!("{op} {key}: {e}"))
}

impl Backend for S3Backend {
    fn list(&self) -> Result<Vec<Object>> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut action = ListObjectsV2::new(&self.bucket, Some(&self.credentials));
            if !self.prefix.is_empty() {
                action.with_prefix(self.prefix.as_str());
            }
            if let Some(t) = &token {
                action.with_continuation_token(t.as_str());
            }
            let url = action.sign(SIGN_FOR);
            let mut resp = self
                .agent
                .get(url.as_str())
                .call()
                .map_err(|e| transport("list", &self.place(), &e))?;
            if resp.status().as_u16() != 200 {
                return Err(failure("list", &self.place(), resp));
            }
            let body = resp
                .body_mut()
                .read_to_string()
                .map_err(|e| transport("list", &self.place(), &e))?;
            let parsed = ListObjectsV2::parse_response(&body).map_err(err)?;
            for c in parsed.contents {
                if let (Some(key), Some(etag)) = (c.key.strip_prefix(&self.prefix), c.etag) {
                    out.push(Object {
                        key: key.to_owned(),
                        etag: bare(&etag),
                    });
                }
            }
            match parsed.next_continuation_token {
                Some(t) => token = Some(t),
                None => break,
            }
        }
        Ok(out)
    }

    fn get(&self, key: &str) -> Result<Option<(Vec<u8>, String)>> {
        let full = self.full(key);
        let url = GetObject::new(&self.bucket, Some(&self.credentials), &full).sign(SIGN_FOR);
        let mut resp = self
            .agent
            .get(url.as_str())
            .call()
            .map_err(|e| transport("get", key, &e))?;
        match resp.status().as_u16() {
            200 => {
                let etag = header_etag(&resp).unwrap_or_default();
                let bytes = resp
                    .body_mut()
                    .read_to_vec()
                    .map_err(|e| transport("get", key, &e))?;
                Ok(Some((bytes, etag)))
            }
            404 => Ok(None),
            _ => Err(failure("get", key, resp)),
        }
    }

    fn put(
        &self,
        key: &str,
        bytes: &[u8],
        cond: &Condition,
    ) -> std::result::Result<String, PutError> {
        let full = self.full(key);
        let mut action = PutObject::new(&self.bucket, Some(&self.credentials), &full);
        let (name, value) = match cond {
            Condition::Absent => ("if-none-match", "*".to_owned()),
            Condition::Matches(etag) => ("if-match", quoted(etag)),
        };
        action.headers_mut().insert(name, value.clone());
        action
            .headers_mut()
            .insert("content-type", "text/markdown; charset=utf-8");
        let url = action.sign(SIGN_FOR);
        let resp = self
            .agent
            .put(url.as_str())
            .header(name, &value)
            .header("content-type", "text/markdown; charset=utf-8")
            .send(bytes)
            .map_err(|e| transport("put", key, &e))?;
        match resp.status().as_u16() {
            200 => Ok(header_etag(&resp).unwrap_or_default()),
            409 | 412 => Err(PutError::Conflict),
            // Replacing a key that is gone: the condition cannot hold.
            404 if matches!(cond, Condition::Matches(_)) => Err(PutError::Conflict),
            _ => Err(failure("put", key, resp).into()),
        }
    }

    fn delete(&self, key: &str, etag: &str) -> std::result::Result<(), PutError> {
        let full = self.full(key);
        let mut action = DeleteObject::new(&self.bucket, Some(&self.credentials), &full);
        action.headers_mut().insert("if-match", quoted(etag));
        let url = action.sign(SIGN_FOR);
        let resp = self
            .agent
            .delete(url.as_str())
            .header("if-match", &quoted(etag))
            .call()
            .map_err(|e| transport("delete", key, &e))?;
        match resp.status().as_u16() {
            200 | 204 => Ok(()),
            404 | 409 | 412 => Err(PutError::Conflict),
            _ => Err(failure("delete", key, resp).into()),
        }
    }
}

fn credentials(profile_configured: bool, profile: &str) -> Result<Credentials> {
    if !profile_configured && let Some(c) = Credentials::from_env() {
        return Ok(c);
    }
    let file = std::env::var_os("AWS_SHARED_CREDENTIALS_FILE")
        .map(PathBuf::from)
        .or_else(|| home().map(|h| h.join(".aws/credentials")));
    if let Some(file) = file {
        let key = profile_value(Some(&file), profile, "aws_access_key_id");
        let secret = profile_value(Some(&file), profile, "aws_secret_access_key");
        if let (Some(key), Some(secret)) = (key, secret) {
            return Ok(
                match profile_value(Some(&file), profile, "aws_session_token") {
                    Some(token) => Credentials::new_with_token(key, secret, token),
                    None => Credentials::new(key, secret),
                },
            );
        }
    }
    export_credentials(profile)
}

/// Ask the AWS CLI, which resolves SSO, `credential_process`, assumed roles
/// and the rest.
fn export_credentials(profile: &str) -> Result<Credentials> {
    let out = Command::new("aws")
        .args(["configure", "export-credentials", "--format", "process", "--profile", profile])
        .output()
        .map_err(|e| {
            err(format!(
                "no AWS credentials for profile {profile} (env, ~/.aws/credentials), and the aws CLI could not run: {e}"
            ))
        })?;
    if !out.status.success() {
        return Err(err(format!(
            "no AWS credentials for profile {profile}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(err)?;
    let field = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_owned);
    match (field("AccessKeyId"), field("SecretAccessKey")) {
        (Some(key), Some(secret)) => Ok(match field("SessionToken") {
            Some(token) => Credentials::new_with_token(key, secret, token),
            None => Credentials::new(key, secret),
        }),
        _ => Err(err("aws configure export-credentials returned no keys")),
    }
}

fn home() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf())
}

fn aws_config_file() -> Option<PathBuf> {
    std::env::var_os("AWS_CONFIG_FILE")
        .map(PathBuf::from)
        .or_else(|| home().map(|h| h.join(".aws/config")))
}

/// One value from an AWS ini file section.
fn profile_value(file: Option<&PathBuf>, section: &str, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(file?).ok()?;
    ini_sections(&text).remove(section)?.remove(key)
}

fn ini_sections(text: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            current = Some(name.trim().to_owned());
        } else if let (Some(section), Some((k, v))) = (&current, line.split_once('=')) {
            out.entry(section.clone())
                .or_default()
                .insert(k.trim().to_owned(), v.trim().to_owned());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ini_reads_profiles() {
        let s = ini_sections(
            "[default]\naws_access_key_id = A\n# c\n[profile work]\nregion=eu-west-1\n",
        );
        assert_eq!(s["default"]["aws_access_key_id"], "A");
        assert_eq!(s["profile work"]["region"], "eu-west-1");
    }

    #[test]
    fn etags_are_stored_bare() {
        assert_eq!(bare("\"abc\""), "abc");
        assert_eq!(bare("W/\"abc\""), "abc");
        assert_eq!(quoted("abc"), "\"abc\"");
    }

    #[test]
    fn s3_error_body_is_summarized() {
        let b = "<Error><Code>AccessDenied</Code><Message>no</Message></Error>";
        assert_eq!(between(b, "<Code>", "</Code>"), Some("AccessDenied"));
    }
}
