use std::fmt;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use semver::Version;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const POLICY_SCHEMA_VERSION: u8 = 1;
pub const POLICY_PATH_ENV: &str = "DCC_MCP_UPDATE_POLICY_PATH";
pub const POLICY_COMMAND: &str = "dccmcp update policy set auto --yes";
const MAX_POLICY_FILE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum UpdatePolicy {
    #[default]
    Ask,
    Auto,
    Off,
}

impl UpdatePolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Auto => "auto",
            Self::Off => "off",
        }
    }
}

impl fmt::Display for UpdatePolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for UpdatePolicy {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ask" => Ok(Self::Ask),
            "auto" => Ok(Self::Auto),
            "off" => Ok(Self::Off),
            other => Err(format!(
                "invalid update policy `{other}`: expected `ask`, `auto`, or `off`"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PolicyRecord {
    pub schema_version: u8,
    pub policy: UpdatePolicy,
    pub updated_at: u64,
}

#[derive(Debug, Error)]
pub enum PolicyChangeError {
    #[error("setting update policy to `auto` requires `--yes`")]
    ConfirmationRequired,
    #[error(transparent)]
    Storage(#[from] anyhow::Error),
}

pub fn policy_path() -> PathBuf {
    if let Some(explicit) = std::env::var_os(POLICY_PATH_ENV).filter(|v| !v.is_empty()) {
        return PathBuf::from(explicit);
    }
    if let Some(config_dir) = dirs::config_dir() {
        return config_dir
            .join("dcc-mcp")
            .join("dcc-mcp-cli-update-policy.json");
    }
    dirs::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".dcc-mcp")
        .join("dcc-mcp-cli-update-policy.json")
}

pub fn load_record() -> Option<PolicyRecord> {
    load_record_at(&policy_path())
}

pub fn load_record_at(path: &Path) -> Option<PolicyRecord> {
    let file = open_regular_nonblocking(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_POLICY_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_POLICY_FILE_BYTES {
        return None;
    }
    let record: PolicyRecord = serde_json::from_slice(&bytes).ok()?;
    if record.schema_version != POLICY_SCHEMA_VERSION {
        return None;
    }
    Some(record)
}

fn open_regular_nonblocking(path: &Path) -> Option<std::fs::File> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .ok()?
    };
    #[cfg(not(unix))]
    let file = std::fs::File::open(path).ok()?;

    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    Some(file)
}

pub fn load_policy() -> UpdatePolicy {
    load_policy_at(&policy_path())
}

pub fn load_policy_at(path: &Path) -> UpdatePolicy {
    load_record_at(path)
        .map(|record| record.policy)
        .unwrap_or(UpdatePolicy::Ask)
}

pub fn save_policy(policy: UpdatePolicy) -> anyhow::Result<PolicyRecord> {
    save_policy_at(&policy_path(), policy)
}

pub fn save_policy_at(path: &Path, policy: UpdatePolicy) -> anyhow::Result<PolicyRecord> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("update policy path has no parent"))?;
    std::fs::create_dir_all(parent)?;

    let record = PolicyRecord {
        schema_version: POLICY_SCHEMA_VERSION,
        policy,
        updated_at: super::unix_timestamp(),
    };
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut temporary, &record)?;
    temporary.write_all(b"\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        temporary
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    temporary.flush()?;
    temporary.as_file().sync_all()?;
    crate::application::atomic_file::replace(temporary, path)?;
    Ok(record)
}

pub fn set_policy_checked(
    policy: UpdatePolicy,
    yes: bool,
) -> Result<PolicyRecord, PolicyChangeError> {
    set_policy_checked_at(&policy_path(), policy, yes)
}

pub fn set_policy_checked_at(
    path: &Path,
    policy: UpdatePolicy,
    yes: bool,
) -> Result<PolicyRecord, PolicyChangeError> {
    if policy == UpdatePolicy::Auto && !yes {
        return Err(PolicyChangeError::ConfirmationRequired);
    }
    save_policy_at(path, policy).map_err(PolicyChangeError::from)
}

pub fn parse_semver(raw: &str) -> Option<Version> {
    let trimmed = raw.trim();
    Version::parse(trimmed.strip_prefix('v').unwrap_or(trimmed)).ok()
}

