//! Saved connections and discovery of AWS CLI profiles.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

use gtk::glib;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Credentials {
    /// A named profile from the AWS CLI configuration (~/.aws).
    Profile { profile: String },
    /// Static access keys entered in the wizard.
    Keys {
        access_key_id: String,
        secret_access_key: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Connection {
    pub id: String,
    pub name: String,
    pub credentials: Credentials,
    #[serde(default)]
    pub region: Option<String>,
    /// Custom endpoint for S3-compatible services (MinIO, R2, …).
    #[serde(default)]
    pub endpoint: Option<String>,
    /// If set, the connection opens this bucket and never leaves it.
    #[serde(default)]
    pub bucket: Option<String>,
    /// Recently visited locations ("s3://bucket/prefix/"), newest first.
    #[serde(default)]
    pub history: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub connections: Vec<Connection>,
    #[serde(default)]
    pub last_connection: Option<String>,
    /// Recently visited local folders, newest first.
    #[serde(default)]
    pub local_history: Vec<String>,
    /// Visible columns of each side ("local", "remote"), by id.
    #[serde(default)]
    pub columns: std::collections::HashMap<String, Vec<String>>,
}

/// How many recent locations are kept.
const HISTORY_SIZE: usize = 15;

/// Puts `location` first in `history`, without duplicates.
pub fn remember(history: &mut Vec<String>, location: &str) {
    history.retain(|l| l != location);
    history.insert(0, location.to_string());
    history.truncate(HISTORY_SIZE);
}

fn config_path() -> PathBuf {
    glib::user_config_dir()
        .join("cubeta")
        .join("connections.json")
}

impl Config {
    pub fn load() -> Self {
        fs::read(config_path())
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default()
    }

    /// Writes the configuration atomically, readable only by the user
    /// because it may contain access keys.
    pub fn save(&self) -> io::Result<()> {
        let path = config_path();
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let data = serde_json::to_vec_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&data)?;
        file.sync_all()?;
        fs::rename(tmp, path)
    }

    pub fn find(&self, id: &str) -> Option<&Connection> {
        self.connections.iter().find(|c| c.id == id)
    }
}

/// Lists the profile names defined in the AWS CLI config and credentials
/// files, honouring `AWS_CONFIG_FILE` and `AWS_SHARED_CREDENTIALS_FILE`.
pub fn aws_profiles() -> Vec<String> {
    let home = glib::home_dir();
    let file = |var: &str, default: &str| {
        std::env::var_os(var)
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".aws").join(default))
    };

    let mut names: Vec<String> = Vec::new();
    for (path, is_config) in [
        (file("AWS_CONFIG_FILE", "config"), true),
        (file("AWS_SHARED_CREDENTIALS_FILE", "credentials"), false),
    ] {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        for line in text.lines() {
            let Some(section) = line
                .trim()
                .strip_prefix('[')
                .and_then(|l| l.strip_suffix(']'))
                .map(str::trim)
            else {
                continue;
            };
            // In the config file profiles are "[profile name]" (except the
            // default one); other sections such as "[sso-session x]" are not
            // profiles.
            let name = if !is_config || section == "default" {
                Some(section)
            } else {
                section.strip_prefix("profile ").map(str::trim)
            };
            if let Some(name) = name
                && !name.is_empty()
                && !names.iter().any(|n| n == name)
            {
                names.push(name.to_string());
            }
        }
    }

    names.sort_by(|a, b| {
        (b == "default")
            .cmp(&(a == "default"))
            .then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
    });
    names
}
