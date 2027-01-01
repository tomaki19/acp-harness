//! API keys stored once per server, for every profile that names no key itself.
//!
//! `acp-harness login` writes them and `logout` removes them. A key belongs to
//! one origin (scheme, host and port) and is never looked up for another.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::Config;

const HEADER: &str = "# API keys by server. Written by `acp-harness login`.\n";

/// The stored keys. Has no `Debug`, so that they cannot end up in a log.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    #[serde(default)]
    keys: BTreeMap<String, String>,
}

impl Credentials {
    /// Beside the default configuration file, whichever profile is in use.
    pub fn default_path() -> Option<PathBuf> {
        Config::default_path().map(|path| path.with_file_name("credentials.toml"))
    }

    /// The keys in `path`; none if there is no such file.
    pub fn load(path: &Path) -> Result<Self> {
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
        };
        if metadata.permissions().mode() & 0o077 != 0 {
            bail!(
                "other users may access {}, which holds API keys; run `chmod 600` on it",
                path.display()
            );
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading {}", path.display()))?;
        // The parser's message quotes the line, and with it a key.
        toml::from_str(&raw).map_err(|_| {
            anyhow::anyhow!(
                "{} is not valid; delete it and run `acp-harness login` again",
                path.display()
            )
        })
    }

    /// Replaces the file as a whole. It is never readable by others, not even
    /// while it is written.
    pub fn save(&self, path: &Path) -> Result<()> {
        // Through a link, as dotfile managers use them, instead of over it.
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let folder = path.parent().context("the credentials file has no folder")?;
        std::fs::create_dir_all(folder)
            .with_context(|| format!("creating {}", folder.display()))?;
        let text = format!("{HEADER}{}", toml::to_string(self)?);

        let temporary = folder.join(format!(".credentials-{}.tmp", uuid::Uuid::new_v4()));
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .and_then(|mut file| {
                file.write_all(text.as_bytes())?;
                file.sync_all()
            })
            .and_then(|()| std::fs::rename(&temporary, &path));
        if written.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        written.with_context(|| format!("writing {}", path.display()))
    }

    /// The key for the server of `url`.
    pub fn get(&self, url: &str) -> Option<&str> {
        self.keys.get(&origin(url).ok()?).map(String::as_str)
    }

    pub fn set(&mut self, url: &str, key: &str) -> Result<()> {
        self.keys.insert(origin(url)?, key.to_string());
        Ok(())
    }

    /// Whether there was a key to remove.
    pub fn remove(&mut self, url: &str) -> Result<bool> {
        Ok(self.keys.remove(&origin(url)?).is_some())
    }
}

/// Scheme, host and port of an endpoint, as keys are filed under.
pub fn origin(url: &str) -> Result<String> {
    // The URL is not repeated: a key pasted in its place must not be printed.
    let parsed = url::Url::parse(url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .context("expected a base URL such as https://api.example.com/v1")?;
    Ok(parsed.origin().ascii_serialization())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(url: &str, key: &str) -> Credentials {
        let mut credentials = Credentials::default();
        credentials.set(url, key).unwrap();
        credentials
    }

    #[test]
    fn a_key_is_found_for_its_own_server_only() {
        let stored = stored("https://api.example.com/v1", "KEY");
        for same in ["https://api.example.com/other", "https://API.example.com:443/v1/"] {
            assert_eq!(stored.get(same), Some("KEY"), "{same}");
        }
        for other in [
            "http://api.example.com/v1",
            "https://api.example.com:8443/v1",
            "https://example.com/v1",
            "https://api.example.com.evil.test/v1",
            "https://api.example.com@evil.test/v1",
            "not a url",
            "",
        ] {
            assert_eq!(stored.get(other), None, "{other}");
        }
    }

    #[test]
    fn what_is_not_an_endpoint_is_refused_without_repeating_it() {
        for bad in ["sk-pasted-key", "file:///etc/passwd", "api.mine.test/v1", ""] {
            let error = format!("{:#}", origin(bad).unwrap_err());
            assert!(bad.is_empty() || !error.contains(bad), "{error}");
        }
    }

    #[test]
    fn keys_are_kept_in_a_private_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/credentials.toml");
        assert!(Credentials::load(&path).unwrap().keys.is_empty());

        stored("https://a.test/v1", "KEY-A").save(&path).unwrap();
        let mut both = Credentials::load(&path).unwrap();
        both.set("http://localhost:1/v1", "KEY-B").unwrap();
        both.save(&path).unwrap();

        let mut read = Credentials::load(&path).unwrap();
        assert_eq!(read.get("https://a.test"), Some("KEY-A"));
        assert_eq!(read.get("http://localhost:1"), Some("KEY-B"));
        assert!(read.remove("https://a.test/x").unwrap());
        assert!(!read.remove("https://a.test/x").unwrap());

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // No temporary file is left.
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn a_linked_file_stays_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("real.toml"), dir.path().join("credentials.toml"));
        stored("https://a.test", "KEY-A").save(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        stored("https://a.test", "KEY-B").save(&link).unwrap();
        assert!(link.is_symlink());
        assert_eq!(Credentials::load(&real).unwrap().get("https://a.test"), Some("KEY-B"));
    }

    #[test]
    fn an_exposed_or_broken_file_is_refused_without_showing_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.toml");
        let refused = |mode: u32| {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            format!("{:#}", Credentials::load(&path).err().expect("refused"))
        };
        std::fs::write(&path, "[keys]\n\"https://a.test\" = SECRET").unwrap();
        for mode in [0o640, 0o604, 0o620] {
            assert!(refused(mode).contains("chmod 600"));
        }
        let error = refused(0o600);
        assert!(error.contains("not valid") && !error.contains("SECRET"), "{error}");
    }
}
