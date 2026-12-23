//! Shared CLI release domain rules and artifact helpers.
//!
//! Pure domain helpers: safe ids, strict semver, relative path validation,
//! reading `versionSource` from JSON or TOML (`Cargo.toml`), SHA-256 digests,
//! artifact metadata, and `PATH` probing (including Windows `.exe` / `.cmd` /
//! `.bat` shims).

use std::cmp::Ordering;
use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{CliReleaseError, Result};

/// Fixed target suffix used in standardized Windows x86_64 CLI archives.
pub const WINDOWS_X64_ARCHIVE_SUFFIX: &str = "windows-x86_64";

/// Fixed target suffix used in standardized Linux x86_64 CLI archives.
pub const LINUX_X64_ARCHIVE_SUFFIX: &str = "linux-x86_64";

/// Fixed target suffix used in standardized Linux aarch64 CLI archives.
pub const LINUX_AARCH64_ARCHIVE_SUFFIX: &str = "linux-aarch64";

/// Standard checksum manifest file name inside every CLI release bundle.
pub const CHECKSUMS_FILE_NAME: &str = "SHA256SUMS.txt";

/// Supported target platforms for the `eucli-cli` release channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum TargetPlatform {
    /// Windows x86_64 (`.zip` + standalone `<exe>.exe`).
    #[serde(rename = "windows-x86_64")]
    WindowsX86_64,
    /// Linux x86_64 (`.tar.gz` + standalone `<exe>-linux-x86_64`).
    #[serde(rename = "linux-x86_64")]
    LinuxX86_64,
    /// Linux ARM64 / aarch64 (`.tar.gz` + standalone `<exe>-linux-aarch64`).
    #[serde(rename = "linux-aarch64")]
    LinuxAarch64,
}

impl TargetPlatform {
    /// All supported platforms in canonical ordering.
    pub const ALL: [TargetPlatform; 3] = [
        TargetPlatform::WindowsX86_64,
        TargetPlatform::LinuxX86_64,
        TargetPlatform::LinuxAarch64,
    ];

    /// Canonical string identifier for this platform.
    pub fn as_str(self) -> &'static str {
        match self {
            TargetPlatform::WindowsX86_64 => WINDOWS_X64_ARCHIVE_SUFFIX,
            TargetPlatform::LinuxX86_64 => LINUX_X64_ARCHIVE_SUFFIX,
            TargetPlatform::LinuxAarch64 => LINUX_AARCH64_ARCHIVE_SUFFIX,
        }
    }

    /// Detect the target platform matching the current host OS and CPU architecture.
    pub fn host() -> Option<TargetPlatform> {
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        {
            Some(TargetPlatform::WindowsX86_64)
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            Some(TargetPlatform::LinuxX86_64)
        }
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        {
            Some(TargetPlatform::LinuxAarch64)
        }
        #[cfg(not(any(
            all(target_os = "windows", target_arch = "x86_64"),
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "linux", target_arch = "aarch64")
        )))]
        {
            None
        }
    }

    /// Whether this target uses Windows packaging conventions (`.zip`).
    pub fn is_windows(self) -> bool {
        matches!(self, TargetPlatform::WindowsX86_64)
    }

    /// Whether this target uses Linux packaging conventions (`.tar.gz`).
    pub fn is_linux(self) -> bool {
        matches!(
            self,
            TargetPlatform::LinuxX86_64 | TargetPlatform::LinuxAarch64
        )
    }

    /// Standardized archive file name for this platform:
    /// - Windows: `<id>-v<version>-windows-x86_64.zip`
    /// - Linux: `<id>-v<version>-<platform>.tar.gz`
    pub fn archive_name(self, id: &str, version: &str) -> String {
        if self.is_windows() {
            format!("{id}-v{version}-{}.zip", self.as_str())
        } else {
            format!("{id}-v{version}-{}.tar.gz", self.as_str())
        }
    }

    /// Standalone executable asset file name inside the release bundle:
    /// - Windows: `<windowsExecutable>` (preserved verbatim for backward compatibility)
    /// - Linux: `<linuxExecutable>-<platform>` (avoids name collision between x86_64 and aarch64)
    pub fn standalone_executable_name(self, internal_exe_name: &str) -> String {
        if self.is_windows() {
            internal_exe_name.to_string()
        } else {
            format!("{internal_exe_name}-{}", self.as_str())
        }
    }
}

impl fmt::Display for TargetPlatform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TargetPlatform {
    type Err = CliReleaseError;

