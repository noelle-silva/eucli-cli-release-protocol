//! Offline single- or multi-platform CLI release bundle verification.
//!
//! Runs up to 5 ordered checks and aborts on the first failure:
//! 1. `bundle-files`: detects all present target platforms in `bundle_dir`
//!    (requiring at least one complete platform pair and rejecting partial
//!    platform files) plus `SHA256SUMS.txt`.
//! 2. `archive-contents`: safely unpacks each platform archive (`.zip` or
//!    `.tar.gz`), verifies the packaged executable matches the standalone
//!    binary byte-for-byte (and carries `+x` mode bits inside `.tar.gz`), and
//!    verifies every declared `package.include` file matches the source repo.
//! 3. `checksums`: `SHA256SUMS.txt` parses cleanly and matches every present
//!    platform's archive and standalone binary exactly.
//! 4. `executable-version`: executes any present binary matching the current
//!    host platform with `verify.versionArgs` and verifies exit code 0 + exact
//!    version token; non-host platforms are cleanly reported as skipped (or all
//!    skipped when `skipVersionProbe` is set).
//! 5. `catalog-entry`: optional comparison against a local `catalog.json`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Serialize;
use serde_json::Value;

use crate::catalog;
use crate::common::{
    artifact_facts, contains_version_token, read_version, sha256_file_hex, ArtifactFacts,
    TargetPlatform, CHECKSUMS_FILE_NAME,
};
use crate::error::{CliReleaseError, Result};
use crate::manifest::{self, ManifestFacts};
use crate::packager::{unpack_tar_gz_safe, unpack_zip_safe, PackedPlatformBundle};

/// Options controlling offline bundle verification.
#[derive(Debug, Clone, Default)]
pub struct VerifyOptions {
    /// Skip spawning packaged executables to probe their version.
    pub skip_version_probe: bool,
    /// Optional local `eucli-cli` catalog JSON for cross-checking.
    pub catalog_path: Option<PathBuf>,
}

/// One verification check (and its detail when present).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerifyCheck {
    /// Check name, e.g. `bundle-files`, `checksums`, `executable-version`.
    pub name: String,
    /// Whether the check passed.
    pub ok: bool,
    /// Optional detail message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Result of comparing a bundle against a local CLI catalog entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogCheckResult {
    /// CLI id from the catalog entry.
    pub id: String,
    /// Version from the catalog entry.
    pub version: String,
    /// Tag from the catalog entry.
    pub tag: String,
    /// Number of verified assets in the catalog entry.
    pub asset_count: usize,
}

/// Summary of an offline CLI bundle verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyResult {
    /// Verified CLI id.
    pub id: String,
    /// Verified CLI version.
    pub version: String,
    /// Verified bundle directory.
    pub bundle_dir: PathBuf,
    /// Primary standardized archive facts (kept for v0.1 JSON compatibility).
    pub archive: ArtifactFacts,
    /// Primary standalone executable facts (kept for v0.1 JSON compatibility).
    pub executable: ArtifactFacts,
    /// All verified target platforms in canonical order.
    pub platforms: Vec<PackedPlatformBundle>,
    /// Checksum manifest facts.
    pub checksums: ArtifactFacts,
    /// Ordered check results.
    pub checks: Vec<VerifyCheck>,
    /// Catalog comparison result when `--catalog` was supplied.
    pub catalog: Option<CatalogCheckResult>,
}

impl VerifyResult {
    /// Ordered asset paths to upload (all platform archives + standalone
    /// binaries in canonical order, followed by `SHA256SUMS.txt`).
    pub fn ordered_asset_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::with_capacity(self.platforms.len() * 2 + 1);
        for item in &self.platforms {
            paths.push(item.archive.path.clone());
            paths.push(item.executable.path.clone());
        }
        paths.push(self.checksums.path.clone());
        paths
    }
}

/// Verify a CLI release bundle offline against its source manifest.
pub fn verify_cli_bundle(
    repo_dir: &Path,
    manifest_override: Option<&Path>,
    bundle_dir: &Path,
    options: &VerifyOptions,
) -> Result<VerifyResult> {
    let (_, facts) = manifest::load_manifest_facts(repo_dir, manifest_override)?;
    verify_cli_bundle_with_facts(repo_dir, &facts, bundle_dir, options)
}

