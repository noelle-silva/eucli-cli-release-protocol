//! `eucli-cli.json` manifest protocol: locating, reading and strict validation.
//!
//! Every unknown field is rejected so typos and deprecated keys fail fast.
//! Supports both single-CLI repositories (`<repo>/eucli-cli.json` or
//! `<repo>/.eucli-cli-release/eucli-cli.json`) and multi-product repositories
//! via an explicit `--manifest <PATH>` override.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::common::{
    is_safe_id, normalize_relative_path, normalize_single_filename, TargetPlatform,
};
use crate::error::{CliReleaseError, Result};

/// Default manifest file name.
pub const MANIFEST_FILE_NAME: &str = "eucli-cli.json";

/// Optional nested protocol directory checked before the repository root.
pub const PROTOCOL_SUBDIR_NAME: &str = ".eucli-cli-release";

/// Default `eucli-run` build action when neither CLI flag nor manifest specifies one.
pub const DEFAULT_BUILD_ACTION: &str = "package-cli";

/// Default `eucli-run` cleanup action when neither CLI flag nor manifest specifies one.
pub const DEFAULT_CLEANUP_ACTION: &str = "package-cli-cleanup";

const MANIFEST_ALLOWED_KEYS: [&str; 7] = [
    "id",
    "name",
    "description",
    "versionSource",
    "package",
    "verify",
    "build",
];
const PACKAGE_ALLOWED_KEYS: [&str; 3] = ["windowsExecutable", "linuxExecutable", "include"];
const VERIFY_ALLOWED_KEYS: [&str; 2] = ["versionArgs", "skipVersionProbe"];
const BUILD_ALLOWED_KEYS: [&str; 2] = ["action", "cleanupAction"];

/// Validated facts extracted from `eucli-cli.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestFacts {
    /// Safe CLI id (`^[A-Za-z0-9_-]+$`).
    pub id: String,
    /// Display name (defaults to `id` when omitted).
    pub name: String,
    /// Human-readable description written into the remote catalog.
    pub description: String,
    /// Relative path from repository root to a `.json` or `.toml` version file.
    pub version_source: String,
    /// Optional single-segment Windows executable name ending with `.exe`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows_executable: Option<String>,
    /// Optional single-segment Linux executable name (must not end with `.exe`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linux_executable: Option<String>,
    /// Optional extra files (relative to repository root) bundled into the ZIP.
    pub include: Vec<String>,
    /// Arguments passed to the packaged executable to probe its version.
    pub version_args: Vec<String>,
    /// Whether to skip spawning the packaged executable for version probing.
    pub skip_version_probe: bool,
    /// Optional default `eucli-run` build action declared by the repository.
    pub build_action: Option<String>,
    /// Optional default `eucli-run` cleanup action declared by the repository.
    /// `Some("")` explicitly disables cleanup.
    pub cleanup_action: Option<String>,
}

impl ManifestFacts {
    /// Return the internal packaged executable name for `platform`, or an error
    /// if the manifest does not declare support for that platform family.
    pub fn executable_for(&self, platform: TargetPlatform) -> Result<&str> {
        if platform.is_windows() {
            self.windows_executable.as_deref().ok_or_else(|| {
                CliReleaseError::Manifest(format!(
                    "CLI 清单未声明 package.windowsExecutable，无法处理目标平台 {platform}"
                ))
            })
        } else {
            self.linux_executable.as_deref().ok_or_else(|| {
                CliReleaseError::Manifest(format!(
                    "CLI 清单未声明 package.linuxExecutable，无法处理目标平台 {platform}"
                ))
            })
        }
    }
}

/// Locate the `eucli-cli.json` manifest file under `repo_dir`.
///
/// Resolution order:
/// 1. Explicit `manifest_override` (absolute paths are used verbatim; relative
///    paths resolve against `repo_dir`).
/// 2. `<repo_dir>/.eucli-cli-release/eucli-cli.json`
/// 3. `<repo_dir>/eucli-cli.json`
pub fn locate_manifest_path(repo_dir: &Path, manifest_override: Option<&Path>) -> Result<PathBuf> {
    if let Some(explicit) = manifest_override {
        let resolved = if explicit.is_absolute() {
            explicit.to_path_buf()
        } else {
            repo_dir.join(explicit)
        };
        if !resolved.is_file() {
            return Err(CliReleaseError::Manifest(format!(
                "找不到指定的 CLI 清单：{}",
                resolved.display()
            )));
        }
        return Ok(resolved);
    }

    let nested = repo_dir.join(PROTOCOL_SUBDIR_NAME).join(MANIFEST_FILE_NAME);
    if nested.is_file() {
        return Ok(nested);
    }
    let root_manifest = repo_dir.join(MANIFEST_FILE_NAME);
    if root_manifest.is_file() {
        return Ok(root_manifest);
    }
    Err(CliReleaseError::Manifest(format!(
        "在目录 {} 下找不到 CLI 清单（期望 {PROTOCOL_SUBDIR_NAME}/{MANIFEST_FILE_NAME} 或 {MANIFEST_FILE_NAME}）",
        repo_dir.display()
    )))
}

