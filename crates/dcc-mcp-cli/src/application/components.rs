//! Installation boundary for independently released companion executables.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use flate2::read::GzDecoder;
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::TempDir;

mod legacy;
pub mod verified_local;

const MANIFEST_SCHEMA_VERSION: u64 = 1;
const AGENT_BUDDY_BINARY: &str = "agent-buddy-daemon";
const MAX_MANIFEST_BYTES: usize = 256 * 1024;
const MAX_ARCHIVE_BYTES: usize = 1024 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentKind {
    DccCua,
    DccBuddy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComponentSpec {
    pub kind: ComponentKind,
    pub name: &'static str,
    pub official_releases: &'static str,
    pub archive_prefix: &'static str,
    pub manifest_prefix: &'static str,
    pub binary_stem: &'static str,
    pub unix_executables: &'static [&'static str],
    pub supports_legacy_migration: bool,
}

impl ComponentSpec {
    pub fn from_name(name: &str) -> anyhow::Result<Self> {
        match name {
            "dcc-cua" => Ok(Self::dcc_cua()),
            "dcc-buddy" | "agent-buddy" => Ok(Self::dcc_buddy()),
            _ => bail!("unsupported companion component: {name}"),
        }
    }

    #[must_use]
    pub const fn dcc_cua() -> Self {
        Self {
            kind: ComponentKind::DccCua,
            name: "dcc-cua",
            official_releases: "https://github.com/dcc-mcp/dcc-cua/releases",
            archive_prefix: "dcc-cua",
            manifest_prefix: "dcc-cua",
            binary_stem: "dcc-cua",
            unix_executables: &["dcc-cua", "dcc-cua-background"],
            supports_legacy_migration: true,
        }
    }

    #[must_use]
    pub const fn dcc_buddy() -> Self {
        Self {
            kind: ComponentKind::DccBuddy,
            name: "dcc-buddy",
            official_releases: "https://github.com/dcc-mcp/dcc-buddy/releases",
            archive_prefix: "dcc-buddy",
            manifest_prefix: "dcc-buddy",
            binary_stem: "dcc-buddy-daemon",
            unix_executables: &["dcc-buddy-daemon", "dcc-buddy"],
            supports_legacy_migration: false,
        }
    }