/// Same as [`verify_cli_bundle`] when `ManifestFacts` have already been loaded.
pub fn verify_cli_bundle_with_facts(
    repo_dir: &Path,
    facts: &ManifestFacts,
    bundle_dir: &Path,
    options: &VerifyOptions,
) -> Result<VerifyResult> {
    let version = read_version(repo_dir, &facts.version_source)?;
    let resolved_bundle_dir = std::path::absolute(bundle_dir).map_err(|error| {
        CliReleaseError::io(format!("解析产物目录失败：{}", bundle_dir.display()), error)
    })?;
    if !resolved_bundle_dir.is_dir() {
        return Err(CliReleaseError::Verification(format!(
            "CLI 产物目录不存在或不是目录：{}",
            resolved_bundle_dir.display()
        )));
    }

    let mut checks: Vec<VerifyCheck> = Vec::new();

    // 1. bundle-files: discover every present platform bundle cleanly.
    let platforms = discover_platform_bundles(facts, &version, &resolved_bundle_dir)?;
    let checksums_path = resolved_bundle_dir.join(CHECKSUMS_FILE_NAME);
    let checksums = artifact_facts(&checksums_path).map_err(|error| {
        CliReleaseError::Verification(format!(
            "缺少或无效的校验清单（{CHECKSUMS_FILE_NAME}）：{error}"
        ))
    })?;

    let mut file_names: Vec<String> = Vec::with_capacity(platforms.len() * 2 + 1);
    for item in &platforms {
        file_names.push(item.archive.file_name.clone());
        file_names.push(item.executable.file_name.clone());
    }
    file_names.push(checksums.file_name.clone());
    checks.push(VerifyCheck {
        name: "bundle-files".to_string(),
        ok: true,
        detail: Some(file_names.join(", ")),
    });

    // 2. archive-contents
    let mut archive_summaries: Vec<String> = Vec::with_capacity(platforms.len());
    for item in &platforms {
        verify_platform_archive_contents(repo_dir, facts, item)?;
        let exe_name = facts.executable_for(item.platform)?;
        archive_summaries.push(format!("{}:{exe_name}", item.platform));
    }
    checks.push(VerifyCheck {
        name: "archive-contents".to_string(),
        ok: true,
        detail: Some(if facts.include.is_empty() {
            archive_summaries.join(", ")
        } else {
            format!(
                "{} + {} 个附加文件",
                archive_summaries.join(", "),
                facts.include.len()
            )
        }),
    });

    // 3. checksums
    verify_checksums_file(&checksums.path, &platforms)?;
    checks.push(VerifyCheck {
        name: "checksums".to_string(),
        ok: true,
        detail: Some(CHECKSUMS_FILE_NAME.to_string()),
    });

    // 4. executable-version
    let version_detail = verify_platform_versions(facts, &version, &platforms, options)?;
    checks.push(VerifyCheck {
        name: "executable-version".to_string(),
        ok: true,
        detail: Some(version_detail),
    });

    // 5. catalog-entry (optional)
    let catalog_result = match options.catalog_path.as_deref() {
        Some(path) => {
            let checked = verify_catalog_entry(path, facts, &version, &platforms, &checksums)?;
            checks.push(VerifyCheck {
                name: "catalog-entry".to_string(),
                ok: true,
                detail: Some(format!("{} v{}", checked.id, checked.version)),
            });
            Some(checked)
        }
        None => None,
    };

    let primary = platforms[0].clone();
    Ok(VerifyResult {
        id: facts.id.clone(),
        version,
        bundle_dir: resolved_bundle_dir,
        archive: primary.archive,
        executable: primary.executable,
        platforms,
        checksums,
        checks,
        catalog: catalog_result,
    })
}