/// Read and strictly validate `eucli-cli.json` from `repo_dir`.
pub fn load_manifest_facts(
    repo_dir: &Path,
    manifest_override: Option<&Path>,
) -> Result<(PathBuf, ManifestFacts)> {
    let path = locate_manifest_path(repo_dir, manifest_override)?;
    let text = fs::read_to_string(&path).map_err(|error| {
        CliReleaseError::Manifest(format!("读取 CLI 清单失败（{}）：{error}", path.display()))
    })?;
    let raw: Value = serde_json::from_str(&text).map_err(|error| {
        CliReleaseError::Manifest(format!("解析 CLI 清单失败（{}）：{error}", path.display()))
    })?;
    let facts = parse_manifest_facts(&raw)?;
    Ok((path, facts))
}

/// Strictly validate a raw JSON document into [`ManifestFacts`].
pub fn parse_manifest_facts(raw: &Value) -> Result<ManifestFacts> {
    let object = raw
        .as_object()
        .ok_or_else(|| CliReleaseError::Manifest("CLI 清单必须是 JSON 对象".to_string()))?;

    reject_unknown_keys(object, &MANIFEST_ALLOWED_KEYS, "CLI 清单")?;

    let id = required_string(object, "id")?;
    if !is_safe_id(&id) {
        return Err(CliReleaseError::Manifest(format!(
            "CLI 清单 id 不合法（只允许字母、数字、_ 和 -）：{id}"
        )));
    }

    let name = match object.get("name") {
        None | Some(Value::Null) => id.clone(),
        Some(value) => expect_non_empty_string(value, "name")?,
    };

    let description = required_string(object, "description")?;
    let version_source =
        normalize_relative_path(&required_string(object, "versionSource")?, "versionSource")?;

    let package_obj = object
        .get("package")
        .and_then(Value::as_object)
        .ok_or_else(|| CliReleaseError::Manifest("CLI 清单缺少合法的 package 对象".to_string()))?;
    reject_unknown_keys(package_obj, &PACKAGE_ALLOWED_KEYS, "package")?;

    let windows_executable = match package_obj.get("windowsExecutable") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let raw_exe = expect_non_empty_string(value, "package.windowsExecutable")?;
            let normalized = normalize_single_filename(&raw_exe, "package.windowsExecutable")?;
            if !normalized.to_ascii_lowercase().ends_with(".exe") {
                return Err(CliReleaseError::Manifest(format!(
                    "package.windowsExecutable 必须以 .exe 结尾：{normalized}"
                )));
            }
            Some(normalized)
        }
    };

    let linux_executable = match package_obj.get("linuxExecutable") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let raw_exe = expect_non_empty_string(value, "package.linuxExecutable")?;
            let normalized = normalize_single_filename(&raw_exe, "package.linuxExecutable")?;
            if normalized.to_ascii_lowercase().ends_with(".exe") {
                return Err(CliReleaseError::Manifest(format!(
                    "package.linuxExecutable 不允许以 .exe 结尾：{normalized}"
                )));
            }
            Some(normalized)
        }
    };

    if windows_executable.is_none() && linux_executable.is_none() {
        return Err(CliReleaseError::Manifest(
            "package 至少需要声明 windowsExecutable 或 linuxExecutable 之一".to_string(),
        ));
    }

    let include = parse_include_list(
        package_obj.get("include"),
        windows_executable.as_deref(),
        linux_executable.as_deref(),
    )?;
    let (version_args, skip_version_probe) = parse_verify_section(object.get("verify"))?;
    let (build_action, cleanup_action) = parse_build_section(object.get("build"))?;

    Ok(ManifestFacts {
        id,
        name,
        description,
        version_source,
        windows_executable,
        linux_executable,
        include,
        version_args,
        skip_version_probe,
        build_action,
        cleanup_action,
    })
}