    #[must_use]
    pub fn component_file_name(self) -> &'static str {
        if cfg!(windows) {
            match self.kind {
                ComponentKind::DccCua => "dcc-cua.exe",
                ComponentKind::DccBuddy => "dcc-buddy-daemon.exe",
            }
        } else {
            self.binary_stem
        }
    }

    #[must_use]
    pub fn executable_for_target(self, target: &str) -> &'static str {
        if target.ends_with("windows-msvc") {
            match self.kind {
                ComponentKind::DccCua => "dcc-cua.exe",
                ComponentKind::DccBuddy => "dcc-buddy-daemon.exe",
            }
        } else {
            self.binary_stem
        }
    }

    #[must_use]
    pub fn manifest_file_name(self, target: &str) -> String {
        format!("{}-install-manifest-{target}.json", self.manifest_prefix)
    }

    #[must_use]
    pub fn asset_name(self, version: &Version, target: &str, extension: &str) -> String {
        format!("{}-{version}-{target}.{extension}", self.archive_prefix)
    }

    #[must_use]
    pub fn is_unix_executable(self, path: &str) -> bool {
        self.unix_executables.contains(&path)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InstallManifest {
    pub schema_version: u64,
    pub name: String,
    pub version: String,
    pub target: String,
    pub asset: InstallAsset,
    pub install: InstallPlan,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InstallAsset {
    pub name: String,
    pub url: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InstallPlan {
    pub directories: Vec<String>,
    pub files: Vec<InstallFile>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InstallFile {
    pub path: String,
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub struct ComponentService {
    client: reqwest::Client,
    spec: ComponentSpec,
    current_exe: PathBuf,
    target: &'static str,
}

impl ComponentService {
    /// Bind to the running executable.
    ///
    /// The path is resolved through [`crate::application::current_exe`] so a
    /// symlinked launch (WinGet portable `Links`, a Homebrew-style shim)
    /// places components beside the real binary instead of beside the link.
    pub fn for_current_process(component: &str) -> anyhow::Result<Self> {
        let spec = ComponentSpec::from_name(component)?;
        Self::new(
            spec.name,
            crate::application::current_exe::current_exe()?,
            current_target(spec)?,
        )
    }

    pub fn new(
        component: &str,
        current_exe: PathBuf,
        target: &'static str,
    ) -> anyhow::Result<Self> {
        let spec = ComponentSpec::from_name(component)?;
        Self::for_spec(spec, current_exe, target)
    }

    pub fn for_spec(
        spec: ComponentSpec,
        current_exe: PathBuf,
        target: &'static str,
    ) -> anyhow::Result<Self> {
        validate_target(spec, target)?;
        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(60))
                .build()?,
            spec,
            current_exe,
            target,
        })
    }

    pub fn status(&self) -> anyhow::Result<Value> {
        let mut path = self.component_path()?;
        // Prefer the managed component path when both names are installed.
        if !path.is_file() && self.spec.kind == ComponentKind::DccBuddy {
            let canonical = path.with_file_name(format!(
                "{AGENT_BUDDY_BINARY}{}",
                std::env::consts::EXE_SUFFIX
            ));
            if canonical.is_file() {
                path = canonical;
            }
        }
        if !path.is_file() {
            return Ok(json!({
                "schema_version": 1,
                "component": self.spec.name,
                "status": "missing",
                "target": self.target,
                "path": path,
            }));
        }
        let observed = read_runtime_manifest(self.spec, &path).and_then(|bytes| {
            validate_runtime_manifest(self.spec, &bytes, RuntimeProbe::Installed)
        });
        match observed {
            Ok(version) => Ok(json!({
                "schema_version": 1,
                "component": self.spec.name,
                "status": "ready",
                "target": self.target,
                "version": version,
                "path": path,
            })),
            Err(error) => Ok(json!({
                "schema_version": 1,
                "component": self.spec.name,
                "status": "incompatible",
                "target": self.target,
                "path": path,
                "message": error.to_string(),
            })),
        }
    }

    /// Compare the installed component with its official stable manifest.
    pub async fn check_update(&self) -> anyhow::Result<Value> {
        let status = self.status()?;
        let manifest = tokio::time::timeout(Duration::from_secs(6), self.fetch_manifest(None))
            .await
            .context("Timed out checking the official companion version")??;
        component_update_status(status, &manifest.version, self.spec.name)
    }

    async fn fetch_manifest(
        &self,
        requested_version: Option<&str>,
    ) -> anyhow::Result<InstallManifest> {
        let name = self.spec.name;
        let manifest_url = manifest_url(self.spec, self.target, requested_version)?;
        let manifest_bytes =
            download_bounded(&self.client, &manifest_url, MAX_MANIFEST_BYTES).await?;
        let manifest: InstallManifest = serde_json::from_slice(&manifest_bytes)
            .with_context(|| format!("official {name} install manifest is invalid JSON"))?;
        validate_install_manifest(self.spec, &manifest, self.target, requested_version)?;
        Ok(manifest)
    }

    pub async fn ensure(&self, requested_version: Option<&str>) -> anyhow::Result<Value> {
        let name = self.spec.name;
        let manifest = self.fetch_manifest(requested_version).await?;

        let install_dir = self
            .current_exe
            .parent()
            .context("dcc-mcp-cli executable has no parent directory")?;
        if verify_extracted_install_plan(self.spec, install_dir, &manifest.install).is_ok()
            && package_executables_ready(self.spec, install_dir, &manifest.install)?
            && let Ok(status) = self.status()
            && status["status"] == "ready"
            && status["version"] == manifest.version
            && reconcile_existing_package(self.spec, install_dir, &manifest.install, || {
                self.install_package(install_dir, &manifest, None)
            })?
        {
            return Ok(json!({
                "schema_version": 1,
                "component": name,
                "status": "existing",
                "target": self.target,
                "version": manifest.version,
                "path": self.component_path()?,
            }));
        }

        let legacy_digest = if self.spec.supports_legacy_migration {
            legacy::verified_foreground_digest(&self.client, install_dir, self.target, &manifest)
                .await?
        } else {
            None
        };

        let archive =
            download_bounded(&self.client, &manifest.asset.url, MAX_ARCHIVE_BYTES).await?;
        let transaction =
            TempDir::new().with_context(|| format!("cannot create {name} install transaction"))?;
        let archive_path = transaction.path().join(&manifest.asset.name);
        std::fs::write(&archive_path, &archive)?;
        let actual_sha = dcc_mcp_updater::sha256_file(&archive_path)?;
        if actual_sha != manifest.asset.sha256 {
            bail!(
                "{name} archive SHA-256 mismatch: expected {}, got {actual_sha}",
                manifest.asset.sha256
            );
        }

        let extracted = transaction.path().join("extracted");
        std::fs::create_dir(&extracted)?;
        extract_archive(self.spec, &archive_path, &extracted)?;
        verify_extracted_install_plan(self.spec, &extracted, &manifest.install)?;
        prepare_package_executables(self.spec, &extracted, &manifest.install)?;
        let candidate = extracted.join(self.spec.component_file_name());
        let candidate_version = validate_candidate(self.spec, &candidate, Some(&manifest.version))?;
        self.install_package(&extracted, &manifest, legacy_digest.as_deref())?;
        let installed = self.component_path()?;

        Ok(json!({
            "schema_version": 1,
            "component": name,
            "status": "installed",
            "target": self.target,
            "version": candidate_version,
            "path": installed,
            "archive_sha256": manifest.asset.sha256,
        }))
    }

    fn install_package(
        &self,
        source: &Path,
        manifest: &InstallManifest,
        legacy_digest: Option<&str>,
    ) -> anyhow::Result<()> {
        let component_file = self.spec.component_file_name();
        let mut files = package_files(&manifest.install);
        // Publish the foreground entry point after its background runtime and assets.
        files.sort_by_key(|file| file.path == component_file);
        dcc_mcp_updater::install_verified_package(
            "dcc-mcp-cli",
            &self.current_exe,
            dcc_mcp_updater::PackageIdentity {
                name: self.spec.name,
                version: &manifest.version,
                verified_legacy_foreground: legacy_digest.map(|sha256| {
                    dcc_mcp_updater::PackageFile {
                        path: component_file,
                        sha256,
                    }
                }),
            },
            source,
            &manifest.install.directories,
            &files,
            |root| {
                validate_candidate(
                    self.spec,
                    &root.join(component_file),
                    Some(&manifest.version),
                )
                .map(|_| ())
                .map_err(|error| dcc_mcp_updater::UpdateError::Stage(error.to_string()))
            },
        )?;
        Ok(())
    }

    fn component_path(&self) -> anyhow::Result<PathBuf> {
        Ok(self
            .current_exe
            .parent()
            .context("dcc-mcp-cli executable has no parent directory")?
            .join(self.spec.component_file_name()))
    }
}

fn component_update_status(
    mut status: Value,
    latest: &str,
    component: &str,
) -> anyhow::Result<Value> {
    let latest = Version::parse(latest)?;
    let current = status["version"].as_str().map(Version::parse).transpose()?;
    // Semantic-version precedence ignores build metadata. Two versions that
    // differ only in metadata are the same release, not an upgrade.
    let update_available = current
        .as_ref()
        .is_some_and(|version| version.cmp_precedence(&latest) == Ordering::Less);
    let install_recommended = current.is_none() || update_available;
    let update_command =
        install_recommended.then(|| format!("dccmcp components ensure {component} --yes"));
    status["latest_version"] = json!(latest.to_string());
    status["update_available"] = json!(update_available);
    status["update_command"] = json!(update_command);
    Ok(status)
}

#[cfg(test)]
mod update_status_contract {
    use super::*;

    #[test]
    fn guidance_tracks_installed_versions_and_missing_components() {
        let old =
            component_update_status(json!({"version":"1.2.0"}), "1.3.0", "dcc-buddy").unwrap();
        assert_eq!(old["update_available"], true);
        assert_eq!(
            old["update_command"],
            "dccmcp components ensure dcc-buddy --yes"
        );
        let new =
            component_update_status(json!({"version":"1.4.0"}), "1.3.0", "dcc-buddy").unwrap();
        assert_eq!(new["update_available"], false);
        assert!(new["update_command"].is_null());
        let missing =
            component_update_status(json!({"status":"missing"}), "1.3.0", "dcc-cua").unwrap();
        assert_eq!(missing["status"], "missing");
        assert_eq!(
            missing["update_command"],
            "dccmcp components ensure dcc-cua --yes"
        );
    }

    #[test]
    fn build_metadata_does_not_trigger_an_update() {
        // Build metadata is ignored by semver precedence, so a version that
        // differs only in metadata must not be reported as an upgrade.
        let same_release = component_update_status(
            json!({"version":"1.3.0+build.7"}),
            "1.3.0+build.1",
            "dcc-cua",
        )
        .unwrap();
        assert_eq!(same_release["update_available"], false);
        assert!(same_release["update_command"].is_null());

        // A genuine lower precedence with metadata must still be detected.
        let older = component_update_status(json!({"version":"1.2.9+build.7"}), "1.3.0", "dcc-cua")
            .unwrap();
        assert_eq!(older["update_available"], true);
    }
}

pub fn manifest_url(
    spec: ComponentSpec,
    target: &str,
    requested_version: Option<&str>,
) -> anyhow::Result<String> {
    validate_target(spec, target)?;
    let file_name = spec.manifest_file_name(target);
    let releases = spec.official_releases;
    match requested_version {
        Some(raw) => {
            let version = parse_stable_version(spec, raw)?;
            Ok(format!("{releases}/download/v{version}/{file_name}"))
        }
        None => Ok(format!("{releases}/latest/download/{file_name}")),
    }
}

pub fn validate_install_manifest(
    spec: ComponentSpec,
    manifest: &InstallManifest,
    expected_target: &str,
    requested_version: Option<&str>,
) -> anyhow::Result<()> {
    let name = spec.name;
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION || manifest.name != name {
        bail!("official {name} install manifest has an unsupported identity");
    }
    validate_target(spec, expected_target)?;
    if manifest.target != expected_target {
        bail!("official {name} install manifest target does not match this CLI");
    }
    let version = parse_stable_version(spec, &manifest.version)?;
    if version.to_string() != manifest.version {
        bail!("official {name} install manifest version is not canonical");
    }
    if let Some(requested) = requested_version
        && parse_stable_version(spec, requested)? != version
    {
        bail!("official {name} install manifest version does not match the requested version");
    }
    let extension = archive_extension(spec, expected_target)?;
    let expected_name = spec.asset_name(&version, expected_target, extension);
    if manifest.asset.name != expected_name {
        bail!("official {name} install manifest asset name is invalid");
    }
    let expected_url = format!(
        "{}/download/v{version}/{expected_name}",
        spec.official_releases
    );
    if manifest.asset.url != expected_url {
        bail!("official {name} install manifest contains a non-official asset URL");
    }
    validate_sha256(spec, &manifest.asset.sha256, "asset")?;
    validate_install_plan(spec, &manifest.install)?;
    let executable = spec.executable_for_target(expected_target);
    if !manifest
        .install
        .files
        .iter()
        .any(|file| file.path == executable)
    {
        bail!("official {name} install manifest does not declare its executable");
    }
    Ok(())
}

fn validate_install_plan(spec: ComponentSpec, plan: &InstallPlan) -> anyhow::Result<()> {
    let name = spec.name;
    dcc_mcp_updater::validate_package_paths(&plan.directories, &package_files(plan))?;
    if plan.files.is_empty() {
        bail!("official {name} install manifest has an empty install plan");
    }
    let mut paths = BTreeSet::new();
    for directory in &plan.directories {
        validate_install_path(spec, directory)?;
        if !paths.insert(directory.as_str()) {
            bail!("official {name} install manifest contains a duplicate install path");
        }
    }
    for file in &plan.files {
        validate_install_path(spec, &file.path)?;
        if !paths.insert(file.path.as_str()) {
            bail!("official {name} install manifest contains a duplicate install path");
        }
        validate_sha256(spec, &file.sha256, "install file")?;
    }
    Ok(())
}

fn validate_install_path(spec: ComponentSpec, path: &str) -> anyhow::Result<()> {
    let name = spec.name;
    if path.contains('\\') || path.split('/').any(|part| part.is_empty()) {
        bail!("official {name} install manifest contains an unsafe install path");
    }
    validate_relative_path(spec, Path::new(path)).with_context(|| {
        format!("official {name} install manifest contains an unsafe install path")
    })
}

fn validate_sha256(spec: ComponentSpec, value: &str, subject: &str) -> anyhow::Result<()> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        bail!(
            "official {} install manifest contains an invalid {subject} SHA-256",
            spec.name
        );
    }
    Ok(())
}