/// Same-major guard for automatic updates: strictly newer, identical major,
/// and non-prerelease.
pub fn is_auto_eligible(current: &Version, latest: &Version) -> bool {
    latest.cmp_precedence(current) == std::cmp::Ordering::Greater
        && latest.major == current.major
        && latest.pre.is_empty()
}

pub fn is_auto_eligible_versions(current: &str, latest: &str) -> bool {
    parse_semver(current)
        .zip(parse_semver(latest))
        .is_some_and(|(cur, lat)| is_auto_eligible(&cur, &lat))
}

pub fn is_same_major_versions(current: &str, latest: &str) -> bool {
    parse_semver(current)
        .zip(parse_semver(latest))
        .is_some_and(|(cur, lat)| cur.major == lat.major)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_is_ask_when_missing_or_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing/policy.json");
        assert_eq!(load_policy_at(&path), UpdatePolicy::Ask);
        assert!(load_record_at(&path).is_none());

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{invalid json").unwrap();
        assert_eq!(load_policy_at(&path), UpdatePolicy::Ask);

        std::fs::write(
            &path,
            br#"{"schema_version":99,"policy":"auto","updated_at":123}"#,
        )
        .unwrap();
        assert_eq!(load_policy_at(&path), UpdatePolicy::Ask);
    }

    #[test]
    fn policy_persists_with_schema_v1_and_timestamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dcc-mcp/dcc-mcp-cli-update-policy.json");

        let saved = set_policy_checked_at(&path, UpdatePolicy::Off, false).unwrap();
        assert_eq!(saved.schema_version, 1);
        assert_eq!(saved.policy, UpdatePolicy::Off);
        assert!(saved.updated_at > 0);
        assert_eq!(load_policy_at(&path), UpdatePolicy::Off);

        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["schema_version"], 1);
        assert_eq!(raw["policy"], "off");
        assert_eq!(raw["updated_at"], saved.updated_at);
    }

    #[test]
    fn setting_auto_requires_yes_without_modifying_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");

        let err = set_policy_checked_at(&path, UpdatePolicy::Auto, false).unwrap_err();
        assert!(matches!(err, PolicyChangeError::ConfirmationRequired));
        assert!(!path.exists());
        assert_eq!(load_policy_at(&path), UpdatePolicy::Ask);

        set_policy_checked_at(&path, UpdatePolicy::Off, false).unwrap();
        let err = set_policy_checked_at(&path, UpdatePolicy::Auto, false).unwrap_err();
        assert!(matches!(err, PolicyChangeError::ConfirmationRequired));
        assert_eq!(load_policy_at(&path), UpdatePolicy::Off);

        let saved = set_policy_checked_at(&path, UpdatePolicy::Auto, true).unwrap();
        assert_eq!(saved.policy, UpdatePolicy::Auto);
        assert_eq!(load_policy_at(&path), UpdatePolicy::Auto);
    }

    #[test]
    fn same_major_guard_allows_only_higher_stable_same_major_versions() {
        let v = |s: &str| Version::parse(s).unwrap();
        assert!(is_auto_eligible(&v("0.23.4"), &v("0.23.5")));
        assert!(is_auto_eligible(&v("0.23.4"), &v("0.24.0")));
        assert!(is_auto_eligible(&v("1.2.3"), &v("1.9.0")));

        assert!(!is_auto_eligible(&v("0.23.4"), &v("0.23.4")));
        assert!(!is_auto_eligible(&v("0.23.4"), &v("0.23.3")));
        assert!(!is_auto_eligible(&v("0.23.4"), &v("1.0.0")));
        assert!(!is_auto_eligible(&v("1.2.3"), &v("2.0.0")));
        assert!(!is_auto_eligible(&v("0.23.4"), &v("0.23.5-rc.1")));
        assert!(!is_auto_eligible(&v("1.20.0"), &v("1.20.0+build.1")));
        assert!(!is_auto_eligible(
            &v("1.20.0+build.1"),
            &v("1.20.0+build.2")
        ));

        assert!(is_auto_eligible_versions("v0.23.4", "v0.23.5"));
        assert!(!is_auto_eligible_versions("0.23.4", "1.0.0"));
        assert!(!is_auto_eligible_versions("invalid", "0.23.5"));
    }
}
