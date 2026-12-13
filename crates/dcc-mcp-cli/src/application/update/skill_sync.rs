use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

use anyhow::Context as _;
use dcc_mcp_updater::Sha256Digest;
use reqwest::Url;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

pub const OFFICIAL_PLUGINS_REPO: &str = "dcc-mcp/dcc-mcp-agent-plugins";
pub const OFFICIAL_RELEASES_LATEST_URL: &str =
    "https://github.com/dcc-mcp/dcc-mcp-agent-plugins/releases/latest";
pub const OFFICIAL_SKILLS_BASE_HOMEPAGE: &str =
    "https://github.com/dcc-mcp/dcc-mcp-agent-plugins/blob/main/plugins/dcc-mcp/skills";
pub const SKILL_RELEASE_BASE_URL_ENV: &str = "DCC_MCP_SKILL_SYNC_BASE_URL";
pub const SKILL_SYNC_HOME_ENV: &str = "DCC_MCP_SKILL_SYNC_HOME";

pub const CANONICAL_SKILL_SLUGS: &[&str] = &[
    "dcc-mcp",
    "dcc-cua",
    "dcc-model-quality",
    "dcc-mcp-skills-creator",
    "dcc-mcp-creator",
    "dcc-tree-workflow",
];

const UNIFIED_HOME_SKILL_ROOTS: &[&str] = &[
    ".agents/skills",
    ".codex/skills",
    ".claude/skills",
    ".cursor/skills",
    ".codebuddy/skills",
    ".workbuddy/skills",
    ".gemini/skills",
    ".github/skills",
    ".copilot/skills",
    ".cline/skills",
    ".codeium/windsurf/skills",
    ".opencode/skills",
    ".roo/skills",
    ".kiro/skills",
    ".openhands/skills",
    ".continue/skills",
    ".openclaw/skills",
];

const MAX_SHA256SUMS_BYTES: u64 = 1024 * 1024;
const MAX_PLUGIN_ZIP_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 4096;
const MAX_ZIP_ENTRY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TOTAL_UNCOMPRESSED_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SKILL_MD_BYTES: u64 = 512 * 1024;
const MAX_REDIRECTS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillSyncMode {
    Check,
    Apply,
}