    fn from_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "windows-x86_64" | "windows-x64" => Ok(TargetPlatform::WindowsX86_64),
            "linux-x86_64" | "linux-x64" | "linux-amd64" => Ok(TargetPlatform::LinuxX86_64),
            "linux-aarch64" | "linux-arm64" => Ok(TargetPlatform::LinuxAarch64),
            other => Err(CliReleaseError::Validation(format!(
                "不支持的目标平台：{other}（支持：windows-x86_64、linux-x86_64、linux-aarch64）"
            ))),
        }
    }
}

/// Facts about a packaged artifact file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactFacts {
    /// Absolute artifact path.
    pub path: PathBuf,
    /// Artifact file name without directories.
    pub file_name: String,
    /// Artifact size in bytes.
    pub size_bytes: u64,
    /// Lower-case hex SHA-256 digest.
    pub sha256: String,
}

/// Validate a strict GitHub `owner/repo` slug (without URL scheme or `.git` suffix).
pub fn validate_github_owner_repo(raw: &str, field: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliReleaseError::Validation(format!(
            "{field} 不能为空（期望 owner/repo）"
        )));
    }
    if trimmed.contains("://") || trimmed.contains('@') || trimmed.contains(':') {
        return Err(CliReleaseError::Validation(format!(
            "{field} 必须是 owner/repo 格式：{trimmed}"
        )));
    }
    parse_owner_repo_segments(trimmed, field)
}

/// Parse a GitHub repository identifier into canonical `owner/repo` form.
///
/// Supports:
/// - `owner/repo`
/// - `https://github.com/owner/repo` / `https://github.com/owner/repo.git`
/// - `git@github.com:owner/repo` / `git@github.com:owner/repo.git`
/// - `ssh://git@github.com/owner/repo` / `ssh://git@github.com/owner/repo.git`
pub fn parse_github_owner_repo(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliReleaseError::Validation(
            "GitHub 仓库标识不能为空（期望 owner/repo 或 GitHub 远程地址）".to_string(),
        ));
    }
    if let Some(slug) = extract_github_remote_slug(trimmed) {
        return parse_owner_repo_segments(slug, "GitHub 仓库地址");
    }
    if trimmed.contains("://") || trimmed.contains('@') || trimmed.contains(':') {
        return Err(CliReleaseError::Validation(format!(
            "仅支持 GitHub 仓库地址（支持 owner/repo、https://github.com/owner/repo、git@github.com:owner/repo、ssh://git@github.com/owner/repo）：{trimmed}"
        )));
    }
    parse_owner_repo_segments(trimmed, "GitHub 仓库标识")
}

/// Resolve `owner/repo` from `git -C <repo_dir> remote get-url origin`.
///
/// Fails fast with a clear Chinese error if `repo_dir` has no `origin` remote
/// or if `origin` does not point to GitHub.
pub fn resolve_git_origin_repo(repo_dir: &Path) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_dir)
        .args(["remote", "get-url", "origin"])
        .output()
        .map_err(|error| {
            CliReleaseError::Runner(format!("执行 git remote get-url origin 失败：{error}"))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        let suffix = if detail.is_empty() {
            String::new()
        } else {
            format!("：{detail}")
        };
        return Err(CliReleaseError::Validation(format!(
            "无法从仓库 {} 读取 git origin 远程地址（请确认已配置 GitHub origin 或显式指定 --release-repo <OWNER/REPO>）{suffix}",
            repo_dir.display()
        )));
    }

    let remote_url = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if remote_url.is_empty() {
        return Err(CliReleaseError::Validation(format!(
            "仓库 {} 的 git origin 远程地址为空（请配置 GitHub origin 或显式指定 --release-repo <OWNER/REPO>）",
            repo_dir.display()
        )));
    }

    let slug = extract_github_remote_slug(&remote_url).ok_or_else(|| {
        CliReleaseError::Validation(format!(
            "仓库 {} 的 git origin 不是 GitHub 远程地址（实际：{remote_url}）；仅支持 https://github.com/、git@github.com: 或 ssh://git@github.com/，请改用 GitHub 远程地址或显式指定 --release-repo <OWNER/REPO>",
            repo_dir.display()
        ))
    })?;

    parse_owner_repo_segments(slug, "git origin 远程地址").map_err(|_| {
        CliReleaseError::Validation(format!(
            "仓库 {} 的 git origin 不是有效的 GitHub 仓库地址（实际：{remote_url}）；请检查 origin 配置或显式指定 --release-repo <OWNER/REPO>",
            repo_dir.display()
        ))
    })
}