fn discover_platform_bundles(
    facts: &ManifestFacts,
    version: &str,
    bundle_dir: &Path,
) -> Result<Vec<PackedPlatformBundle>> {
    let mut found = Vec::new();
    for platform in TargetPlatform::ALL {
        let declared_exe = if platform.is_windows() {
            facts.windows_executable.as_deref()
        } else {
            facts.linux_executable.as_deref()
        };

        let archive_name = platform.archive_name(&facts.id, version);
        let archive_path = bundle_dir.join(&archive_name);
        let archive_exists = archive_path.exists();

        let Some(internal_exe) = declared_exe else {
            if archive_exists {
                return Err(CliReleaseError::Verification(format!(
                    "产物目录包含 {archive_name}，但 CLI 清单未声明该平台的可执行文件"
                )));
            }
            continue;
        };

        let standalone_name = platform.standalone_executable_name(internal_exe);
        let exe_path = bundle_dir.join(&standalone_name);
        let exe_exists = exe_path.exists();

        if !archive_exists && !exe_exists {
            continue;
        }
        let archive = artifact_facts(&archive_path).map_err(|error| {
            CliReleaseError::Verification(format!(
                "缺少或无效的标准压缩包（{archive_name}）：{error}"
            ))
        })?;
        let executable = artifact_facts(&exe_path).map_err(|error| {
            CliReleaseError::Verification(format!(
                "缺少或无效的独立可执行文件（{standalone_name}）：{error}"
            ))
        })?;
        found.push(PackedPlatformBundle {
            platform,
            archive,
            executable,
        });
    }

    if found.is_empty() {
        return Err(CliReleaseError::Verification(format!(
            "产物目录中找不到任何已声明平台的有效打包产物（{}）",
            bundle_dir.display()
        )));
    }
    Ok(found)
}

fn verify_platform_archive_contents(
    repo_dir: &Path,
    facts: &ManifestFacts,
    item: &PackedPlatformBundle,
) -> Result<()> {
    let temp = tempfile::tempdir()
        .map_err(|error| CliReleaseError::io("创建离线校验解包目录失败", error))?;
    let internal_exe_name = facts.executable_for(item.platform)?;

    let tar_modes = if item.platform.is_windows() {
        unpack_zip_safe(&item.archive.path, temp.path()).map_err(|error| {
            CliReleaseError::Verification(format!(
                "压缩包解包校验失败（{}）：{error}",
                item.archive.file_name
            ))
        })?;
        None
    } else {
        let modes = unpack_tar_gz_safe(&item.archive.path, temp.path()).map_err(|error| {
            CliReleaseError::Verification(format!(
                "压缩包解包校验失败（{}）：{error}",
                item.archive.file_name
            ))
        })?;
        Some(modes)
    };

    let packed_exe = temp.path().join(internal_exe_name);
    if !packed_exe.is_file() {
        return Err(CliReleaseError::Verification(format!(
            "压缩包 {} 根目录缺少可执行文件：{internal_exe_name}",
            item.archive.file_name
        )));
    }
    if let Some(modes) = tar_modes {
        let mode = modes.get(internal_exe_name).copied().unwrap_or(0);
        if (mode & 0o111) == 0 {
            return Err(CliReleaseError::Verification(format!(
                "压缩包 {} 内的 {internal_exe_name} 缺少 Unix 可执行权限位（mode={mode:o}）",
                item.archive.file_name
            )));
        }
    }

    let packed_exe_sha = sha256_file_hex(&packed_exe)?;
    if packed_exe_sha != item.executable.sha256 {
        return Err(CliReleaseError::Verification(format!(
            "压缩包内的 {internal_exe_name} 与独立可执行文件 {} 内容不一致（archive={packed_exe_sha}, bin={}）",
            item.executable.file_name, item.executable.sha256
        )));
    }

    for include_rel in &facts.include {
        let packed_file = temp.path().join(include_rel);
        if !packed_file.is_file() {
            return Err(CliReleaseError::Verification(format!(
                "压缩包 {} 缺少清单声明的附加文件：{include_rel}",
                item.archive.file_name
            )));
        }
        let source_file = repo_dir.join(include_rel);
        if !source_file.is_file() {
            return Err(CliReleaseError::Verification(format!(
                "源码仓库缺少清单声明的附加文件：{include_rel}"
            )));
        }
        let packed_sha = sha256_file_hex(&packed_file)?;
        let source_sha = sha256_file_hex(&source_file)?;
        if packed_sha != source_sha {
            return Err(CliReleaseError::Verification(format!(
                "压缩包 {} 内的附加文件与源码不一致：{include_rel}",
                item.archive.file_name
            )));
        }
    }

    Ok(())
}