fn parse_include_list(
    value: Option<&Value>,
    windows_executable: Option<&str>,
    linux_executable: Option<&str>,
) -> Result<Vec<String>> {
    let items = match value {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => {
            return Err(CliReleaseError::Manifest(
                "package.include 必须是字符串数组".to_string(),
            ))
        }
    };

    let win_lower = windows_executable.map(str::to_ascii_lowercase);
    let linux_lower = linux_executable.map(str::to_ascii_lowercase);
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut result: Vec<String> = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let field = format!("package.include[{index}]");
        let text = expect_non_empty_string(item, &field)?;
        let normalized = normalize_relative_path(&text, &field)?;
        let lower = normalized.to_ascii_lowercase();
        if win_lower.as_deref() == Some(lower.as_str()) {
            return Err(CliReleaseError::Manifest(format!(
                "{field} 与 package.windowsExecutable 冲突：{normalized}"
            )));
        }
        if linux_lower.as_deref() == Some(lower.as_str()) {
            return Err(CliReleaseError::Manifest(format!(
                "{field} 与 package.linuxExecutable 冲突：{normalized}"
            )));
        }
        if !seen.insert(lower) {
            return Err(CliReleaseError::Manifest(format!(
                "package.include 包含重复路径：{normalized}"
            )));
        }
        result.push(normalized);
    }
    Ok(result)
}

fn parse_verify_section(value: Option<&Value>) -> Result<(Vec<String>, bool)> {
    let default_args = vec!["--version".to_string()];
    let object = match value {
        None | Some(Value::Null) => return Ok((default_args, false)),
        Some(Value::Object(obj)) => obj,
        Some(_) => {
            return Err(CliReleaseError::Manifest("verify 必须是对象".to_string()));
        }
    };
    reject_unknown_keys(object, &VERIFY_ALLOWED_KEYS, "verify")?;

    let skip_version_probe = match object.get("skipVersionProbe") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err(CliReleaseError::Manifest(
                "verify.skipVersionProbe 必须是布尔值".to_string(),
            ))
        }
    };

    let version_args = match object.get("versionArgs") {
        None | Some(Value::Null) => default_args,
        Some(Value::Array(items)) => {
            if items.is_empty() {
                return Err(CliReleaseError::Manifest(
                    "verify.versionArgs 不能为空数组（如需跳过版本探测请设置 skipVersionProbe: true）"
                        .to_string(),
                ));
            }
            let mut args = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let text = item.as_str().ok_or_else(|| {
                    CliReleaseError::Manifest(format!("verify.versionArgs[{index}] 必须是字符串"))
                })?;
                if text.trim().is_empty() {
                    return Err(CliReleaseError::Manifest(format!(
                        "verify.versionArgs[{index}] 不能为空字符串"
                    )));
                }
                args.push(text.to_string());
            }
            args
        }
        Some(_) => {
            return Err(CliReleaseError::Manifest(
                "verify.versionArgs 必须是字符串数组".to_string(),
            ))
        }
    };

    Ok((version_args, skip_version_probe))
}

fn parse_build_section(value: Option<&Value>) -> Result<(Option<String>, Option<String>)> {
    let object = match value {
        None | Some(Value::Null) => return Ok((None, None)),
        Some(Value::Object(obj)) => obj,
        Some(_) => {
            return Err(CliReleaseError::Manifest("build 必须是对象".to_string()));
        }
    };
    reject_unknown_keys(object, &BUILD_ALLOWED_KEYS, "build")?;

    let action = match object.get("action") {
        None | Some(Value::Null) => None,
        Some(val) => Some(expect_non_empty_string(val, "build.action")?),
    };

    let cleanup_action = match object.get("cleanupAction") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.trim().to_string()),
        Some(_) => {
            return Err(CliReleaseError::Manifest(
                "build.cleanupAction 必须是字符串".to_string(),
            ))
        }
    };

    Ok((action, cleanup_action))
}

fn reject_unknown_keys(object: &Map<String, Value>, allowed: &[&str], scope: &str) -> Result<()> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(CliReleaseError::Manifest(format!(
                "{scope} 包含不支持的字段：{key}"
            )));
        }
    }
    Ok(())
}

fn required_string(object: &Map<String, Value>, field: &str) -> Result<String> {
    let value = object
        .get(field)
        .ok_or_else(|| CliReleaseError::Manifest(format!("CLI 清单缺少必填字段：{field}")))?;
    expect_non_empty_string(value, field)
}