impl SkillSyncMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Apply => "apply",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillRefreshItem {
    pub name: String,
    pub path: String,
    pub previous_version: String,
    pub new_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillSkippedItem {
    pub name: String,
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillSyncReport {
    pub status: String,
    pub mode: String,
    pub release_version: Option<String>,
    pub release_tag: Option<String>,
    pub release_url: Option<String>,
    pub sha256_verified: bool,
    pub roots_scanned: usize,
    pub skills_found: usize,
    pub skills_outdated: usize,
    pub skills_refreshed: usize,
    pub reload_required: bool,
    pub outdated: Vec<SkillRefreshItem>,
    pub refreshed: Vec<SkillRefreshItem>,
    pub skipped: Vec<SkillSkippedItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl SkillSyncReport {
    fn failed(mode: SkillSyncMode, roots_scanned: usize, error: impl Into<String>) -> Self {
        Self {
            status: "failed".into(),
            mode: mode.as_str().into(),
            release_version: None,
            release_tag: None,
            release_url: None,
            sha256_verified: false,
            roots_scanned,
            skills_found: 0,
            skills_outdated: 0,
            skills_refreshed: 0,
            reload_required: false,
            outdated: Vec::new(),
            refreshed: Vec::new(),
            skipped: Vec::new(),
            error: Some(error.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillFrontmatter {
    pub name: String,
    pub homepage: Option<String>,
    pub version: Option<Version>,
    pub version_raw: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawFrontmatter {
    name: Option<String>,
    homepage: Option<String>,
    version: Option<serde_yaml_ng::Value>,
    #[serde(default)]
    metadata: Option<RawMetadata>,
}

#[derive(Debug, Deserialize, Default)]
struct RawMetadata {
    #[serde(rename = "dcc-mcp", default)]
    dcc_mcp: Option<RawDccMcpMetadata>,
    #[serde(default)]
    openclaw: Option<RawOpenClawMetadata>,
}

#[derive(Debug, Deserialize, Default)]
struct RawDccMcpMetadata {
    version: Option<serde_yaml_ng::Value>,
}

#[derive(Debug, Deserialize, Default)]
struct RawOpenClawMetadata {
    homepage: Option<String>,
}

#[derive(Debug, Clone)]
pub struct InstalledSkillCandidate {
    pub dir: PathBuf,
    pub frontmatter: SkillFrontmatter,
}

#[derive(Debug, Clone)]
struct RootDiscovery {
    roots_scanned: usize,
    skill_dirs: Vec<PathBuf>,
    external_symlinks: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveFormat {
    Zip,
    Tgz,
}

pub fn official_homepage_for_slug(slug: &str) -> String {
    format!("{OFFICIAL_SKILLS_BASE_HOMEPAGE}/{slug}/SKILL.md")
}

pub fn is_canonical_skill_slug(slug: &str) -> bool {
    CANONICAL_SKILL_SLUGS.contains(&slug)
}

pub async fn run_skill_sync(mode: SkillSyncMode) -> anyhow::Result<SkillSyncReport> {
    let base_url = release_base_url()?;
    let allow_loopback = is_loopback_url(&base_url);
    let roots = default_skill_roots();
    sync_skills_in_roots(&base_url, allow_loopback, &roots, mode).await
}

/// Best-effort paired Skill refresh run after a CLI update is staged.
/// Never returns an error that would fail an already-staged CLI binary update.
pub async fn refresh_paired_skills_best_effort() -> SkillSyncReport {
    let roots = default_skill_roots();
    let discovery = discover_unique_skill_dirs(&roots);
    let owned_candidates = filter_owned_candidates(&discovery.skill_dirs);
    if owned_candidates.is_empty() {
        return SkillSyncReport {
            status: "no_installed_skills".into(),
            mode: SkillSyncMode::Apply.as_str().into(),
            release_version: None,
            release_tag: None,
            release_url: None,
            sha256_verified: false,
            roots_scanned: discovery.roots_scanned,
            skills_found: 0,
            skills_outdated: 0,
            skills_refreshed: 0,
            reload_required: false,
            outdated: Vec::new(),
            refreshed: Vec::new(),
            skipped: Vec::new(),
            error: None,
        };
    }

    let base_url = match release_base_url() {
        Ok(url) => url,
        Err(err) => {
            return SkillSyncReport::failed(
                SkillSyncMode::Apply,
                discovery.roots_scanned,
                err.to_string(),
            );
        }
    };
    let allow_loopback = is_loopback_url(&base_url);
    match sync_skills_in_roots(&base_url, allow_loopback, &roots, SkillSyncMode::Apply).await {
        Ok(report) => report,
        Err(err) => SkillSyncReport::failed(
            SkillSyncMode::Apply,
            discovery.roots_scanned,
            err.to_string(),
        ),
    }
}

pub async fn sync_skills_in_roots(
    base_url: &Url,
    allow_loopback: bool,
    roots: &[PathBuf],
    mode: SkillSyncMode,
) -> anyhow::Result<SkillSyncReport> {
    sync_skills_with_swapper(base_url, allow_loopback, roots, mode, |target, source| {
        replace_dir_transactional(target, source)
    })
    .await
}

async fn sync_skills_with_swapper<F>(
    base_url: &Url,
    allow_loopback: bool,
    roots: &[PathBuf],
    mode: SkillSyncMode,
    mut swapper: F,
) -> anyhow::Result<SkillSyncReport>
where
    F: FnMut(&Path, &Path) -> anyhow::Result<()>,
{
    validate_official_base_url(base_url, allow_loopback)?;

    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("build HTTP client for skill sync")?;

    let (release_version, release_url) =
        resolve_latest_stable_release(&client, base_url, allow_loopback).await?;
    let release_tag = format!("v{release_version}");
    let discovery = discover_unique_skill_dirs(roots);

    let mut owned = Vec::new();
    let mut skipped = Vec::new();

    for external in &discovery.external_symlinks {
        if let Ok(fm) = parse_skill_frontmatter(&external.join("SKILL.md"))
            && is_canonical_skill_slug(&fm.name)
        {
            skipped.push(SkillSkippedItem {
                name: fm.name,
                path: external.to_string_lossy().into_owned(),
                reason: "outside_skill_roots".into(),
            });
        }
    }

    for dir in &discovery.skill_dirs {
        match inspect_installed_skill(dir) {
            Ok(Some(candidate)) => owned.push(candidate),
            Ok(None) => {}
            Err(skip) => skipped.push(skip),
        }
    }

    if owned.is_empty() {
        return Ok(SkillSyncReport {
            status: "up_to_date".into(),
            mode: mode.as_str().into(),
            release_version: Some(release_version.to_string()),
            release_tag: Some(release_tag),
            release_url: Some(release_url.to_string()),
            sha256_verified: false,
            roots_scanned: discovery.roots_scanned,
            skills_found: 0,
            skills_outdated: 0,
            skills_refreshed: 0,
            reload_required: false,
            outdated: Vec::new(),
            refreshed: Vec::new(),
            skipped,
            error: None,
        });
    }

    let download_base = join_repo_path(base_url, &format!("releases/download/{release_tag}"))?;
    let sums_url = join_repo_path(&download_base, "SHA256SUMS")?;

    let sums_bytes =
        download_verified_bytes(&client, &sums_url, MAX_SHA256SUMS_BYTES, allow_loopback)
            .await
            .context("download official SHA256SUMS")?;
    let sums_text = std::str::from_utf8(&sums_bytes).context("decode SHA256SUMS as UTF-8")?;
    let (asset_name, expected_sha256, format) = select_release_asset(sums_text, &release_version)?;
    let asset_url = join_repo_path(&download_base, &asset_name)?;

    let archive_bytes =
        download_verified_bytes(&client, &asset_url, MAX_PLUGIN_ZIP_BYTES, allow_loopback)
            .await
            .with_context(|| format!("download {asset_name}"))?;
    verify_bytes_sha256(&archive_bytes, &expected_sha256)?;

    let unpacked = tempfile::tempdir().context("create temp dir for skill archive")?;
    match format {
        ArchiveFormat::Zip => unpack_verified_zip(&archive_bytes, unpacked.path())?,
        ArchiveFormat::Tgz => unpack_verified_tgz(&archive_bytes, unpacked.path())?,
    }
    let archive_skills_root = locate_archive_skills_root(unpacked.path())?;

    let skills_found = owned.len();
    let mut outdated = Vec::new();
    let mut refreshed = Vec::new();
    let mut partial_error: Option<String> = None;

    for candidate in owned {
        let slug = &candidate.frontmatter.name;
        let source_dir = archive_skills_root.join(slug);
        if !source_dir.is_dir() || !source_dir.join("SKILL.md").is_file() {
            skipped.push(SkillSkippedItem {
                name: slug.clone(),
                path: candidate.dir.to_string_lossy().into_owned(),
                reason: "not_in_release".into(),
            });
            continue;
        }
        let source_fm = match parse_skill_frontmatter(&source_dir.join("SKILL.md")) {
            Ok(fm) => fm,
            Err(err) => {
                partial_error = Some(err.to_string());
                break;
            }
        };
        if source_fm.name != *slug {
            partial_error = Some(format!(
                "release archive skill `{slug}` frontmatter name mismatch: `{}`",
                source_fm.name
            ));
            break;
        }
        let target_ver = source_fm
            .version
            .clone()
            .unwrap_or_else(|| release_version.clone());
        let prev_ver = candidate.frontmatter.version.as_ref().expect("checked");
        if prev_ver >= &target_ver {
            skipped.push(SkillSkippedItem {
                name: slug.clone(),
                path: candidate.dir.to_string_lossy().into_owned(),
                reason: "up_to_date".into(),
            });
            continue;
        }

        let item = SkillRefreshItem {
            name: slug.clone(),
            path: candidate.dir.to_string_lossy().into_owned(),
            previous_version: prev_ver.to_string(),
            new_version: target_ver.to_string(),
        };
        outdated.push(item.clone());

        if mode == SkillSyncMode::Apply {
            if let Err(err) = swapper(&candidate.dir, &source_dir) {
                partial_error = Some(err.to_string());
                break;
            }
            refreshed.push(item);
        }
    }

    let skills_refreshed = refreshed.len();
    let reload_required = skills_refreshed > 0;
    let status = if partial_error.is_some() {
        if reload_required {
            "partial_failure"
        } else {
            "failed"
        }
    } else if mode == SkillSyncMode::Check {
        if outdated.is_empty() {
            "up_to_date"
        } else {
            "updates_available"
        }
    } else if reload_required {
        "refreshed"
    } else {
        "up_to_date"
    };

    Ok(SkillSyncReport {
        status: status.into(),
        mode: mode.as_str().into(),
        release_version: Some(release_version.to_string()),
        release_tag: Some(release_tag),
        release_url: Some(release_url.to_string()),
        sha256_verified: true,
        roots_scanned: discovery.roots_scanned,
        skills_found,
        skills_outdated: outdated.len(),
        skills_refreshed,
        reload_required,
        outdated,
        refreshed,
        skipped,
        error: partial_error,
    })
}

pub fn release_base_url() -> anyhow::Result<Url> {
    let raw = std::env::var(SKILL_RELEASE_BASE_URL_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| format!("https://github.com/{OFFICIAL_PLUGINS_REPO}"));
    let url = Url::parse(raw.trim()).context("invalid skill sync release base URL")?;
    let allow_loopback = is_loopback_url(&url);
    validate_official_base_url(&url, allow_loopback)?;
    Ok(url)
}

pub fn validate_official_base_url(url: &Url, allow_loopback: bool) -> anyhow::Result<()> {
    if is_loopback_url(url) {
        if allow_loopback {
            return Ok(());
        }
        anyhow::bail!("loopback skill release URL is disabled in official-only mode: {url}");
    }
    if url.scheme() != "https" {
        anyhow::bail!("skill release URL must use HTTPS: {url}");
    }
    if url.host_str() != Some("github.com") {
        anyhow::bail!("non-official skill release host rejected: {url}");
    }
    let path = url.path().trim_end_matches('/');
    let expected_prefix = format!("/{OFFICIAL_PLUGINS_REPO}");
    if path != expected_prefix && !path.starts_with(&format!("{expected_prefix}/")) {
        anyhow::bail!("non-official skill release repository rejected: {url}");
    }
    Ok(())
}

pub fn validate_release_redirect_target(
    base_url: &Url,
    target_url: &Url,
    allow_loopback: bool,
) -> anyhow::Result<Version> {
    validate_official_base_url(target_url, allow_loopback)?;
    if is_loopback_url(base_url) && target_url.host_str() != base_url.host_str() {
        anyhow::bail!("redirect host mismatch for skill release: {target_url}");
    }
    let base_prefix = base_url.path().trim_end_matches('/');
    let expected_tag_prefix = format!("{base_prefix}/releases/tag/");
    let Some(tag_part) = target_url.path().strip_prefix(&expected_tag_prefix) else {
        anyhow::bail!("unexpected skill release redirect path: {target_url}");
    };
    let tag = tag_part.trim_end_matches('/');
    if tag.is_empty() || tag.contains('/') {
        anyhow::bail!("invalid skill release tag in redirect: {tag}");
    }
    let Some(ver_str) = tag.strip_prefix('v') else {
        anyhow::bail!("skill release tag must start with `v`: {tag}");
    };
    let version =
        Version::parse(ver_str).with_context(|| format!("invalid skill release version: {tag}"))?;
    if !version.pre.is_empty() || !version.build.is_empty() {
        anyhow::bail!("prerelease or build-tagged skill release rejected: {tag}");
    }
    Ok(version)
}

async fn resolve_latest_stable_release(
    client: &reqwest::Client,
    base_url: &Url,
    allow_loopback: bool,
) -> anyhow::Result<(Version, Url)> {
    let latest_url = join_repo_path(base_url, "releases/latest")?;
    let response = client
        .get(latest_url.clone())
        .header(reqwest::header::USER_AGENT, "dcc-mcp-cli-skill-sync")
        .send()
        .await
        .with_context(|| format!("query latest skill release at {latest_url}"))?;

    if !response.status().is_redirection() {
        anyhow::bail!(
            "expected redirect from {latest_url}, got HTTP {}",
            response.status()
        );
    }
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .context("skill release redirect missing Location header")?;
    let target_url = latest_url
        .join(location)
        .context("resolve skill release redirect Location")?;
    let version = validate_release_redirect_target(base_url, &target_url, allow_loopback)?;
    Ok((version, target_url))
}

fn validate_download_redirect_url(
    origin: &Url,
    target: &Url,
    allow_loopback: bool,
) -> anyhow::Result<()> {
    if allow_loopback && is_loopback_url(origin) && is_loopback_url(target) {
        if origin.host_str() == target.host_str() {
            return Ok(());
        }
        anyhow::bail!("loopback download redirect switched hosts: {target}");
    }
    if target.scheme() != "https" {
        anyhow::bail!("skill download redirect must use HTTPS: {target}");
    }
    match target.host_str() {
        Some("github.com") => validate_official_base_url(target, false),
        Some("objects.githubusercontent.com" | "release-assets.githubusercontent.com") => Ok(()),
        _ => anyhow::bail!("non-official skill download host rejected: {target}"),
    }
}

async fn download_verified_bytes(
    client: &reqwest::Client,
    url: &Url,
    max_bytes: u64,
    allow_loopback: bool,
) -> anyhow::Result<Vec<u8>> {
    validate_official_base_url(url, allow_loopback)?;
    let mut current_url = url.clone();
    let mut response = None;

    for _ in 0..=MAX_REDIRECTS {
        let resp = client
            .get(current_url.clone())
            .header(reqwest::header::USER_AGENT, "dcc-mcp-cli-skill-sync")
            .send()
            .await?;
        if resp.status().is_redirection() {
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .context("download redirect missing Location header")?;
            let next_url = current_url
                .join(location)
                .context("resolve download redirect Location")?;
            validate_download_redirect_url(url, &next_url, allow_loopback)?;
            current_url = next_url;
            continue;
        }
        response = Some(resp.error_for_status()?);
        break;
    }

    let mut response = response.context("too many redirects downloading skill release asset")?;
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes)
    {
        anyhow::bail!("skill asset exceeds {max_bytes}-byte safety limit");
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if (bytes.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
            anyhow::bail!("skill asset exceeds {max_bytes}-byte safety limit");
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        anyhow::bail!("downloaded empty skill asset from {current_url}");
    }
    Ok(bytes)
}

pub fn parse_sha256sums_for_asset(
    sha256sums_text: &str,
    asset_name: &str,
) -> anyhow::Result<Sha256Digest> {
    parse_sha256sums_for_asset_opt(sha256sums_text, asset_name)?
        .with_context(|| format!("missing SHA256SUMS entry for {asset_name}"))
}

fn parse_sha256sums_for_asset_opt(
    sha256sums_text: &str,
    asset_name: &str,
) -> anyhow::Result<Option<Sha256Digest>> {
    let mut matched: Option<Sha256Digest> = None;
    for raw_line in sha256sums_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((hex_part, file_part)) = split_checksum_line(line) else {
            continue;
        };
        let normalized_name = file_part
            .trim()
            .trim_start_matches('*')
            .trim_start_matches("./");
        if normalized_name == asset_name {
            let digest = Sha256Digest::require(asset_name, Some(hex_part))?;
            if let Some(prev) = &matched {
                if prev.as_str() != digest.as_str() {
                    anyhow::bail!("conflicting SHA256SUMS entries for {asset_name}");
                }
            } else {
                matched = Some(digest);
            }
        }
    }
    Ok(matched)
}

fn select_release_asset(
    sha256sums_text: &str,
    version: &Version,
) -> anyhow::Result<(String, Sha256Digest, ArchiveFormat)> {
    let zip_name = format!("dcc-mcp-agent-plugin-{version}.zip");
    if let Some(digest) = parse_sha256sums_for_asset_opt(sha256sums_text, &zip_name)? {
        return Ok((zip_name, digest, ArchiveFormat::Zip));
    }
    let tgz_name = format!("dcc-mcp-skills-{version}.tgz");
    if let Some(digest) = parse_sha256sums_for_asset_opt(sha256sums_text, &tgz_name)? {
        return Ok((tgz_name, digest, ArchiveFormat::Tgz));
    }
    anyhow::bail!("missing SHA256SUMS entry for {zip_name} or {tgz_name}")
}

fn split_checksum_line(line: &str) -> Option<(&str, &str)> {
    let idx = line.find(char::is_whitespace)?;
    let (hex_part, rest) = line.split_at(idx);
    let file_part = rest.trim_start();
    (!hex_part.is_empty() && !file_part.is_empty()).then_some((hex_part, file_part))
}

pub fn verify_bytes_sha256(bytes: &[u8], expected: &Sha256Digest) -> anyhow::Result<()> {
    let actual = hex::encode(Sha256::digest(bytes));
    if actual != expected.as_str() {
        anyhow::bail!(
            "SHA-256 mismatch for skill archive: expected {}, got {actual}",
            expected.as_str()
        );
    }
    Ok(())
}

pub fn unpack_verified_zip(zip_bytes: &[u8], dest_dir: &Path) -> anyhow::Result<()> {
    let cursor = std::io::Cursor::new(zip_bytes);
    let mut archive = zip::ZipArchive::new(cursor).context("open skill zip archive")?;
    if archive.len() > MAX_ZIP_ENTRIES {
        anyhow::bail!(
            "skill zip archive exceeds {MAX_ZIP_ENTRIES}-entry safety limit ({} entries)",
            archive.len()
        );
    }

    let mut total_uncompressed: u64 = 0;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        if entry.is_symlink()
            || entry
                .unix_mode()
                .is_some_and(|mode| (mode & 0o170000) == 0o120000)
        {
            anyhow::bail!("symlink entry rejected in skill archive: {}", entry.name());
        }

        let rel_path = safe_zip_relative_path(entry.name(), entry.enclosed_name())?;
        let target_path = dest_dir.join(&rel_path);

        if entry.is_dir() {
            std::fs::create_dir_all(&target_path)?;
            continue;
        }

        if entry.size() > MAX_ZIP_ENTRY_BYTES {
            anyhow::bail!(
                "zip entry {} exceeds {MAX_ZIP_ENTRY_BYTES}-byte safety limit",
                entry.name()
            );
        }

        if let Some(parent) = target_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = std::fs::File::create(&target_path)?;
        let mut limited = (&mut entry).take(MAX_ZIP_ENTRY_BYTES + 1);
        let copied = std::io::copy(&mut limited, &mut out)?;
        if copied > MAX_ZIP_ENTRY_BYTES {
            anyhow::bail!(
                "zip entry {} expanded past {MAX_ZIP_ENTRY_BYTES}-byte safety limit",
                entry.name()
            );
        }
        total_uncompressed = total_uncompressed.saturating_add(copied);
        if total_uncompressed > MAX_TOTAL_UNCOMPRESSED_BYTES {
            anyhow::bail!(
                "skill archive uncompressed total exceeds {MAX_TOTAL_UNCOMPRESSED_BYTES}-byte limit"
            );
        }
    }
    Ok(())
}

pub fn unpack_verified_tgz(tgz_bytes: &[u8], dest_dir: &Path) -> anyhow::Result<()> {
    let decoder = flate2::read::GzDecoder::new(std::io::Cursor::new(tgz_bytes));
    let mut archive = tar::Archive::new(decoder);
    let mut entry_count = 0_usize;
    let mut total_uncompressed: u64 = 0;

    for entry_result in archive.entries().context("open skill tgz archive")? {
        entry_count += 1;
        if entry_count > MAX_ZIP_ENTRIES {
            anyhow::bail!("skill tgz archive exceeds {MAX_ZIP_ENTRIES}-entry safety limit");
        }
        let mut entry = entry_result?;
        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            anyhow::bail!(
                "link entry rejected in skill tgz archive: {}",
                entry.path()?.display()
            );
        }
        if !entry_type.is_file() && !entry_type.is_dir() {
            anyhow::bail!(
                "unsupported entry type rejected in skill tgz archive: {}",
                entry.path()?.display()
            );
        }

        let raw_path = entry.path()?.into_owned();
        let raw_str = raw_path
            .to_str()
            .context("non-UTF-8 path rejected in skill tgz archive")?
            .to_owned();
        let rel_path = safe_archive_relative_path(&raw_str, Some(raw_path))?;
        let target_path = dest_dir.join(&rel_path);

        if entry_type.is_dir() {
            std::fs::create_dir_all(&target_path)?;
            continue;
        }

        if entry.header().size()? > MAX_ZIP_ENTRY_BYTES {
            anyhow::bail!("tgz entry {raw_str} exceeds {MAX_ZIP_ENTRY_BYTES}-byte safety limit");
        }

        if let Some(parent) = target_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = std::fs::File::create(&target_path)?;
        let mut limited = (&mut entry).take(MAX_ZIP_ENTRY_BYTES + 1);
        let copied = std::io::copy(&mut limited, &mut out)?;
        if copied > MAX_ZIP_ENTRY_BYTES {
            anyhow::bail!(
                "tgz entry {raw_str} expanded past {MAX_ZIP_ENTRY_BYTES}-byte safety limit"
            );
        }
        total_uncompressed = total_uncompressed.saturating_add(copied);
        if total_uncompressed > MAX_TOTAL_UNCOMPRESSED_BYTES {
            anyhow::bail!(
                "skill archive uncompressed total exceeds {MAX_TOTAL_UNCOMPRESSED_BYTES}-byte limit"
            );
        }
    }
    Ok(())
}

fn safe_zip_relative_path(raw_name: &str, enclosed: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    safe_archive_relative_path(raw_name, enclosed)
}

fn safe_archive_relative_path(
    raw_name: &str,
    enclosed: Option<PathBuf>,
) -> anyhow::Result<PathBuf> {
    if raw_name.contains('\0')
        || raw_name.starts_with('/')
        || raw_name.starts_with('\\')
        || raw_name.contains('\\')
        || raw_name.split('/').any(|seg| seg == "..")
    {
        anyhow::bail!("unsafe path rejected in skill archive: {raw_name}");
    }
    let rel_path = enclosed
        .with_context(|| format!("path traversal rejected in skill archive: {raw_name}"))?;
    for component in rel_path.components() {
        match component {
            Component::Normal(_) => {}
            _ => anyhow::bail!("non-normal path component rejected in skill archive: {raw_name}"),
        }
    }
    Ok(rel_path)
}

fn locate_archive_skills_root(unpacked: &Path) -> anyhow::Result<PathBuf> {
    for rel in ["dcc-mcp/skills", "package/skills", "skills"] {
        let candidate = unpacked.join(rel);
        if candidate.is_dir() {
            return Ok(candidate);
        }
    }
    anyhow::bail!("unpacked skill archive missing `dcc-mcp/skills` or `package/skills` directory")
}

pub fn default_skill_roots() -> Vec<PathBuf> {
    let home = resolve_home_dir();
    let codex_home = non_empty_env_path("CODEX_HOME");
    let claude_dir = non_empty_env_path("CLAUDE_CONFIG_DIR");
    let xdg_config = non_empty_env_path("XDG_CONFIG_HOME");
    discover_skill_roots_for(
        home.as_deref(),
        codex_home.as_deref(),
        claude_dir.as_deref(),
        xdg_config.as_deref(),
    )
}

pub fn discover_skill_roots_for(
    home: Option<&Path>,
    codex_home: Option<&Path>,
    claude_config_dir: Option<&Path>,
    xdg_config_home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home {
        for rel in UNIFIED_HOME_SKILL_ROOTS {
            roots.push(home.join(rel));
        }
    }
    if let Some(codex) = codex_home {
        roots.push(codex.join("skills"));
    }
    if let Some(claude) = claude_config_dir {
        roots.push(claude.join("skills"));
    }
    if let Some(xdg) = xdg_config_home {
        roots.push(xdg.join("opencode").join("skills"));
        roots.push(xdg.join("agents").join("skills"));
    } else if let Some(home) = home {
        roots.push(home.join(".config").join("opencode").join("skills"));
        roots.push(home.join(".config").join("agents").join("skills"));
    }
    roots
}

fn resolve_home_dir() -> Option<PathBuf> {
    if let Some(explicit) = non_empty_env_path(SKILL_SYNC_HOME_ENV) {
        return Some(explicit);
    }
    if cfg!(windows) {
        non_empty_env_path("USERPROFILE")
            .or_else(|| non_empty_env_path("HOME"))
            .or_else(dirs::home_dir)
    } else {
        non_empty_env_path("HOME").or_else(dirs::home_dir)
    }
}

fn non_empty_env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn discover_unique_skill_dirs(roots: &[PathBuf]) -> RootDiscovery {
    let mut canonical_roots = BTreeSet::new();
    let mut canonical_skill_dirs = BTreeSet::new();
    let mut external_symlinks = BTreeSet::new();

    for root in roots {
        if !root.is_dir() {
            continue;
        }
        if let Ok(canon_root) = std::fs::canonicalize(root) {
            canonical_roots.insert(canon_root);
        }
    }

    for root in roots {
        if !root.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if let Ok(canonical) = std::fs::canonicalize(&path)
                && canonical.is_dir()
            {
                let contained = canonical_roots.iter().any(|canon_root| {
                    canonical != *canon_root && canonical.starts_with(canon_root)
                });
                if contained {
                    canonical_skill_dirs.insert(canonical);
                } else {
                    external_symlinks.insert(canonical);
                }
            }
        }
    }

    RootDiscovery {
        roots_scanned: canonical_roots.len(),
        skill_dirs: canonical_skill_dirs.into_iter().collect(),
        external_symlinks: external_symlinks.into_iter().collect(),
    }
}

fn filter_owned_candidates(skill_dirs: &[PathBuf]) -> Vec<InstalledSkillCandidate> {
    skill_dirs
        .iter()
        .filter_map(|dir| inspect_installed_skill(dir).ok().flatten())
        .collect()
}

pub fn inspect_installed_skill(
    dir: &Path,
) -> Result<Option<InstalledSkillCandidate>, SkillSkippedItem> {
    let skill_md = dir.join("SKILL.md");
    if !skill_md.is_file() {
        return Ok(None);
    }
    let fm = match parse_skill_frontmatter(&skill_md) {
        Ok(fm) => fm,
        Err(_) => return Ok(None),
    };
    let name = fm.name.clone();
    if !is_canonical_skill_slug(&name) {
        return Ok(None);
    }
    if dir.join(".git").exists() {
        return Err(SkillSkippedItem {
            name,
            path: dir.to_string_lossy().into_owned(),
            reason: "git_managed".into(),
        });
    }
    let expected_homepage = official_homepage_for_slug(&name);
    if fm.homepage.as_deref() != Some(expected_homepage.as_str()) {
        return Err(SkillSkippedItem {
            name,
            path: dir.to_string_lossy().into_owned(),
            reason: "ownership_mismatch".into(),
        });
    }
    if fm.version.is_none() {
        return Err(SkillSkippedItem {
            name,
            path: dir.to_string_lossy().into_owned(),
            reason: "missing_or_invalid_version".into(),
        });
    }
    Ok(Some(InstalledSkillCandidate {
        dir: dir.to_path_buf(),
        frontmatter: fm,
    }))
}

pub fn parse_skill_frontmatter(skill_md_path: &Path) -> anyhow::Result<SkillFrontmatter> {
    let file = std::fs::File::open(skill_md_path)
        .with_context(|| format!("open {}", skill_md_path.display()))?;
    if !file.metadata()?.is_file() {
        anyhow::bail!("SKILL.md is not a regular file");
    }
    let mut bytes = Vec::new();
    file.take(MAX_SKILL_MD_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SKILL_MD_BYTES {
        anyhow::bail!("SKILL.md exceeds {MAX_SKILL_MD_BYTES}-byte limit");
    }
    let text = String::from_utf8(bytes).context("SKILL.md is not valid UTF-8")?;
    let yaml_block = extract_frontmatter_yaml(&text)?;
    let raw: RawFrontmatter =
        serde_yaml_ng::from_str(yaml_block).context("parse SKILL.md YAML frontmatter")?;
    let name = raw
        .name
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .context("SKILL.md frontmatter missing `name`")?;
    let homepage = raw
        .metadata
        .as_ref()
        .and_then(|m| m.openclaw.as_ref())
        .and_then(|o| o.homepage.as_deref())
        .or(raw.homepage.as_deref())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let version_raw = raw
        .metadata
        .as_ref()
        .and_then(|m| m.dcc_mcp.as_ref())
        .and_then(|d| d.version.as_ref())
        .or(raw.version.as_ref())
        .and_then(|v| match v {
            serde_yaml_ng::Value::String(s) => Some(s.trim().to_owned()),
            _ => None,
        });
    let version = version_raw
        .as_deref()
        .and_then(|raw| Version::parse(raw.strip_prefix('v').unwrap_or(raw)).ok());

    Ok(SkillFrontmatter {
        name,
        homepage,
        version,
        version_raw,
    })
}

fn extract_frontmatter_yaml(text: &str) -> anyhow::Result<&str> {
    let normalized = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = normalized.split_inclusive('\n');
    let Some(first) = lines.next() else {
        anyhow::bail!("empty SKILL.md");
    };
    if first.trim_end_matches(['\r', '\n']) != "---" {
        anyhow::bail!("SKILL.md missing opening frontmatter delimiter");
    }
    let start_offset = first.len();
    let mut offset = start_offset;
    for line in lines {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Ok(&normalized[start_offset..offset]);
        }
        offset += line.len();
    }
    anyhow::bail!("SKILL.md missing closing frontmatter delimiter")
}

pub fn replace_dir_transactional(target_dir: &Path, source_dir: &Path) -> anyhow::Result<()> {
    replace_dir_transactional_with_hook(target_dir, source_dir, |staging, target| {
        std::fs::rename(staging, target).map_err(anyhow::Error::from)
    })
}

fn replace_dir_transactional_with_hook<F>(
    target_dir: &Path,
    source_dir: &Path,
    promote: F,
) -> anyhow::Result<()>
where
    F: FnOnce(&Path, &Path) -> anyhow::Result<()>,
{
    let parent = target_dir
        .parent()
        .context("skill directory has no parent")?;
    let id = uuid::Uuid::new_v4();
    let staging_dir = parent.join(format!(".dcc-mcp-skill-stage-{id}"));
    let backup_dir = parent.join(format!(".dcc-mcp-skill-backup-{id}"));

    if let Err(err) = copy_dir_recursive_no_symlinks(source_dir, &staging_dir) {
        let _ = std::fs::remove_dir_all(&staging_dir);
        return Err(err);
    }

    if let Err(err) = std::fs::rename(target_dir, &backup_dir) {
        let _ = std::fs::remove_dir_all(&staging_dir);
        return Err(err).with_context(|| format!("backup existing skill {}", target_dir.display()));
    }

    if let Err(err) = promote(&staging_dir, target_dir) {
        let _ = std::fs::remove_dir_all(&staging_dir);
        return match std::fs::rename(&backup_dir, target_dir) {
            Ok(()) => Err(err).with_context(|| {
                format!(
                    "promote updated skill {} (rolled back to previous version)",
                    target_dir.display()
                )
            }),
            Err(restore_err) => Err(err).with_context(|| {
                format!(
                    "promote updated skill {} failed AND rollback restore failed ({restore_err}); previous version retained at {}",
                    target_dir.display(),
                    backup_dir.display()
                )
            }),
        };
    }

    let _ = std::fs::remove_dir_all(&backup_dir);
    Ok(())
}

fn copy_dir_recursive_no_symlinks(src: &Path, dst: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst)?;
    let mut entries: Vec<_> = std::fs::read_dir(src)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            anyhow::bail!(
                "refusing to copy symlink inside skill directory: {}",
                entry.path().display()
            );
        }
        let target = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive_no_symlinks(&entry.path(), &target)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn join_repo_path(base: &Url, suffix: &str) -> anyhow::Result<Url> {
    let mut url = base.clone();
    let existing = url.path().trim_end_matches('/');
    let suffix = suffix.trim_start_matches('/');
    url.set_path(&format!("{existing}/{suffix}"));
    Ok(url)
}

fn is_loopback_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url
            .host_str()
            .is_some_and(|host| matches!(host, "127.0.0.1" | "localhost" | "::1"))
}

#[allow(dead_code)]
fn _check_canonical_map(items: BTreeMap<String, PathBuf>) -> BTreeMap<String, PathBuf> {
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn skill_md(name: &str, homepage: Option<&str>, version: &str) -> String {
        let hp = homepage
            .map(|h| format!("  openclaw:\n    homepage: {h}\n"))
            .unwrap_or_default();
        format!(
            "---\nname: {name}\ndescription: test skill\nmetadata:\n  dcc-mcp:\n    version: \"{version}\"\n{hp}---\n\n# {name}\n"
        )
    }

    fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let buf = Vec::new();
        let cursor = std::io::Cursor::new(buf);
        let mut writer = zip::ZipWriter::new(cursor);
        let options = zip::write::SimpleFileOptions::default();
        for (name, content) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(content).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn official_url_and_redirect_validation_rejects_non_official_and_prereleases() {
        let official_base = Url::parse("https://github.com/dcc-mcp/dcc-mcp-agent-plugins").unwrap();
        assert!(validate_official_base_url(&official_base, false).is_ok());
        assert!(
            validate_official_base_url(&Url::parse("https://evil.example/dcc-mcp").unwrap(), false)
                .is_err()
        );
        assert!(
            validate_official_base_url(
                &Url::parse("http://github.com/dcc-mcp/dcc-mcp-agent-plugins").unwrap(),
                false
            )
            .is_err()
        );
        assert!(
            validate_official_base_url(
                &Url::parse("https://github.com/other-org/dcc-mcp-agent-plugins").unwrap(),
                false
            )
            .is_err()
        );

        let stable_tag =
            Url::parse("https://github.com/dcc-mcp/dcc-mcp-agent-plugins/releases/tag/v0.19.143")
                .unwrap();
        assert_eq!(
            validate_release_redirect_target(&official_base, &stable_tag, false).unwrap(),
            Version::parse("0.19.143").unwrap()
        );

        let pre_tag = Url::parse(
            "https://github.com/dcc-mcp/dcc-mcp-agent-plugins/releases/tag/v0.19.144-rc.1",
        )
        .unwrap();
        assert!(validate_release_redirect_target(&official_base, &pre_tag, false).is_err());

        let evil_redirect =
            Url::parse("https://evil.example/dcc-mcp/dcc-mcp-agent-plugins/releases/tag/v0.19.143")
                .unwrap();
        assert!(validate_release_redirect_target(&official_base, &evil_redirect, false).is_err());
    }

    #[test]
    fn sha256sums_verification_fails_closed_on_missing_or_mismatched_digest() {
        let bytes = b"official zip payload";
        let digest = hex::encode(Sha256::digest(bytes));
        let sums = format!("{digest}  dcc-mcp-agent-plugin-0.19.143.zip\n");

        let parsed =
            parse_sha256sums_for_asset(&sums, "dcc-mcp-agent-plugin-0.19.143.zip").unwrap();
        assert!(verify_bytes_sha256(bytes, &parsed).is_ok());
        assert!(verify_bytes_sha256(b"tampered", &parsed).is_err());
        assert!(parse_sha256sums_for_asset(&sums, "dcc-mcp-agent-plugin-0.19.144.zip").is_err());
        assert!(parse_sha256sums_for_asset("", "dcc-mcp-agent-plugin-0.19.143.zip").is_err());
    }

    #[test]
    fn zip_unpack_rejects_path_traversal_and_symlinks() {
        let traversal_zip = build_zip(&[("../evil.txt", b"boom")]);
        let dest = tempfile::tempdir().unwrap();
        assert!(unpack_verified_zip(&traversal_zip, dest.path()).is_err());

        let mut buf = Vec::new();
        {
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let symlink_opts = zip::write::SimpleFileOptions::default();
            writer
                .add_symlink("dcc-mcp/skills/dcc-mcp/link", "/etc/passwd", symlink_opts)
                .unwrap();
            writer.finish().unwrap();
        }
        assert!(unpack_verified_zip(&buf, dest.path()).is_err());
    }

    #[test]
    fn ownership_check_requires_exact_name_homepage_and_lower_semver() {
        let temp = tempfile::tempdir().unwrap();
        let official_dir = temp.path().join("dcc-mcp");
        std::fs::create_dir_all(&official_dir).unwrap();
        std::fs::write(
            official_dir.join("SKILL.md"),
            skill_md(
                "dcc-mcp",
                Some(&official_homepage_for_slug("dcc-mcp")),
                "0.19.140",
            ),
        )
        .unwrap();
        let candidate = inspect_installed_skill(&official_dir).unwrap().unwrap();
        assert_eq!(candidate.frontmatter.name, "dcc-mcp");
        assert_eq!(
            candidate.frontmatter.version,
            Some(Version::parse("0.19.140").unwrap())
        );

        let wrong_homepage = temp.path().join("forked");
        std::fs::create_dir_all(&wrong_homepage).unwrap();
        std::fs::write(
            wrong_homepage.join("SKILL.md"),
            skill_md("dcc-mcp", Some("https://github.com/fork/repo"), "0.1.0"),
        )
        .unwrap();
        let err = inspect_installed_skill(&wrong_homepage).unwrap_err();
        assert_eq!(err.reason, "ownership_mismatch");

        let missing_homepage = temp.path().join("no-hp");
        std::fs::create_dir_all(&missing_homepage).unwrap();
        std::fs::write(
            missing_homepage.join("SKILL.md"),
            skill_md("dcc-mcp", None, "0.1.0"),
        )
        .unwrap();
        let err = inspect_installed_skill(&missing_homepage).unwrap_err();
        assert_eq!(err.reason, "ownership_mismatch");

        let third_party = temp.path().join("custom");
        std::fs::create_dir_all(&third_party).unwrap();
        std::fs::write(
            third_party.join("SKILL.md"),
            skill_md(
                "my-custom-skill",
                Some(&official_homepage_for_slug("dcc-mcp")),
                "0.1.0",
            ),
        )
        .unwrap();
        assert!(inspect_installed_skill(&third_party).unwrap().is_none());
    }

    #[test]
    fn transactional_swap_rolls_back_on_promotion_failure() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("dcc-mcp");
        let source = temp.path().join("source-dcc-mcp");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(target.join("SKILL.md"), b"old version").unwrap();
        std::fs::write(source.join("SKILL.md"), b"new version").unwrap();

        let err = replace_dir_transactional_with_hook(&target, &source, |_, _| {
            anyhow::bail!("simulated promotion failure")
        })
        .unwrap_err();
        assert!(err.to_string().contains("rolled back"));
        assert_eq!(
            std::fs::read(target.join("SKILL.md")).unwrap(),
            b"old version"
        );

        // Now perform a real swap and confirm new version lands cleanly without leftovers.
        replace_dir_transactional(&target, &source).unwrap();
        assert_eq!(
            std::fs::read(target.join("SKILL.md")).unwrap(),
            b"new version"
        );
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 2);
    }

    #[test]
    fn roots_discovery_covers_all_17_roots_and_env_overrides() {
        let home = Path::new("/tmp/test-home");
        let codex = Path::new("/tmp/custom-codex");
        let claude = Path::new("/tmp/custom-claude");
        let xdg = Path::new("/tmp/custom-xdg");
        let roots = discover_skill_roots_for(Some(home), Some(codex), Some(claude), Some(xdg));
        assert_eq!(UNIFIED_HOME_SKILL_ROOTS.len(), 17);
        for rel in UNIFIED_HOME_SKILL_ROOTS {
            assert!(roots.contains(&home.join(rel)), "missing {rel}");
        }
        assert!(roots.contains(&codex.join("skills")));
        assert!(roots.contains(&claude.join("skills")));
        assert!(roots.contains(&xdg.join("opencode").join("skills")));
        assert!(roots.contains(&xdg.join("agents").join("skills")));
    }

    #[tokio::test]
    async fn end_to_end_skill_sync_check_and_apply_against_local_release_server() {
        use axum::{Router, http::header, response::Redirect, routing::get};
        use tokio::sync::oneshot;

        let zip_bytes = build_zip(&[
            (
                "dcc-mcp/skills/dcc-mcp/SKILL.md",
                skill_md(
                    "dcc-mcp",
                    Some(&official_homepage_for_slug("dcc-mcp")),
                    "0.19.143",
                )
                .as_bytes(),
            ),
            (
                "dcc-mcp/skills/dcc-mcp/references/GUIDE.md",
                b"# updated guide\n",
            ),
        ]);
        let sha = hex::encode(Sha256::digest(&zip_bytes));
        let sums = format!("{sha}  dcc-mcp-agent-plugin-0.19.143.zip\n");

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{addr}/dcc-mcp/dcc-mcp-agent-plugins");

        let redirect_target = format!("{base}/releases/tag/v0.19.143");
        let app = Router::new()
            .route(
                "/dcc-mcp/dcc-mcp-agent-plugins/releases/latest",
                get(move || async move { Redirect::temporary(&redirect_target) }),
            )
            .route(
                "/dcc-mcp/dcc-mcp-agent-plugins/releases/download/v0.19.143/SHA256SUMS",
                get(move || async move { sums.clone() }),
            )
            .route(
                "/dcc-mcp/dcc-mcp-agent-plugins/releases/download/v0.19.143/dcc-mcp-agent-plugin-0.19.143.zip",
                get(move || async move { ([(header::CONTENT_TYPE, "application/zip")], zip_bytes.clone()) }),
            );

        let (tx, rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await
                .unwrap();
        });

        let home = tempfile::tempdir().unwrap();
        let shared = home.path().join(".agents/skills/dcc-mcp");
        let fork = home.path().join(".claude/skills/dcc-mcp-fork");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::create_dir_all(&fork).unwrap();
        std::fs::write(
            shared.join("SKILL.md"),
            skill_md(
                "dcc-mcp",
                Some(&official_homepage_for_slug("dcc-mcp")),
                "0.19.140",
            ),
        )
        .unwrap();
        std::fs::write(
            fork.join("SKILL.md"),
            skill_md("dcc-mcp", Some("https://example.com/fork"), "0.1.0"),
        )
        .unwrap();

        let roots = discover_skill_roots_for(Some(home.path()), None, None, None);
        let base_url = Url::parse(&base).unwrap();

        let check = sync_skills_in_roots(&base_url, true, &roots, SkillSyncMode::Check)
            .await
            .unwrap();
        assert_eq!(check.status, "updates_available");
        assert_eq!(check.skills_outdated, 1);
        assert_eq!(check.skills_refreshed, 0);
        assert!(!check.reload_required);

        let applied = sync_skills_in_roots(&base_url, true, &roots, SkillSyncMode::Apply)
            .await
            .unwrap();
        assert_eq!(applied.status, "refreshed");
        assert!(applied.sha256_verified);
        assert_eq!(applied.skills_refreshed, 1);
        assert!(applied.reload_required);
        assert!(shared.join("references/GUIDE.md").is_file());
        assert_eq!(
            parse_skill_frontmatter(&shared.join("SKILL.md"))
                .unwrap()
                .version,
            Some(Version::parse("0.19.143").unwrap())
        );
        // Forked skill must remain untouched.
        assert_eq!(
            parse_skill_frontmatter(&fork.join("SKILL.md"))
                .unwrap()
                .version,
            Some(Version::parse("0.1.0").unwrap())
        );

        let _ = tx.send(());
        let _ = server.await;
    }