fn extract_github_remote_slug(trimmed: &str) -> Option<&str> {
    let rest = strip_ascii_prefix(trimmed, "https://github.com/")
        .or_else(|| strip_ascii_prefix(trimmed, "ssh://git@github.com/"))
        .or_else(|| strip_ascii_prefix(trimmed, "git@github.com:"))?;
    let without_trailing_slash = rest.trim_end_matches('/');
    Some(strip_git_suffix(without_trailing_slash))
}

fn strip_ascii_prefix<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    if input.len() >= prefix.len()
        && input.is_char_boundary(prefix.len())
        && input[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&input[prefix.len()..])
    } else {
        None
    }
}

fn strip_git_suffix(slug: &str) -> &str {
    if slug.len() >= 4
        && slug.is_char_boundary(slug.len() - 4)
        && slug[slug.len() - 4..].eq_ignore_ascii_case(".git")
    {
        &slug[..slug.len() - 4]
    } else {
        slug
    }
}

fn parse_owner_repo_segments(slug: &str, field: &str) -> Result<String> {
    let mut parts = slug.split('/');
    let Some(owner) = parts.next() else {
        return Err(CliReleaseError::Validation(format!(
            "{field} 无效（期望 owner/repo）：{slug}"
        )));
    };
    let Some(repo) = parts.next() else {
        return Err(CliReleaseError::Validation(format!(
            "{field} 无效（期望 owner/repo）：{slug}"
        )));
    };
    if parts.next().is_some()
        || !is_valid_github_segment(owner)
        || !is_valid_github_segment(repo)
        || owner.starts_with('-')
        || owner.ends_with('-')
    {
        return Err(CliReleaseError::Validation(format!(
            "{field} 无效（期望 owner/repo）：{slug}"
        )));
    }
    Ok(format!("{owner}/{repo}"))
}

fn is_valid_github_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && !segment.starts_with('.')
        && !segment.ends_with('.')
        && segment.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
}

/// Whether `value` is a safe CLI id (`^[A-Za-z0-9_-]+$` after trimming).
pub fn is_safe_id(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && trimmed.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '_' || character == '-'
        })
}

/// Parse a strict `x.y.z` version (no leading zeroes); returns the trimmed text.
pub fn parse_semver_strict(raw: &str) -> Option<String> {
    let value = raw.trim();
    let segments: Vec<&str> = value.split('.').collect();
    if segments.len() != 3 {
        return None;
    }
    let valid = segments.iter().all(|segment| {
        !segment.is_empty()
            && segment.chars().all(|character| character.is_ascii_digit())
            && (*segment == "0" || !segment.starts_with('0'))
    });
    valid.then(|| value.to_string())
}

/// Compare two strict `x.y.z` versions.
pub fn compare_semver_strict(left: &str, right: &str) -> Result<Ordering> {
    let left_version = parse_semver_strict(left).ok_or_else(|| {
        CliReleaseError::Validation(format!("版本号必须是 x.y.z 格式: {left} / {right}"))
    })?;
    let right_version = parse_semver_strict(right).ok_or_else(|| {
        CliReleaseError::Validation(format!("版本号必须是 x.y.z 格式: {left} / {right}"))
    })?;
    for (left_segment, right_segment) in left_version.split('.').zip(right_version.split('.')) {
        let ordering = compare_numeric_segment(left_segment, right_segment);
        if ordering != Ordering::Equal {
            return Ok(ordering);
        }
    }
    Ok(Ordering::Equal)
}

fn compare_numeric_segment(left: &str, right: &str) -> Ordering {
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

/// Standard archive file name for a Windows x86_64 CLI tool:
/// `<id>-v<version>-windows-x86_64.zip`.
pub fn standard_archive_name(id: &str, version: &str) -> String {
    TargetPlatform::WindowsX86_64.archive_name(id, version)
}

/// Normalize a manifest-declared relative path to forward slashes.
///
/// Rejects empty values, absolute paths (including Windows drive prefixes)
/// and `.` / `..` / empty segments.
pub fn normalize_relative_path(value: &str, field: &str) -> Result<String> {
    let normalized = value.trim().replace('\\', "/");
    if normalized.is_empty() {
        return Err(CliReleaseError::Validation(format!("{field} 不能为空")));
    }
    if normalized.starts_with('/') || has_windows_drive_prefix(&normalized) {
        return Err(CliReleaseError::Validation(format!(
            "{field} 不允许是绝对路径：{normalized}"
        )));
    }
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(CliReleaseError::Validation(format!(
                "{field} 不安全：{normalized}"
            )));
        }
    }
    Ok(normalized)
}