fn verify_platform_versions(
    facts: &ManifestFacts,
    expected_version: &str,
    platforms: &[PackedPlatformBundle],
    options: &VerifyOptions,
) -> Result<String> {
    if facts.skip_version_probe || options.skip_version_probe {
        return Ok("已跳过".to_string());
    }

    let host = TargetPlatform::host();
    let mut details: Vec<String> = Vec::with_capacity(platforms.len());
    for item in platforms {
        if host == Some(item.platform) {
            let preview = verify_executable_version(
                &item.executable.path,
                &facts.version_args,
                expected_version,
            )?;
            details.push(format!("{}: {preview}", item.platform));
        } else {
            details.push(format!("跳过非本机平台（{}）", item.platform));
        }
    }
    Ok(details.join("; "))
}

fn verify_checksums_file(checksums_path: &Path, platforms: &[PackedPlatformBundle]) -> Result<()> {
    let text = fs::read_to_string(checksums_path).map_err(|error| {
        CliReleaseError::io(
            format!("读取校验清单失败：{}", checksums_path.display()),
            error,
        )
    })?;

    let mut parsed: BTreeMap<String, String> = BTreeMap::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let (digest, name) = line.split_once("  ").ok_or_else(|| {
            CliReleaseError::Verification(format!(
                "{CHECKSUMS_FILE_NAME} 第 {} 行格式无效（期望 '<sha256>  <filename>'）：{line}",
                idx + 1
            ))
        })?;
        let digest_lower = digest.trim().to_ascii_lowercase();
        let file_name = name.trim();
        if digest_lower.len() != 64 || !digest_lower.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(CliReleaseError::Verification(format!(
                "{CHECKSUMS_FILE_NAME} 第 {} 行 SHA-256 摘要无效：{digest}",
                idx + 1
            )));
        }
        if file_name.is_empty() {
            return Err(CliReleaseError::Verification(format!(
                "{CHECKSUMS_FILE_NAME} 第 {} 行文件名为空",
                idx + 1
            )));
        }
        if parsed.insert(file_name.to_string(), digest_lower).is_some() {
            return Err(CliReleaseError::Verification(format!(
                "{CHECKSUMS_FILE_NAME} 包含重复条目：{file_name}"
            )));
        }
    }

    let mut expected: Vec<(&str, &str)> = Vec::with_capacity(platforms.len() * 2);
    for item in platforms {
        expected.push((
            item.archive.file_name.as_str(),
            item.archive.sha256.as_str(),
        ));
        expected.push((
            item.executable.file_name.as_str(),
            item.executable.sha256.as_str(),
        ));
    }
    if parsed.len() != expected.len() {
        return Err(CliReleaseError::Verification(format!(
            "{CHECKSUMS_FILE_NAME} 条目数量不符：期望 {} 条，实际 {} 条",
            expected.len(),
            parsed.len()
        )));
    }
    for (name, want_sha) in expected {
        let got_sha = parsed.get(name).ok_or_else(|| {
            CliReleaseError::Verification(format!("{CHECKSUMS_FILE_NAME} 缺少条目：{name}"))
        })?;
        if got_sha != want_sha {
            return Err(CliReleaseError::Verification(format!(
                "{CHECKSUMS_FILE_NAME} 中 {name} 的摘要不匹配（清单={got_sha}，实际={want_sha}）"
            )));
        }
    }
    Ok(())
}

fn verify_executable_version(
    exe_path: &Path,
    version_args: &[String],
    expected_version: &str,
) -> Result<String> {
    let output = Command::new(exe_path)
        .args(version_args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            CliReleaseError::Verification(format!(
                "执行版本探测失败（{} {}）：{error}",
                exe_path.display(),
                version_args.join(" ")
            ))
        })?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        return Err(CliReleaseError::Verification(format!(
            "可执行文件版本探测退出码非 0（{:?}）；stdout: {stdout}；stderr: {stderr}",
            output.status.code()
        )));
    }

    let combined = if stdout.is_empty() {
        stderr.clone()
    } else if stderr.is_empty() {
        stdout.clone()
    } else {
        format!("{stdout}\n{stderr}")
    };

    if !contains_version_token(&combined, expected_version) {
        return Err(CliReleaseError::Verification(format!(
            "可执行文件输出版本号与清单声明不一致：期望 {expected_version}，实际输出：{combined:?}"
        )));
    }

    let preview = combined
        .lines()
        .next()
        .unwrap_or(expected_version)
        .trim()
        .to_string();
    Ok(preview)
}