    fn build_tgz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        {
            let mut builder = tar::Builder::new(&mut gz);
            for (name, content) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(content.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, *name, *content).unwrap();
            }
            builder.finish().unwrap();
        }
        gz.finish().unwrap()
    }

    #[tokio::test]
    async fn tgz_fallback_and_per_skill_version_alignment_work_together() {
        use axum::{Router, response::Redirect, routing::get};
        use tokio::sync::oneshot;

        // Release tag is v0.19.141, while archive copy of dcc-mcp stays at 0.19.140
        // and dcc-cua is bumped to 0.19.141 inside package/skills/.
        let tgz_bytes = build_tgz(&[
            (
                "package/skills/dcc-mcp/SKILL.md",
                skill_md(
                    "dcc-mcp",
                    Some(&official_homepage_for_slug("dcc-mcp")),
                    "0.19.140",
                )
                .as_bytes(),
            ),
            (
                "package/skills/dcc-cua/SKILL.md",
                skill_md(
                    "dcc-cua",
                    Some(&official_homepage_for_slug("dcc-cua")),
                    "0.19.141",
                )
                .as_bytes(),
            ),
        ]);
        let sha = hex::encode(Sha256::digest(&tgz_bytes));
        let sums = format!("{sha}  dcc-mcp-skills-0.19.141.tgz\n");

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{addr}/dcc-mcp/dcc-mcp-agent-plugins");
        let redirect_target = format!("{base}/releases/tag/v0.19.141");
        let app = Router::new()
            .route(
                "/dcc-mcp/dcc-mcp-agent-plugins/releases/latest",
                get(move || async move { Redirect::temporary(&redirect_target) }),
            )
            .route(
                "/dcc-mcp/dcc-mcp-agent-plugins/releases/download/v0.19.141/SHA256SUMS",
                get(move || async move { sums.clone() }),
            )
            .route(
                "/dcc-mcp/dcc-mcp-agent-plugins/releases/download/v0.19.141/dcc-mcp-skills-0.19.141.tgz",
                get(move || async move { tgz_bytes.clone() }),
            );

        let (tx, rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await
                .unwrap();
        });

        let home = tempfile::tempdir().unwrap();
        let mcp_dir = home.path().join(".agents/skills/dcc-mcp");
        let cua_dir = home.path().join(".agents/skills/dcc-cua");
        std::fs::create_dir_all(&mcp_dir).unwrap();
        std::fs::create_dir_all(&cua_dir).unwrap();
        std::fs::write(
            mcp_dir.join("SKILL.md"),
            skill_md(
                "dcc-mcp",
                Some(&official_homepage_for_slug("dcc-mcp")),
                "0.19.140",
            ),
        )
        .unwrap();
        std::fs::write(
            cua_dir.join("SKILL.md"),
            skill_md(
                "dcc-cua",
                Some(&official_homepage_for_slug("dcc-cua")),
                "0.19.140",
            ),
        )
        .unwrap();

        let roots = discover_skill_roots_for(Some(home.path()), None, None, None);
        let base_url = Url::parse(&base).unwrap();

        let check = sync_skills_in_roots(&base_url, true, &roots, SkillSyncMode::Check)
            .await
            .unwrap();
        assert_eq!(check.status, "updates_available");
        assert!(check.sha256_verified);
        assert_eq!(check.skills_outdated, 1);
        assert_eq!(check.outdated[0].name, "dcc-cua");

        let applied = sync_skills_in_roots(&base_url, true, &roots, SkillSyncMode::Apply)
            .await
            .unwrap();
        assert_eq!(applied.status, "refreshed");
        assert_eq!(applied.skills_refreshed, 1);
        assert_eq!(applied.refreshed[0].name, "dcc-cua");
        assert!(applied.reload_required);

        let _ = tx.send(());
        let _ = server.await;
    }

    #[tokio::test]
    async fn partial_multi_skill_failure_preserves_committed_refreshes_and_reload_flag() {
        use axum::{Router, response::Redirect, routing::get};
        use tokio::sync::oneshot;

        let zip_bytes = build_zip(&[
            (
                "dcc-mcp/skills/dcc-cua/SKILL.md",
                skill_md(
                    "dcc-cua",
                    Some(&official_homepage_for_slug("dcc-cua")),
                    "0.19.143",
                )
                .as_bytes(),
            ),
            (
                "dcc-mcp/skills/dcc-mcp/SKILL.md",
                skill_md(
                    "dcc-mcp",
                    Some(&official_homepage_for_slug("dcc-mcp")),
                    "0.19.143",
                )
                .as_bytes(),
            ),
        ]);
        let sha = hex::encode(Sha256::digest(&zip_bytes));
        let sums = format!("{sha}  dcc-mcp-agent-plugin-0.19.143.zip\n");

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{addr}/dcc-mcp/dcc-mcp-agent-plugins");
        let redirect_target = format!("{base}/releases/tag/v0.19.143");
        let app = Router::new()
            .route(
                "/dcc-mcp/dcc-mcp-agent-plugins/releases/latest",
                get(move || async move { Redirect::temporary(&redirect_target) }),
            )
            .route(
                "/dcc-mcp/dcc-mcp-agent-plugins/releases/download/v0.19.143/SHA256SUMS",
                get(move || async move { sums.clone() }),
            )
            .route(
                "/dcc-mcp/dcc-mcp-agent-plugins/releases/download/v0.19.143/dcc-mcp-agent-plugin-0.19.143.zip",
                get(move || async move { zip_bytes.clone() }),
            );

        let (tx, rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await
                .unwrap();
        });

        let home = tempfile::tempdir().unwrap();
        let cua_dir = home.path().join(".agents/skills/dcc-cua");
        let mcp_dir = home.path().join(".agents/skills/dcc-mcp");
        std::fs::create_dir_all(&cua_dir).unwrap();
        std::fs::create_dir_all(&mcp_dir).unwrap();
        std::fs::write(
            cua_dir.join("SKILL.md"),
            skill_md(
                "dcc-cua",
                Some(&official_homepage_for_slug("dcc-cua")),
                "0.19.140",
            ),
        )
        .unwrap();
        std::fs::write(
            mcp_dir.join("SKILL.md"),
            skill_md(
                "dcc-mcp",
                Some(&official_homepage_for_slug("dcc-mcp")),
                "0.19.140",
            ),
        )
        .unwrap();

        let roots = discover_skill_roots_for(Some(home.path()), None, None, None);
        let base_url = Url::parse(&base).unwrap();
        let mut calls = 0_usize;
        let report = sync_skills_with_swapper(
            &base_url,
            true,
            &roots,
            SkillSyncMode::Apply,
            |target, source| {
                calls += 1;
                if calls == 2 {
                    anyhow::bail!("simulated failure on second skill");
                }
                replace_dir_transactional(target, source)
            },
        )
        .await
        .unwrap();

        assert_eq!(report.status, "partial_failure");
        assert_eq!(report.skills_refreshed, 1);
        assert_eq!(report.refreshed.len(), 1);
        assert!(report.reload_required);
        assert!(
            report
                .error
                .as_deref()
                .is_some_and(|e| e.contains("simulated failure"))
        );

        let _ = tx.send(());
        let _ = server.await;
    }

    #[test]
    fn canonical_containment_skips_symlinks_resolving_outside_selected_roots() {
        let temp = tempfile::tempdir().unwrap();
        let root_a = temp.path().join("home/.agents/skills");
        let root_b = temp.path().join("home/.claude/skills");
        let outside = temp.path().join("external-repo/dcc-cua");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let inside = root_a.join("dcc-mcp");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::write(
            inside.join("SKILL.md"),
            skill_md(
                "dcc-mcp",
                Some(&official_homepage_for_slug("dcc-mcp")),
                "0.19.140",
            ),
        )
        .unwrap();
        std::fs::write(
            outside.join("SKILL.md"),
            skill_md(
                "dcc-cua",
                Some(&official_homepage_for_slug("dcc-cua")),
                "0.19.140",
            ),
        )
        .unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&inside, root_b.join("dcc-mcp")).unwrap();
            std::os::unix::fs::symlink(&outside, root_b.join("dcc-cua")).unwrap();
        }
        #[cfg(windows)]
        {
            // Junctions work on Windows without Developer Mode privileges.
            let _ = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    root_b.join("dcc-mcp").to_str().unwrap(),
                    inside.to_str().unwrap(),
                ])
                .output();
            let _ = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    root_b.join("dcc-cua").to_str().unwrap(),
                    outside.to_str().unwrap(),
                ])
                .output();
        }

        let discovery = discover_unique_skill_dirs(&[root_a, root_b]);
        let canon_inside = std::fs::canonicalize(&inside).unwrap();
        assert_eq!(discovery.skill_dirs, vec![canon_inside]);
        if let Ok(canon_outside) = std::fs::canonicalize(&outside)
            && !discovery.external_symlinks.is_empty()
        {
            assert!(discovery.external_symlinks.contains(&canon_outside));
        }
    }

    #[test]
    fn rollback_reports_backup_location_if_restore_also_fails() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("dcc-mcp");
        let source = temp.path().join("source-dcc-mcp");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(target.join("SKILL.md"), b"old version").unwrap();
        std::fs::write(source.join("SKILL.md"), b"new version").unwrap();

        let err = replace_dir_transactional_with_hook(&target, &source, |_, blocked_target| {
            // Occupy target with a directory so rename(backup -> target) fails too.
            std::fs::create_dir_all(blocked_target.join("blocker")).unwrap();
            anyhow::bail!("simulated promotion failure")
        })
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("rollback restore failed"), "{msg}");
        assert!(msg.contains("previous version retained at"), "{msg}");
    }
}