/// Validate a single-segment file name (no directory separators, no `.` or `..`).
pub fn normalize_single_filename(value: &str, field: &str) -> Result<String> {
    let normalized = normalize_relative_path(value, field)?;
    if normalized.contains('/') {
        return Err(CliReleaseError::Validation(format!(
            "{field} 必须是单段文件名（不允许包含子目录）：{normalized}"
        )));
    }
    Ok(normalized)
}

pub(crate) fn has_windows_drive_prefix(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Hash a file with SHA-256 and return the lower-case hex digest.
pub fn sha256_file_hex(file_path: &Path) -> Result<String> {
    let mut file = fs::File::open(file_path).map_err(|error| {
        CliReleaseError::io(format!("打开文件失败：{}", file_path.display()), error)
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            CliReleaseError::io(format!("读取文件失败：{}", file_path.display()), error)
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Read and validate the version declared by `versionSource` under `root`.
///
/// Supports both JSON files (top-level `"version"`) and TOML files such as
/// `Cargo.toml` (`[package].version`, falling back to top-level `version`).
pub fn read_version(root: &Path, version_source: &str) -> Result<String> {
    let source = normalize_relative_path(version_source, "versionSource")?;
    let file = root.join(&source);
    let text = fs::read_to_string(&file).map_err(|error| {
        CliReleaseError::Validation(format!("读取 versionSource（{source}）失败：{error}"))
    })?;

    let ext = Path::new(&source)
        .extension()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase);

    let raw_version = match ext.as_deref() {
        Some("toml") => read_version_from_toml(&text, &source)?,
        Some("json") => read_version_from_json(&text, &source)?,
        _ => {
            return Err(CliReleaseError::Validation(format!(
                "versionSource 只支持 .json 或 .toml 文件：{source}"
            )));
        }
    };

    let version = parse_semver_strict(&raw_version).ok_or_else(|| {
        let detail = if raw_version.trim().is_empty() {
            "(empty)".to_string()
        } else {
            raw_version.trim().to_string()
        };
        CliReleaseError::Validation(format!("versionSource 版本无效：{detail}"))
    })?;
    Ok(version)
}

fn read_version_from_json(text: &str, source: &str) -> Result<String> {
    let payload: serde_json::Value = serde_json::from_str(text).map_err(|error| {
        CliReleaseError::Validation(format!("解析 versionSource（{source}）失败：{error}"))
    })?;
    Ok(payload.get("version").map(scalar_text).unwrap_or_default())
}

fn read_version_from_toml(text: &str, source: &str) -> Result<String> {
    let payload: toml::Value = toml::from_str(text).map_err(|error| {
        CliReleaseError::Validation(format!("解析 versionSource（{source}）失败：{error}"))
    })?;
    let from_package = payload
        .get("package")
        .and_then(|pkg| pkg.get("version"))
        .and_then(toml::Value::as_str);
    if let Some(version) = from_package {
        return Ok(version.to_string());
    }
    let from_root = payload.get("version").and_then(toml::Value::as_str);
    Ok(from_root.unwrap_or_default().to_string())
}

/// Collect facts about a non-empty artifact file.
pub fn artifact_facts(artifact_path: &Path) -> Result<ArtifactFacts> {
    if artifact_path.to_string_lossy().trim().is_empty() {
        return Err(CliReleaseError::Package("缺少成品路径".to_string()));
    }
    let resolved = std::path::absolute(artifact_path).map_err(|error| {
        CliReleaseError::io(
            format!("解析成品路径失败：{}", artifact_path.display()),
            error,
        )
    })?;
    let metadata = fs::metadata(&resolved)
        .map_err(|_| CliReleaseError::Package(format!("成品文件不存在：{}", resolved.display())))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(CliReleaseError::Package(format!(
            "成品必须是非空文件：{}",
            resolved.display()
        )));
    }
    let file_name = resolved
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(ArtifactFacts {
        sha256: sha256_file_hex(&resolved)?,
        path: resolved,
        file_name,
        size_bytes: metadata.len(),
    })
}

/// Whether `haystack` contains `version` as a bounded version token
/// (not immediately preceded or followed by an ASCII digit or dot).
///
/// Prevents `"0.1.1"` from falsely matching `"0.1.10"` or `"10.1.1"`.
pub fn contains_version_token(haystack: &str, version: &str) -> bool {
    if version.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let vlen = version.len();
    let mut start = 0;
    while let Some(offset) = haystack[start..].find(version) {
        let idx = start + offset;
        let left_ok = idx == 0 || !is_version_char(bytes[idx - 1]);
        let right_idx = idx + vlen;
        let right_ok = right_idx == bytes.len() || !is_version_char(bytes[right_idx]);
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn is_version_char(byte: u8) -> bool {
    byte.is_ascii_digit() || byte == b'.'
}

/// Current UTC time formatted as RFC 3339 with millisecond precision.
pub fn now_rfc3339_utc() -> String {
    let now = time::OffsetDateTime::now_utc();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        now.year(),
        now.month() as u8,
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        now.millisecond()
    )
}

/// Resolve an executable by name (or path) through the `PATH` environment variable.
pub fn resolve_executable_in_path(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    let dirs: Vec<PathBuf> = env::split_paths(&path_var)
        .filter(|dir| !dir.as_os_str().is_empty())
        .collect();
    resolve_executable_in_dirs(name, &dirs)
}

/// Resolve an executable by name (or path) by probing `dirs` in order.
pub fn resolve_executable_in_dirs(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = Path::new(trimmed);
    if candidate.is_absolute()
        || candidate.components().count() > 1
        || has_windows_drive_prefix(trimmed)
    {
        return executable_candidates(trimmed)
            .into_iter()
            .map(PathBuf::from)
            .find(|path| path.is_file());
    }
    dirs.iter().find_map(|dir| {
        executable_candidates(trimmed)
            .into_iter()
            .map(|candidate| dir.join(candidate))
            .find(|path| path.is_file())
    })
}

#[cfg(windows)]
fn executable_candidates(name: &str) -> Vec<String> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".exe") || lower.ends_with(".cmd") || lower.ends_with(".bat") {
        return vec![name.to_string()];
    }
    vec![
        format!("{name}.exe"),
        format!("{name}.cmd"),
        format!("{name}.bat"),
        name.to_string(),
    ]
}

#[cfg(not(windows))]
fn executable_candidates(name: &str) -> Vec<String> {
    vec![name.to_string()]
}

fn scalar_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_ids_and_strict_versions() {
        assert!(is_safe_id("eucli-cf_2"));
        assert!(!is_safe_id(""));
        assert!(!is_safe_id("a/b"));
        assert_eq!(parse_semver_strict(" 1.2.3 ").as_deref(), Some("1.2.3"));
        assert_eq!(parse_semver_strict("1.2"), None);
        assert_eq!(parse_semver_strict("v1.2.3"), None);
        assert_eq!(parse_semver_strict("01.2.3"), None);
        assert_eq!(parse_semver_strict("0.10.0").as_deref(), Some("0.10.0"));
    }

    #[test]
    fn strict_version_ordering() {
        assert_eq!(
            compare_semver_strict("1.10.0", "1.9.9").unwrap(),
            Ordering::Greater
        );
        assert_eq!(
            compare_semver_strict("1.2.3", "1.2.3").unwrap(),
            Ordering::Equal
        );
        assert_eq!(
            compare_semver_strict("0.1.9", "0.2.0").unwrap(),
            Ordering::Less
        );
    }

    #[test]
    fn read_version_supports_json_and_cargo_toml() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("release.json"), r#"{"version":"0.5.1"}"#).unwrap();
        assert_eq!(read_version(dir.path(), "release.json").unwrap(), "0.5.1");

        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"1.2.3\"\n",
        )
        .unwrap();
        assert_eq!(read_version(dir.path(), "Cargo.toml").unwrap(), "1.2.3");

        fs::write(dir.path().join("ver.toml"), "version = \"2.0.0\"\n").unwrap();
        assert_eq!(read_version(dir.path(), "ver.toml").unwrap(), "2.0.0");

        fs::write(dir.path().join("version.txt"), "1.0.0").unwrap();
        assert!(read_version(dir.path(), "version.txt")
            .unwrap_err()
            .to_string()
            .contains(".json 或 .toml"));
    }

    #[test]
    fn contains_version_token_respects_boundaries() {
        assert!(contains_version_token("eucli-recycle 0.1.1\n", "0.1.1"));
        assert!(contains_version_token(r#"{"version":"0.5.1"}"#, "0.5.1"));
        assert!(contains_version_token("v0.1.1", "0.1.1"));
        assert!(!contains_version_token("eucli-recycle 0.1.10", "0.1.1"));
        assert!(!contains_version_token("eucli-recycle 10.1.1", "0.1.1"));
        assert!(!contains_version_token("eucli-recycle 0.1.1.2", "0.1.1"));
    }

    #[test]
    fn normalize_single_filename_rejects_subdirs() {
        assert_eq!(
            normalize_single_filename("eucli-cf.exe", "windowsExecutable").unwrap(),
            "eucli-cf.exe"
        );
        assert!(normalize_single_filename("bin/eucli-cf.exe", "windowsExecutable").is_err());
        assert!(normalize_single_filename("../eucli-cf.exe", "windowsExecutable").is_err());
    }

    #[test]
    fn parse_github_owner_repo_supports_all_github_forms() {
        assert_eq!(
            parse_github_owner_repo("noelle-silva/eucli-cli-release").unwrap(),
            "noelle-silva/eucli-cli-release"
        );
        assert_eq!(
            parse_github_owner_repo("https://github.com/noelle-silva/eucli-recycle").unwrap(),
            "noelle-silva/eucli-recycle"
        );
        assert_eq!(
            parse_github_owner_repo("https://github.com/noelle-silva/eucli-recycle.git").unwrap(),
            "noelle-silva/eucli-recycle"
        );
        assert_eq!(
            parse_github_owner_repo("https://github.com/noelle-silva/eucli-recycle/").unwrap(),
            "noelle-silva/eucli-recycle"
        );
        assert_eq!(
            parse_github_owner_repo("git@github.com:noelle-silva/eucli-recycle").unwrap(),
            "noelle-silva/eucli-recycle"
        );
        assert_eq!(
            parse_github_owner_repo("git@github.com:noelle-silva/eucli-recycle.git").unwrap(),
            "noelle-silva/eucli-recycle"
        );
        assert_eq!(
            parse_github_owner_repo("ssh://git@github.com/noelle-silva/eucli-recycle").unwrap(),
            "noelle-silva/eucli-recycle"
        );
        assert_eq!(
            parse_github_owner_repo("ssh://git@github.com/noelle-silva/eucli-recycle.git").unwrap(),
            "noelle-silva/eucli-recycle"
        );

        for invalid in [
            "",
            "   ",
            "only-owner",
            "owner/repo/extra",
            "https://gitlab.com/noelle-silva/eucli-recycle.git",
            "git@gitlab.com:noelle-silva/eucli-recycle.git",
            "ssh://git@gitlab.com/noelle-silva/eucli-recycle.git",
            "http://github.com/noelle-silva/eucli-recycle",
            "owner/..",
            "-bad/repo",
            "owner/repo with space",
        ] {
            assert!(
                parse_github_owner_repo(invalid).is_err(),
                "expected error for {invalid:?}"
            );
        }
    }

    #[test]
    fn resolve_git_origin_repo_reads_github_and_rejects_non_github() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();

        // Not a git repo yet -> fails fast.
        let err = resolve_git_origin_repo(&repo).unwrap_err().to_string();
        assert!(err.contains("git origin"), "{err}");

        assert!(Command::new("git")
            .arg("-C")
            .arg(&repo)
            .arg("init")
            .output()
            .unwrap()
            .status
            .success());

        // Git repo without origin -> fails fast.
        assert!(resolve_git_origin_repo(&repo).is_err());

        // GitHub HTTPS origin.
        assert!(Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "remote",
                "add",
                "origin",
                "https://github.com/noelle-silva/eucli-demo.git",
            ])
            .output()
            .unwrap()
            .status
            .success());
        assert_eq!(
            resolve_git_origin_repo(&repo).unwrap(),
            "noelle-silva/eucli-demo"
        );

        // GitHub SSH origin.
        assert!(Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "remote",
                "set-url",
                "origin",
                "git@github.com:noelle-silva/eucli-demo.git",
            ])
            .output()
            .unwrap()
            .status
            .success());
        assert_eq!(
            resolve_git_origin_repo(&repo).unwrap(),
            "noelle-silva/eucli-demo"
        );

        // Non-GitHub origin -> fails fast with clear Chinese message.
        assert!(Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "remote",
                "set-url",
                "origin",
                "https://gitlab.com/noelle-silva/eucli-demo.git",
            ])
            .output()
            .unwrap()
            .status
            .success());
        let err = resolve_git_origin_repo(&repo).unwrap_err().to_string();
        assert!(err.contains("不是 GitHub 远程地址"), "{err}");
    }
}