fn verify_catalog_entry(
    catalog_path: &Path,
    facts: &ManifestFacts,
    version: &str,
    platforms: &[PackedPlatformBundle],
    checksums: &ArtifactFacts,
) -> Result<CatalogCheckResult> {
    let text = fs::read_to_string(catalog_path).map_err(|error| {
        CliReleaseError::Catalog(format!(
            "读取本地目录失败（{}）：{error}",
            catalog_path.display()
        ))
    })?;
    let document: Value = serde_json::from_str(&text).map_err(|error| {
        CliReleaseError::Catalog(format!(
            "解析本地目录失败（{}）：{error}",
            catalog_path.display()
        ))
    })?;
    catalog::assert_cli_catalog_shape(&document)?;

    let tools = document["tools"].as_array().unwrap();
    let entry = tools
        .iter()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(facts.id.as_str()))
        .ok_or_else(|| {
            CliReleaseError::Verification(format!("本地目录中找不到条目：{}", facts.id))
        })?;

    let entry_version = entry
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if entry_version != version {
        return Err(CliReleaseError::Verification(format!(
            "目录条目版本与成品不一致：目录={entry_version}，成品={version}"
        )));
    }

    let expected_tag = format!("{}-v{version}", facts.id);
    let entry_tag = entry.get("tag").and_then(Value::as_str).unwrap_or_default();
    if entry_tag != expected_tag {
        return Err(CliReleaseError::Verification(format!(
            "目录条目 tag 不一致：目录={entry_tag}，期望={expected_tag}"
        )));
    }

    let assets = entry
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| CliReleaseError::Verification("目录条目缺少 assets 数组".to_string()))?;

    let mut expected_assets: Vec<&ArtifactFacts> = Vec::with_capacity(platforms.len() * 2 + 1);
    for item in platforms {
        expected_assets.push(&item.archive);
        expected_assets.push(&item.executable);
    }
    expected_assets.push(checksums);

    for expected in &expected_assets {
        let matched = assets
            .iter()
            .find(|item| item.get("name").and_then(Value::as_str) == Some(&expected.file_name))
            .ok_or_else(|| {
                CliReleaseError::Verification(format!(
                    "目录条目 assets 缺少资产：{}",
                    expected.file_name
                ))
            })?;
        let got_sha = matched
            .get("sha256")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        if got_sha != expected.sha256 {
            return Err(CliReleaseError::Verification(format!(
                "目录条目资产 {} 的 sha256 不一致：目录={got_sha}，本地={}",
                expected.file_name, expected.sha256
            )));
        }
        let got_size = matched.get("sizeBytes").and_then(Value::as_u64);
        if got_size != Some(expected.size_bytes) {
            return Err(CliReleaseError::Verification(format!(
                "目录条目资产 {} 的 sizeBytes 不一致：目录={got_size:?}，本地={}",
                expected.file_name, expected.size_bytes
            )));
        }
    }

    Ok(CatalogCheckResult {
        id: facts.id.clone(),
        version: version.to_string(),
        tag: expected_tag,
        asset_count: expected_assets.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packager::{pack_cli_bundle, pack_cli_bundle_platforms, PlatformInput};
    use serde_json::json;

    fn setup_repo(dir: &Path) {
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"1.2.3\"\n",
        )
        .unwrap();
        fs::write(dir.join("README.md"), "# demo\n").unwrap();
        fs::write(
            dir.join("eucli-cli.json"),
            r#"{
              "id": "demo",
              "name": "demo",
              "description": "Demo CLI",
              "versionSource": "Cargo.toml",
              "package": {
                "windowsExecutable": "demo.exe",
                "linuxExecutable": "demo",
                "include": ["README.md"]
              },
              "verify": {
                "skipVersionProbe": true
              }
            }"#,
        )
        .unwrap();
    }

    #[test]
    fn verifies_valid_bundle_and_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        setup_repo(&repo);

        let raw_exe = dir.path().join("demo.exe");
        fs::write(&raw_exe, b"MZ-demo-bytes").unwrap();

        let bundle_dir = dir.path().join("bundle");
        let packed = pack_cli_bundle(&repo, None, &raw_exe, &bundle_dir).unwrap();

        let catalog_path = dir.path().join("catalog.json");
        fs::write(
            &catalog_path,
            serde_json::to_string_pretty(&json!({
                "generatedAt": "2026-12-05T00:00:00.000Z",
                "tools": [{
                    "id": "demo",
                    "name": "demo v1.2.3",
                    "version": "1.2.3",
                    "tag": "demo-v1.2.3",
                    "description": "Demo CLI",
                    "updatedAt": "2026-12-05T00:00:00.000Z",
                    "assets": [
                        {
                            "name": packed.archive.file_name,
                            "downloadUrl": "https://example.com/a.zip",
                            "sha256": packed.archive.sha256,
                            "sizeBytes": packed.archive.size_bytes
                        },
                        {
                            "name": packed.executable.file_name,
                            "downloadUrl": "https://example.com/demo.exe",
                            "sha256": packed.executable.sha256,
                            "sizeBytes": packed.executable.size_bytes
                        },
                        {
                            "name": packed.checksums.file_name,
                            "downloadUrl": "https://example.com/SHA256SUMS.txt",
                            "sha256": packed.checksums.sha256,
                            "sizeBytes": packed.checksums.size_bytes
                        }
                    ]
                }]
            }))
            .unwrap(),
        )
        .unwrap();

        let verified = verify_cli_bundle(
            &repo,
            None,
            &bundle_dir,
            &VerifyOptions {
                skip_version_probe: false,
                catalog_path: Some(catalog_path),
            },
        )
        .unwrap();

        assert_eq!(verified.id, "demo");
        assert_eq!(verified.version, "1.2.3");
        assert_eq!(verified.platforms.len(), 1);
        assert_eq!(verified.checks.len(), 5);
        assert!(verified.catalog.is_some());
    }

    #[test]
    fn verifies_three_platform_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        setup_repo(&repo);

        let win = dir.path().join("demo.exe");
        let lx64 = dir.path().join("demo-x64");
        let larm = dir.path().join("demo-arm");
        fs::write(&win, b"MZ-win").unwrap();
        fs::write(&lx64, b"\x7fELF-x64").unwrap();
        fs::write(&larm, b"\x7fELF-arm").unwrap();

        let bundle_dir = dir.path().join("bundle");
        let packed = pack_cli_bundle_platforms(
            &repo,
            None,
            &[
                PlatformInput {
                    platform: TargetPlatform::WindowsX86_64,
                    input_path: win,
                },
                PlatformInput {
                    platform: TargetPlatform::LinuxX86_64,
                    input_path: lx64,
                },
                PlatformInput {
                    platform: TargetPlatform::LinuxAarch64,
                    input_path: larm,
                },
            ],
            &bundle_dir,
        )
        .unwrap();
        assert_eq!(packed.ordered_asset_paths().len(), 7);

        let verified =
            verify_cli_bundle(&repo, None, &bundle_dir, &VerifyOptions::default()).unwrap();
        assert_eq!(verified.platforms.len(), 3);
        assert_eq!(verified.ordered_asset_paths().len(), 7);
    }

    #[test]
    fn rejects_tampered_checksums_and_mismatched_exe() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        setup_repo(&repo);

        let raw_exe = dir.path().join("demo.exe");
        fs::write(&raw_exe, b"MZ-demo-bytes").unwrap();
        let bundle_dir = dir.path().join("bundle");
        let packed = pack_cli_bundle(&repo, None, &raw_exe, &bundle_dir).unwrap();

        // Tamper checksum file.
        fs::write(
            &packed.checksums.path,
            "0000000000000000000000000000000000000000000000000000000000000000  demo.exe\n",
        )
        .unwrap();
        let err = verify_cli_bundle(&repo, None, &bundle_dir, &VerifyOptions::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("SHA256SUMS.txt"), "{err}");

        // Restore bundle, then tamper standalone exe.
        let packed = pack_cli_bundle(&repo, None, &raw_exe, &bundle_dir).unwrap();
        fs::write(&packed.executable.path, b"MZ-tampered").unwrap();
        let err = verify_cli_bundle(&repo, None, &bundle_dir, &VerifyOptions::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("内容不一致"), "{err}");
    }
}