fn verify_extracted_install_plan(
    spec: ComponentSpec,
    root: &Path,
    plan: &InstallPlan,
) -> anyhow::Result<()> {
    let name = spec.name;
    for directory in &plan.directories {
        if !is_real_package_path(spec, root, directory, true)? {
            bail!("{name} archive is missing a declared install directory");
        }
    }
    for file in &plan.files {
        let path = root.join(&file.path);
        if !is_real_package_path(spec, root, &file.path, false)? {
            bail!("{name} archive is missing a declared install file");
        }
        if dcc_mcp_updater::sha256_file(&path)? != file.sha256 {
            bail!("{name} archive install file SHA-256 mismatch");
        }
    }
    Ok(())
}

fn package_files(plan: &InstallPlan) -> Vec<dcc_mcp_updater::PackageFile<'_>> {
    plan.files
        .iter()
        .map(|file| dcc_mcp_updater::PackageFile {
            path: &file.path,
            sha256: &file.sha256,
        })
        .collect()
}

fn is_real_package_path(
    spec: ComponentSpec,
    root: &Path,
    relative: &str,
    directory: bool,
) -> anyhow::Result<bool> {
    validate_install_path(spec, relative)?;
    let mut path = root.to_path_buf();
    let mut components = Path::new(relative).components().peekable();
    while let Some(component) = components.next() {
        path.push(component);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        if components.peek().is_some() || directory {
            if !metadata.file_type().is_dir() {
                return Ok(false);
            }
        } else if !metadata.file_type().is_file() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn prepare_package_executables(
    spec: ComponentSpec,
    root: &Path,
    plan: &InstallPlan,
) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // The install manifest has no mode field. Only the known runtime
        // entry points are executable; assets and configuration remain data.
        for file in &plan.files {
            if spec.is_unix_executable(&file.path) {
                std::fs::set_permissions(
                    root.join(&file.path),
                    std::fs::Permissions::from_mode(0o755),
                )?;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (spec, root, plan);
    Ok(())
}

fn reconcile_existing_package(
    spec: ComponentSpec,
    root: &Path,
    plan: &InstallPlan,
    reconcile: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<bool> {
    // Enter the shared transaction even for a complete legacy installation.
    // Recovery of an uncommitted upgrade can restore old files in this same
    // directory, invalidating the fast path's source. Continue with a fresh
    // verified archive in that case; a receipt/ownership error with an intact
    // current plan must still fail closed rather than report `existing`.
    match reconcile() {
        Ok(()) => Ok(true),
        Err(_) if verify_extracted_install_plan(spec, root, plan).is_err() => Ok(false),
        Err(error) => Err(error),
    }
}

fn package_executables_ready(
    spec: ComponentSpec,
    root: &Path,
    plan: &InstallPlan,
) -> anyhow::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for file in &plan.files {
            if spec.is_unix_executable(&file.path)
                && std::fs::metadata(root.join(&file.path))?
                    .permissions()
                    .mode()
                    & 0o111
                    == 0
            {
                return Ok(false);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (spec, root, plan);
    Ok(true)
}

fn parse_stable_version(spec: ComponentSpec, raw: &str) -> anyhow::Result<Version> {
    let name = spec.name;
    let value = raw.strip_prefix('v').unwrap_or(raw);
    let version = Version::parse(value)
        .with_context(|| format!("{name} version is not valid semantic versioning"))?;
    if !version.pre.is_empty() {
        bail!("{name} install manifests must reference a stable release");
    }
    Ok(version)
}

fn current_target(spec: ComponentSpec) -> anyhow::Result<&'static str> {
    current_target_impl().with_context(|| {
        format!(
            "{} companion installation is unsupported on this target",
            spec.name
        )
    })
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
fn current_target_impl() -> Option<&'static str> {
    Some("x86_64-pc-windows-msvc")
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn current_target_impl() -> Option<&'static str> {
    Some("x86_64-unknown-linux-gnu")
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn current_target_impl() -> Option<&'static str> {
    Some("aarch64-apple-darwin")
}

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
fn current_target_impl() -> Option<&'static str> {
    Some("x86_64-apple-darwin")
}

#[cfg(not(any(
    all(target_os = "windows", target_arch = "x86_64"),
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "macos", target_arch = "x86_64")
)))]
fn current_target_impl() -> Option<&'static str> {
    None
}