fn expect_non_empty_string(value: &Value, field: &str) -> Result<String> {
    let text = value
        .as_str()
        .ok_or_else(|| CliReleaseError::Manifest(format!("{field} 必须是字符串")))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(CliReleaseError::Manifest(format!("{field} 不能为空")));
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn valid_minimal_manifest_uses_sensible_defaults() {
        let raw = json!({
            "id": "eucli-recycle",
            "description": "Safe Windows Recycle Bin CLI",
            "versionSource": "Cargo.toml",
            "package": {
                "windowsExecutable": "eucli-recycle.exe"
            }
        });
        let facts = parse_manifest_facts(&raw).unwrap();
        assert_eq!(facts.id, "eucli-recycle");
        assert_eq!(facts.name, "eucli-recycle");
        assert_eq!(
            facts.windows_executable.as_deref(),
            Some("eucli-recycle.exe")
        );
        assert!(facts.linux_executable.is_none());
        assert!(facts.include.is_empty());
        assert_eq!(facts.version_args, vec!["--version"]);
        assert!(!facts.skip_version_probe);
        assert!(facts.build_action.is_none());
        assert!(facts.cleanup_action.is_none());
    }

    #[test]
    fn full_manifest_parses_all_sections() {
        let raw = json!({
            "id": "eucli-cf",
            "name": "Eucli Code Factory CLI",
            "description": "CLI client for eucli-code-factory",
            "versionSource": "release.json",
            "package": {
                "windowsExecutable": "eucli-cf.exe",
                "linuxExecutable": "eucli-cf",
                "include": ["README.md", "docs/GUIDE.md"]
            },
            "verify": {
                "versionArgs": ["version"],
                "skipVersionProbe": false
            },
            "build": {
                "action": "package-cli",
                "cleanupAction": ""
            }
        });
        let facts = parse_manifest_facts(&raw).unwrap();
        assert_eq!(facts.name, "Eucli Code Factory CLI");
        assert_eq!(facts.windows_executable.as_deref(), Some("eucli-cf.exe"));
        assert_eq!(facts.linux_executable.as_deref(), Some("eucli-cf"));
        assert_eq!(facts.include, vec!["README.md", "docs/GUIDE.md"]);
        assert_eq!(facts.version_args, vec!["version"]);
        assert_eq!(facts.build_action.as_deref(), Some("package-cli"));
        assert_eq!(facts.cleanup_action.as_deref(), Some(""));
    }

    #[test]
    fn rejects_unknown_keys_and_bad_executable() {
        let err = parse_manifest_facts(&json!({
            "id": "demo",
            "description": "desc",
            "versionSource": "Cargo.toml",
            "package": { "windowsExecutable": "demo.exe" },
            "legacy": true
        }))
        .unwrap_err()
        .to_string();
        assert!(err.contains("不支持的字段"), "{err}");

        let err = parse_manifest_facts(&json!({
            "id": "demo",
            "description": "desc",
            "versionSource": "Cargo.toml",
            "package": { "windowsExecutable": "bin/demo.exe" }
        }))
        .unwrap_err()
        .to_string();
        assert!(err.contains("单段文件名"), "{err}");

        let err = parse_manifest_facts(&json!({
            "id": "demo",
            "description": "desc",
            "versionSource": "Cargo.toml",
            "package": { "windowsExecutable": "demo.bin" }
        }))
        .unwrap_err()
        .to_string();
        assert!(err.contains(".exe"), "{err}");
    }

    #[test]
    fn locates_nested_then_root_and_respects_override() {
        let dir = tempfile::tempdir().unwrap();
        let root_manifest = dir.path().join(MANIFEST_FILE_NAME);
        fs::write(&root_manifest, "{}").unwrap();
        assert_eq!(
            locate_manifest_path(dir.path(), None).unwrap(),
            root_manifest
        );

        let nested_dir = dir.path().join(PROTOCOL_SUBDIR_NAME);
        fs::create_dir_all(&nested_dir).unwrap();
        let nested_manifest = nested_dir.join(MANIFEST_FILE_NAME);
        fs::write(&nested_manifest, "{}").unwrap();
        assert_eq!(
            locate_manifest_path(dir.path(), None).unwrap(),
            nested_manifest
        );

        let custom = dir.path().join("sub").join("cli.json");
        fs::create_dir_all(custom.parent().unwrap()).unwrap();
        fs::write(&custom, "{}").unwrap();
        assert_eq!(
            locate_manifest_path(dir.path(), Some(Path::new("sub/cli.json"))).unwrap(),
            custom
        );
    }
}