fn validate_target(spec: ComponentSpec, target: &str) -> anyhow::Result<()> {
    if !matches!(
        target,
        "x86_64-pc-windows-msvc"
            | "x86_64-unknown-linux-gnu"
            | "aarch64-apple-darwin"
            | "x86_64-apple-darwin"
    ) {
        bail!("unsupported {} release target: {target}", spec.name);
    }
    Ok(())
}

fn archive_extension(spec: ComponentSpec, target: &str) -> anyhow::Result<&'static str> {
    validate_target(spec, target)?;
    Ok(if target.ends_with("windows-msvc") {
        "zip"
    } else {
        "tar.gz"
    })
}

async fn download_bounded(
    client: &reqwest::Client,
    url: &str,
    max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    let mut response = client
        .get(url)
        .header(
            reqwest::header::ACCEPT,
            "application/octet-stream, application/json",
        )
        // GitHub release assets and their `latest` manifests are immutable
        // after publication, but enterprise proxies may cache an earlier
        // object at the same URL. The SHA gate must compare fresh bytes with
        // the fresh signed manifest instead of accepting a stale cache entry.
        .header(
            reqwest::header::CACHE_CONTROL,
            "no-cache, no-store, max-age=0",
        )
        .header(reqwest::header::PRAGMA, "no-cache")
        .send()
        .await?
        .error_for_status()?;
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        bail!("download exceeds the allowed size");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            bail!("download exceeds the allowed size");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn extract_archive(spec: ComponentSpec, archive: &Path, destination: &Path) -> anyhow::Result<()> {
    match archive.extension().and_then(OsStr::to_str) {
        Some("zip") => extract_zip(spec, archive, destination),
        Some("gz") => extract_tar_gz(spec, archive, destination),
        _ => bail!("unsupported {} archive format", spec.name),
    }
}

fn extract_zip(spec: ComponentSpec, archive: &Path, destination: &Path) -> anyhow::Result<()> {
    let name = spec.name;
    let file = std::fs::File::open(archive)?;
    let mut zip = zip::ZipArchive::new(file)?;
    if zip.len() > MAX_ARCHIVE_ENTRIES {
        bail!("{name} archive contains too many entries");
    }
    let mut total = 0_u64;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index)?;
        let relative = entry
            .enclosed_name()
            .with_context(|| format!("{name} archive contains an unsafe path"))?
            .to_path_buf();
        validate_relative_path(spec, &relative)?;
        if entry
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            bail!("{name} archive contains a symbolic link");
        }
        total = total.saturating_add(entry.size());
        if total > MAX_ARCHIVE_BYTES as u64 {
            bail!("{name} archive expands beyond the allowed size");
        }
        let output = destination.join(relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&output)?;
        } else {
            if let Some(parent) = output.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut file = std::fs::File::create(&output)?;
            std::io::copy(&mut entry, &mut file)?;
            file.flush()?;
        }
    }
    Ok(())
}

fn extract_tar_gz(spec: ComponentSpec, archive: &Path, destination: &Path) -> anyhow::Result<()> {
    let name = spec.name;
    let file = std::fs::File::open(archive)?;
    let mut tar = tar::Archive::new(GzDecoder::new(file));
    let mut count = 0_usize;
    let mut total = 0_u64;
    for entry in tar.entries()? {
        let mut entry = entry?;
        count += 1;
        if count > MAX_ARCHIVE_ENTRIES {
            bail!("{name} archive contains too many entries");
        }
        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            bail!("{name} archive contains a link");
        }
        if !(entry_type.is_file() || entry_type.is_dir()) {
            bail!("{name} archive contains an unsupported entry type");
        }
        let relative = entry.path()?.into_owned();
        validate_relative_path(spec, &relative)?;
        total = total.saturating_add(entry.size());
        if total > MAX_ARCHIVE_BYTES as u64 {
            bail!("{name} archive expands beyond the allowed size");
        }
        let output = destination.join(relative);
        if entry_type.is_dir() {
            std::fs::create_dir_all(&output)?;
        } else {
            if let Some(parent) = output.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut file = std::fs::File::create(&output)?;
            std::io::copy(&mut entry, &mut file)?;
            file.flush()?;
        }
    }
    Ok(())
}

fn validate_relative_path(spec: ComponentSpec, path: &Path) -> anyhow::Result<()> {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        bail!("{} archive contains an unsafe path", spec.name);
    }
    Ok(())
}

fn validate_candidate(
    spec: ComponentSpec,
    path: &Path,
    expected_version: Option<&str>,
) -> anyhow::Result<String> {
    validate_candidate_manifest_json(spec, &read_runtime_manifest(spec, path)?, expected_version)
}

fn read_runtime_manifest(spec: ComponentSpec, path: &Path) -> anyhow::Result<Vec<u8>> {
    let name = spec.name;
    if !path.is_file() {
        bail!("{name} archive does not contain the expected executable");
    }
    let stdout = tempfile::NamedTempFile::new()?;
    let stdout_writer = stdout.reopen()?;
    let mut child = Command::new(path)
        .arg("manifest")
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_writer))
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("cannot execute the candidate {name} manifest command"))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("candidate {name} manifest command timed out");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let output = std::fs::read(stdout.path())?;
    if !status.success() || output.len() > MAX_MANIFEST_BYTES {
        bail!("candidate {name} manifest command failed");
    }
    Ok(output)
}

#[derive(Clone, Copy)]
enum RuntimeProbe<'a> {
    Installed,
    OfficialPackage(Option<&'a str>),
}

pub(crate) fn validate_candidate_manifest_json(
    spec: ComponentSpec,
    output: &[u8],
    expected_version: Option<&str>,
) -> anyhow::Result<String> {
    validate_runtime_manifest(
        spec,
        output,
        RuntimeProbe::OfficialPackage(expected_version),
    )
}

fn validate_runtime_manifest(
    spec: ComponentSpec,
    output: &[u8],
    probe: RuntimeProbe<'_>,
) -> anyhow::Result<String> {
    let name = spec.name;
    if output.len() > MAX_MANIFEST_BYTES {
        bail!("candidate {name} manifest command failed");
    }
    let manifest: Value = serde_json::from_slice(output)
        .with_context(|| format!("candidate {name} returned invalid manifest JSON"))?;
    let contract_ok = match spec.kind {
        ComponentKind::DccCua => {
            manifest["schema_version"] == 1
                && manifest["name"] == name
                && manifest.pointer("/host/protocol_version") == Some(&json!(1))
                && manifest.pointer("/host/ensure_command/0") == Some(&json!("host-ensure"))
                && manifest.pointer("/core_bridge/command") == Some(&json!(["host-jsonl"]))
                && manifest.pointer("/runtime/separate_driver_required") == Some(&json!(false))
        }
        ComponentKind::DccBuddy => {
            let identity = (
                manifest["name"].as_str(),
                manifest.pointer("/daemon/binary").and_then(Value::as_str),
            );
            let supported = identity == (Some(name), Some("dcc-buddy-daemon"))
                || (matches!(probe, RuntimeProbe::Installed)
                    && identity == (Some("agent-buddy"), Some(AGENT_BUDDY_BINARY)));
            manifest["schema_version"] == 1 && manifest["protocol_version"] == 2 && supported
        }
    };
    if !contract_ok {
        bail!("candidate {name} runtime contract is incompatible with Core");
    }
    let version = manifest["version"]
        .as_str()
        .with_context(|| format!("candidate {name} manifest is missing its version"))?;
    let expected_version = match probe {
        RuntimeProbe::Installed => None,
        RuntimeProbe::OfficialPackage(expected) => expected,
    };
    let parsed = parse_stable_version(spec, version)?;
    if let Some(expected) = expected_version
        && parsed != parse_stable_version(spec, expected)?
    {
        bail!("candidate {name} version does not match the install manifest");
    }
    Ok(parsed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest_for(spec: ComponentSpec, target: &str, version: &str) -> InstallManifest {
        let extension = archive_extension(spec, target).unwrap();
        let name = format!("{}-{version}-{target}.{extension}", spec.archive_prefix);
        InstallManifest {
            schema_version: 1,
            name: spec.name.into(),
            version: version.into(),
            target: target.into(),
            asset: InstallAsset {
                url: format!("{}/download/v{version}/{name}", spec.official_releases),
                name,
                sha256: "a".repeat(64),
            },
            install: InstallPlan {
                directories: vec!["assets".into()],
                files: vec![InstallFile {
                    path: spec.executable_for_target(target).into(),
                    sha256: "b".repeat(64),
                }],
            },
        }
    }

    fn manifest(target: &str) -> InstallManifest {
        manifest_for(ComponentSpec::dcc_cua(), target, "0.6.0")
    }

    /// Create `link` as a file symlink to `target`.
    fn symlink_file(target: &Path, link: &Path) -> std::io::Result<()> {
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link)
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link)
        }
    }

    /// Reproduce the WinGet portable launch: the real binary sits in the
    /// package directory, `PATH` only carries a symlink in `Links`.
    fn winget_style_layout(root: &Path) -> Option<(PathBuf, PathBuf)> {
        let package_dir = root.join("Packages").join("DccMcp.DccMcpCli_abc123");
        let links_dir = root.join("Links");
        std::fs::create_dir_all(&package_dir).unwrap();
        std::fs::create_dir_all(&links_dir).unwrap();

        let package_exe = package_dir.join("dcc-mcp-cli.exe");
        std::fs::write(&package_exe, b"real binary").unwrap();
        let link_exe = links_dir.join("dcc-mcp-cli.exe");
        symlink_file(&package_exe, &link_exe).ok()?;

        Some((package_exe, link_exe))
    }

    #[test]
    fn symlinked_launch_places_the_component_beside_the_real_binary() {
        // Regression: `std::env::current_exe()` reports the WinGet `Links`
        // symlink, so an unresolved `parent()` reported an installed
        // component as `missing` and re-installed it next to the link.
        let root = tempfile::tempdir().unwrap();
        let Some((package_exe, link_exe)) = winget_style_layout(root.path()) else {
            return;
        };
        let target = "x86_64-pc-windows-msvc";

        for component in ["dcc-cua", "dcc-buddy"] {
            let via_real_path = ComponentService::new(
                component,
                crate::application::current_exe::resolve(&package_exe),
                target,
            )
            .unwrap();
            let via_symlink = ComponentService::new(
                component,
                crate::application::current_exe::resolve(&link_exe),
                target,
            )
            .unwrap();

            let expected = resolve_dir(via_real_path.component_path().unwrap().parent().unwrap());
            let actual = resolve_dir(via_symlink.component_path().unwrap().parent().unwrap());
            assert_eq!(actual, expected);
            assert!(
                !via_symlink
                    .component_path()
                    .unwrap()
                    .to_string_lossy()
                    .contains("Links"),
                "the component must not be looked up inside the Links directory"
            );
        }
    }

    fn resolve_dir(path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }

    #[test]
    fn released_manifest_shape_includes_a_typed_install_plan() {
        let spec = ComponentSpec::dcc_cua();
        let target = "x86_64-pc-windows-msvc";
        let version = "1.8.1";
        let asset_name = format!("dcc-cua-{version}-{target}.zip");
        let document = json!({
            "schema_version": 1,
            "name": spec.name,
            "version": version,
            "target": target,
            "asset": {
                "name": asset_name,
                "url": format!("{}/download/v{version}/{asset_name}", spec.official_releases),
                "sha256": "a".repeat(64),
            },
            "install": {
                "directories": ["assets"],
                "files": [{"path": "dcc-cua.exe", "sha256": "b".repeat(64)}],
            },
        });

        let manifest: InstallManifest = serde_json::from_value(document).unwrap();
        validate_install_manifest(spec, &manifest, target, Some(version)).unwrap();
    }

    #[test]
    fn dcc_buddy_released_manifest_shape_validates_daemon_binary() {
        let spec = ComponentSpec::dcc_buddy();
        let target = "x86_64-pc-windows-msvc";
        let version = "0.2.0";
        let asset_name = format!("dcc-buddy-{version}-{target}.zip");
        let document = json!({
            "schema_version": 1,
            "name": "dcc-buddy",
            "version": version,
            "target": target,
            "asset": {
                "name": asset_name,
                "url": format!("https://github.com/dcc-mcp/dcc-buddy/releases/download/v{version}/{asset_name}"),
                "sha256": "a".repeat(64),
            },
            "install": {
                "directories": ["assets"],
                "files": [{"path": "dcc-buddy-daemon.exe", "sha256": "b".repeat(64)}],
            },
        });

        let parsed: InstallManifest = serde_json::from_value(document).unwrap();
        validate_install_manifest(spec, &parsed, target, Some(version)).unwrap();

        let mut missing_daemon = parsed;
        missing_daemon.install.files[0].path = "dcc-buddy.exe".into();
        assert!(validate_install_manifest(spec, &missing_daemon, target, Some(version)).is_err());
    }

    #[test]
    fn versionless_and_pinned_manifest_urls_are_exact() {
        let target = "x86_64-pc-windows-msvc";
        let cua = ComponentSpec::dcc_cua();
        assert_eq!(
            manifest_url(cua, target, None).unwrap(),
            format!(
                "https://github.com/dcc-mcp/dcc-cua/releases/latest/download/dcc-cua-install-manifest-{target}.json"
            )
        );
        assert_eq!(
            manifest_url(cua, target, Some("0.6.0")).unwrap(),
            format!(
                "https://github.com/dcc-mcp/dcc-cua/releases/download/v0.6.0/dcc-cua-install-manifest-{target}.json"
            )
        );

        let buddy = ComponentSpec::dcc_buddy();
        assert_eq!(
            manifest_url(buddy, target, None).unwrap(),
            format!(
                "https://github.com/dcc-mcp/dcc-buddy/releases/latest/download/dcc-buddy-install-manifest-{target}.json"
            )
        );
        assert_eq!(
            manifest_url(buddy, target, Some("0.2.0")).unwrap(),
            format!(
                "https://github.com/dcc-mcp/dcc-buddy/releases/download/v0.2.0/dcc-buddy-install-manifest-{target}.json"
            )
        );
    }

    #[test]
    fn manifest_requires_exact_official_asset_binding_and_sha() {
        let spec = ComponentSpec::dcc_cua();
        let target = "x86_64-pc-windows-msvc";
        let valid = manifest(target);
        validate_install_manifest(spec, &valid, target, None).unwrap();

        let mut replaced = valid.clone();
        replaced.asset.url = "https://example.invalid/dcc-cua.zip".into();
        assert!(validate_install_manifest(spec, &replaced, target, None).is_err());

        let mut uppercase_sha = valid;
        uppercase_sha.asset.sha256 = "A".repeat(64);
        assert!(validate_install_manifest(spec, &uppercase_sha, target, None).is_err());

        let buddy = ComponentSpec::dcc_buddy();
        let valid_buddy = manifest_for(buddy, target, "0.2.0");
        validate_install_manifest(buddy, &valid_buddy, target, None).unwrap();
        let mut wrong_origin = valid_buddy;
        wrong_origin.asset.url = format!(
            "https://github.com/dcc-mcp/dcc-cua/releases/download/v0.2.0/{}",
            wrong_origin.asset.name
        );
        assert!(validate_install_manifest(buddy, &wrong_origin, target, None).is_err());
    }

    #[test]
    fn manifest_install_plan_rejects_unsafe_duplicate_and_invalid_entries() {
        let spec = ComponentSpec::dcc_cua();
        let target = "x86_64-pc-windows-msvc";

        let mut unsafe_path = manifest(target);
        unsafe_path.install.files[0].path = "../dcc-cua.exe".into();
        assert!(validate_install_manifest(spec, &unsafe_path, target, None).is_err());

        let mut duplicate = manifest(target);
        duplicate.install.directories.push("assets".into());
        assert!(validate_install_manifest(spec, &duplicate, target, None).is_err());

        let mut invalid_digest = manifest(target);
        invalid_digest.install.files[0].sha256 = "B".repeat(64);
        assert!(validate_install_manifest(spec, &invalid_digest, target, None).is_err());

        let mut empty = manifest(target);
        empty.install.files.clear();
        assert!(validate_install_manifest(spec, &empty, target, None).is_err());
    }

    #[test]
    fn candidate_manifest_validation_enforces_component_contract() {
        let cua = ComponentSpec::dcc_cua();
        let cua_json = serde_json::to_vec(&json!({
            "schema_version": 1,
            "name": "dcc-cua",
            "version": "1.8.1",
            "host": {"protocol_version": 1, "ensure_command": ["host-ensure"]},
            "core_bridge": {"command": ["host-jsonl"]},
            "runtime": {"separate_driver_required": false},
        }))
        .unwrap();
        assert_eq!(
            validate_candidate_manifest_json(cua, &cua_json, Some("1.8.1")).unwrap(),
            "1.8.1"
        );

        let buddy = ComponentSpec::dcc_buddy();
        let buddy_json = serde_json::to_vec(&json!({
            "schema_version": 1,
            "name": "dcc-buddy",
            "version": "0.2.0",
            "protocol_version": 2,
            "daemon": {
                "binary": "dcc-buddy-daemon",
                "default_endpoint": "\\\\.\\pipe\\dcc-buddy-v1"
            }
        }))
        .unwrap();
        assert_eq!(
            validate_candidate_manifest_json(buddy, &buddy_json, Some("0.2.0")).unwrap(),
            "0.2.0"
        );
        assert!(validate_candidate_manifest_json(buddy, &cua_json, None).is_err());

        let wrong_proto = serde_json::to_vec(&json!({
            "schema_version": 1,
            "name": "dcc-buddy",
            "version": "0.2.0",
            "protocol_version": 1,
            "daemon": {"binary": "dcc-buddy-daemon"}
        }))
        .unwrap();
        assert!(validate_candidate_manifest_json(buddy, &wrong_proto, None).is_err());
    }

    #[test]
    fn installed_buddy_accepts_the_canonical_v2_pair_without_relaxing_package_admission() {
        let spec = ComponentSpec::dcc_buddy();
        let contract = |name: &str, binary: &str, schema: u8, protocol: u8| {
            serde_json::to_vec(&json!({
            "schema_version":schema,"name":name,"version":"0.3.0","protocol_version":protocol,"daemon":{"binary":binary}
        })).unwrap()
        };
        let modern = contract("agent-buddy", "agent-buddy-daemon", 1, 2);
        assert_eq!(
            validate_runtime_manifest(spec, &modern, RuntimeProbe::Installed).unwrap(),
            "0.3.0"
        );
        assert!(validate_candidate_manifest_json(spec, &modern, Some("0.3.0")).is_err());
        let changed_spec = ComponentSpec {
            binary_stem: "other-daemon",
            ..spec
        };
        let other = contract("dcc-buddy", "other-daemon", 1, 2);
        assert!(validate_candidate_manifest_json(changed_spec, &other, Some("0.3.0")).is_err());

        for malformed in [
            contract("agent-buddy", "dcc-buddy-daemon", 1, 2),
            contract("dcc-buddy", "agent-buddy-daemon", 1, 2),
            contract("agent-buddy", "agent-buddy-daemon", 1, 1),
            contract("agent-buddy", "agent-buddy-daemon", 2, 2),
        ] {
            assert!(validate_runtime_manifest(spec, &malformed, RuntimeProbe::Installed).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn status_finds_a_canonical_only_buddy_installation() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join(AGENT_BUDDY_BINARY);
        let manifest = json!({"schema_version":1,"name":"agent-buddy","version":"0.3.0",
            "protocol_version":2,"daemon":{"binary":"agent-buddy-daemon"}});
        std::fs::write(
            &executable,
            format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", manifest),
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let core = root.path().join("dccmcp");
        let svc = ComponentService::new(
            "dcc-buddy",
            core,
            current_target(ComponentSpec::dcc_buddy()).unwrap(),
        )
        .unwrap();
        let status = svc.status().unwrap();
        assert_eq!(status["status"], "ready");
        assert_eq!(status["version"], "0.3.0");
        assert_eq!(status["path"], json!(executable));
    }

    #[test]
    fn extracted_install_plan_verifies_declared_content() {
        let spec = ComponentSpec::dcc_cua();
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("assets")).unwrap();
        let executable = root.path().join("dcc-cua.exe");
        std::fs::write(&executable, b"verified executable").unwrap();
        let plan = InstallPlan {
            directories: vec!["assets".into()],
            files: vec![InstallFile {
                path: "dcc-cua.exe".into(),
                sha256: dcc_mcp_updater::sha256_file(&executable).unwrap(),
            }],
        };

        verify_extracted_install_plan(spec, root.path(), &plan).unwrap();
        std::fs::write(&executable, b"tampered executable").unwrap();
        assert!(verify_extracted_install_plan(spec, root.path(), &plan).is_err());
    }

    #[test]
    fn archive_paths_reject_parent_and_root_components() {
        let spec = ComponentSpec::dcc_cua();
        assert!(validate_relative_path(spec, Path::new("assets/profile.json")).is_ok());
        assert!(validate_relative_path(spec, Path::new("../dcc-cua")).is_err());
        assert!(validate_relative_path(spec, Path::new("/dcc-cua")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn only_manifest_declared_runtime_entry_points_receive_executable_mode() {
        use std::os::unix::fs::PermissionsExt;
        for (spec, execs) in [
            (ComponentSpec::dcc_cua(), ["dcc-cua", "dcc-cua-background"]),
            (
                ComponentSpec::dcc_buddy(),
                ["dcc-buddy-daemon", "dcc-buddy"],
            ),
        ] {
            let root = tempfile::tempdir().unwrap();
            let mut plan = InstallPlan {
                directories: vec!["assets".into()],
                files: vec![],
            };
            std::fs::create_dir(root.path().join("assets")).unwrap();
            for path in [execs[0], execs[1], "assets/data.json"] {
                let file = root.path().join(path);
                std::fs::write(&file, b"content").unwrap();
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
                plan.files.push(InstallFile {
                    path: path.into(),
                    sha256: dcc_mcp_updater::sha256_file(&file).unwrap(),
                });
            }
            assert!(!package_executables_ready(spec, root.path(), &plan).unwrap());
            prepare_package_executables(spec, root.path(), &plan).unwrap();
            assert!(package_executables_ready(spec, root.path(), &plan).unwrap());
            assert_eq!(
                std::fs::metadata(root.path().join("assets/data.json"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o644
            );
            std::fs::remove_file(root.path().join(execs[1])).unwrap();
            assert!(verify_extracted_install_plan(spec, root.path(), &plan).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn installed_package_check_rejects_symlinked_assets_even_with_matching_hashes() {
        let spec = ComponentSpec::dcc_cua();
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let file = outside.path().join("data.json");
        std::fs::write(&file, b"same bytes").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("assets")).unwrap();
        let plan = InstallPlan {
            directories: vec!["assets".into()],
            files: vec![InstallFile {
                path: "assets/data.json".into(),
                sha256: dcc_mcp_updater::sha256_file(&file).unwrap(),
            }],
        };
        assert!(verify_extracted_install_plan(spec, root.path(), &plan).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn package_install_repairs_a_legacy_foreground_only_installation() {
        let spec = ComponentSpec::dcc_cua();
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let installed = root.path().join("installed");
        std::fs::create_dir_all(source.join("assets")).unwrap();
        std::fs::create_dir(&installed).unwrap();
        let current = installed.join("dcc-mcp-cli");
        std::fs::write(&current, b"core cli").unwrap();
        let contract = json!({
            "schema_version": 1, "name": spec.name, "version": "0.6.0",
            "host": {"protocol_version": 1, "ensure_command": ["host-ensure"]},
            "core_bridge": {"command": ["host-jsonl"]},
            "runtime": {"separate_driver_required": false},
        });
        let script = format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", contract);
        let mut manifest = manifest("x86_64-unknown-linux-gnu");
        manifest.install.files.clear();
        for (path, bytes) in [
            ("dcc-cua", script.as_bytes()),
            ("dcc-cua-background", b"background".as_slice()),
            ("assets/data.json", b"asset".as_slice()),
        ] {
            let file = source.join(path);
            std::fs::write(&file, bytes).unwrap();
            manifest.install.files.push(InstallFile {
                path: path.into(),
                sha256: dcc_mcp_updater::sha256_file(&file).unwrap(),
            });
        }
        prepare_package_executables(spec, &source, &manifest.install).unwrap();
        std::fs::copy(source.join("dcc-cua"), installed.join("dcc-cua")).unwrap();
        assert!(verify_extracted_install_plan(spec, &installed, &manifest.install).is_err());
        let service =
            ComponentService::new("dcc-cua", current, "x86_64-unknown-linux-gnu").unwrap();
        service.install_package(&source, &manifest, None).unwrap();
        verify_extracted_install_plan(spec, &installed, &manifest.install).unwrap();
        assert!(package_executables_ready(spec, &installed, &manifest.install).unwrap());
        assert_eq!(service.status().unwrap()["status"], "ready");
        assert!(installed.join(".dcc-cua-install-receipt.json").is_file());
        service
            .install_package(&installed, &manifest, None)
            .unwrap();
        verify_extracted_install_plan(spec, &installed, &manifest.install).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn dcc_buddy_package_install_writes_receipt_and_reports_ready() {
        let spec = ComponentSpec::dcc_buddy();
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let installed = root.path().join("installed");
        std::fs::create_dir_all(source.join("assets")).unwrap();
        std::fs::create_dir(&installed).unwrap();
        let current = installed.join("dcc-mcp-cli");
        std::fs::write(&current, b"core cli").unwrap();
        let contract = json!({
            "schema_version": 1,
            "name": "dcc-buddy",
            "version": "0.2.0",
            "protocol_version": 2,
            "daemon": {"binary": "dcc-buddy-daemon", "default_endpoint": "~/.dcc-mcp/buddy.sock"}
        });
        let script = format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", contract);
        let mut manifest = manifest_for(spec, "x86_64-unknown-linux-gnu", "0.2.0");
        manifest.install.files.clear();
        for (path, bytes) in [
            ("dcc-buddy-daemon", script.as_bytes()),
            ("dcc-buddy", b"cli".as_slice()),
            ("assets/skin.json", b"{}".as_slice()),
        ] {
            let file = source.join(path);
            std::fs::write(&file, bytes).unwrap();
            manifest.install.files.push(InstallFile {
                path: path.into(),
                sha256: dcc_mcp_updater::sha256_file(&file).unwrap(),
            });
        }
        prepare_package_executables(spec, &source, &manifest.install).unwrap();
        let service =
            ComponentService::new("dcc-buddy", current, "x86_64-unknown-linux-gnu").unwrap();
        service.install_package(&source, &manifest, None).unwrap();
        verify_extracted_install_plan(spec, &installed, &manifest.install).unwrap();
        assert!(package_executables_ready(spec, &installed, &manifest.install).unwrap());
        let status = service.status().unwrap();
        assert_eq!(status["component"], "dcc-buddy");
        assert_eq!(status["status"], "ready");
        assert_eq!(status["version"], "0.2.0");
        assert!(installed.join(".dcc-buddy-install-receipt.json").is_file());
    }

    #[test]
    fn existing_reconciliation_falls_back_after_recovery_but_preserves_intact_plan_errors() {
        let spec = ComponentSpec::dcc_cua();
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("dcc-cua");
        std::fs::write(&target, b"published new runtime").unwrap();
        let plan = InstallPlan {
            directories: vec![],
            files: vec![InstallFile {
                path: "dcc-cua".into(),
                sha256: dcc_mcp_updater::sha256_file(&target).unwrap(),
            }],
        };
        verify_extracted_install_plan(spec, root.path(), &plan).unwrap();
        let existing = reconcile_existing_package(spec, root.path(), &plan, || {
            std::fs::write(&target, b"recovered old runtime")?;
            bail!("local fast-path source was rolled back");
        })
        .unwrap();
        assert!(
            !existing,
            "the same ensure must continue with a fresh verified archive"
        );
        std::fs::write(&target, b"published new runtime").unwrap();
        let error = reconcile_existing_package(spec, root.path(), &plan, || {
            bail!("invalid ownership receipt");
        })
        .unwrap_err();
        assert!(error.to_string().contains("invalid ownership receipt"));
        assert!(reconcile_existing_package(spec, root.path(), &plan, || Ok(())).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn status_does_not_change_permissions_of_a_non_executable_runtime() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let current = root.path().join("dcc-mcp-cli");
        std::fs::write(&current, b"core cli").unwrap();
        let runtime = root.path().join("dcc-cua");
        std::fs::write(&runtime, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o600)).unwrap();
        let service =
            ComponentService::new("dcc-cua", current, "x86_64-unknown-linux-gnu").unwrap();
        assert_eq!(service.status().unwrap()["status"], "incompatible");
        assert_eq!(
            std::fs::metadata(runtime).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn status_reports_missing_for_dcc_buddy_when_absent() {
        let root = tempfile::tempdir().unwrap();
        let current = root.path().join(if cfg!(windows) {
            "dcc-mcp-cli.exe"
        } else {
            "dcc-mcp-cli"
        });
        std::fs::write(&current, b"core cli").unwrap();
        let target = current_target(ComponentSpec::dcc_buddy()).unwrap();
        let service = ComponentService::new("dcc-buddy", current, target).unwrap();
        let status = service.status().unwrap();
        assert_eq!(status["component"], "dcc-buddy");
        assert_eq!(status["status"], "missing");
    }

    #[test]
    fn from_name_accepts_agent_buddy_alias() {
        assert_eq!(
            ComponentSpec::from_name("agent-buddy").unwrap().kind,
            ComponentKind::DccBuddy
        );
        assert_eq!(
            ComponentSpec::from_name("dcc-buddy").unwrap().kind,
            ComponentKind::DccBuddy
        );
    }
}
