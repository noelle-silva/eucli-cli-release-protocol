//! Pure portable configuration (`config.toml` next to the executable).
//!
//! There is deliberately no global config directory: the file always travels
//! with the executable unless an explicit `--config` path is provided.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CliReleaseError, Result};

/// Portable configuration shared by every subcommand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliConfig {
    /// Default release target passed to `eucli-release`.
    #[serde(default = "default_target")]
    pub default_target: String,
    /// Optional explicit `eucli-release` executable path or name.
    #[serde(default)]
    pub eucli_release_bin: Option<String>,
    /// Optional explicit `eucli-run` executable path or name.
    #[serde(default)]
    pub eucli_run_bin: Option<String>,
    /// Optional external CLI release bundle output root directory.
    /// Relative paths resolve against the directory containing `config.toml`.
    #[serde(default)]
    pub cli_out_dir: Option<String>,
}

impl Default for CliConfig {
    fn default() -> Self {
        Self {
            default_target: default_target(),
            eucli_release_bin: None,
            eucli_run_bin: None,
            cli_out_dir: None,
        }
    }
}

fn default_target() -> String {
    "eucli-cli".to_string()
}

/// Resolve the config file path: explicit flag first, otherwise next to the exe.
pub fn resolve_config_path(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    let executable = std::env::current_exe()
        .map_err(|error| CliReleaseError::io("获取当前可执行文件路径失败", error))?;
    let directory = executable.parent().ok_or(CliReleaseError::ExeDirNotFound)?;
    Ok(directory.join("config.toml"))
}

/// Load the config, falling back to defaults when the file does not exist.
pub fn load_config(path: &Path) -> Result<CliConfig> {
    if !path.exists() {
        return Ok(CliConfig::default());
    }
    let text = fs::read_to_string(path).map_err(|error| {
        CliReleaseError::io(format!("读取配置文件失败：{}", path.display()), error)
    })?;
    let config: CliConfig = toml::from_str(&text)
        .map_err(|error| CliReleaseError::Config(format!("解析配置文件失败：{error}")))?;
    validate(&config)?;
    Ok(config)
}

/// Persist the config, creating parent directories as needed.
pub fn save_config(path: &Path, config: &CliConfig) -> Result<()> {
    validate(config)?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|error| {
                CliReleaseError::io(format!("创建配置目录失败：{}", parent.display()), error)
            })?;
        }
    }
    let text = toml::to_string_pretty(config)
        .map_err(|error| CliReleaseError::Config(format!("序列化配置失败：{error}")))?;
    fs::write(path, text).map_err(|error| {
        CliReleaseError::io(format!("写入配置文件失败：{}", path.display()), error)
    })
}

fn validate(config: &CliConfig) -> Result<()> {
    if config.default_target.trim().is_empty() {
        return Err(CliReleaseError::Config(
            "配置项 default_target 不能为空".to_string(),
        ));
    }
    Ok(())
}

/// Resolve the default external CLI release bundle directory for `<cli_id>` at `<version>`:
/// - If `config.cli_out_dir` is configured (non-empty): `<cli_out_dir>/<cli_id>/v<version>`
///   (relative paths resolve against the parent directory of `config_path`).
/// - Otherwise: `<config_dir>/dist/<cli_id>/v<version>`.
pub fn resolve_bundle_out_dir(
    config_path: &Path,
    config: &CliConfig,
    cli_id: &str,
    version: &str,
) -> Result<PathBuf> {
    let config_dir = config_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let root = match config.cli_out_dir.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => {
            let base = Path::new(raw);
            if base.is_absolute() {
                base.to_path_buf()
            } else {
                config_dir.join(base)
            }
        }
        _ => config_dir.join("dist"),
    };
    let candidate = root.join(cli_id).join(format!("v{version}"));
    std::path::absolute(&candidate).map_err(|error| {
        CliReleaseError::io(
            format!("解析 CLI 发布产物目录失败：{}", candidate.display()),
            error,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_config_returns_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let config = load_config(&dir.path().join("config.toml")).unwrap();
        assert_eq!(config, CliConfig::default());
        assert_eq!(config.default_target, "eucli-cli");
        assert!(config.eucli_release_bin.is_none());
        assert!(config.eucli_run_bin.is_none());
        assert!(config.cli_out_dir.is_none());
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        let config = CliConfig {
            default_target: "staging-cli".to_string(),
            eucli_release_bin: Some("C:/tools/eucli-release.cmd".to_string()),
            eucli_run_bin: Some("eucli-run".to_string()),
            cli_out_dir: Some("cli-bundles".to_string()),
        };

        save_config(&path, &config).unwrap();
        assert!(path.is_file());
        assert_eq!(load_config(&path).unwrap(), config);
    }

    #[test]
    fn default_bundle_out_dir_sits_under_config_dist() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let resolved =
            resolve_bundle_out_dir(&config_path, &CliConfig::default(), "eucli-cf", "0.5.1")
                .unwrap();
        assert_eq!(
            resolved,
            dir.path().join("dist").join("eucli-cf").join("v0.5.1")
        );
    }

    #[test]
    fn relative_cli_out_dir_resolves_against_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let config = CliConfig {
            cli_out_dir: Some(" cli-bundles ".to_string()),
            ..CliConfig::default()
        };
        let resolved = resolve_bundle_out_dir(&config_path, &config, "eucli-cf", "0.5.1").unwrap();
        assert_eq!(
            resolved,
            dir.path()
                .join("cli-bundles")
                .join("eucli-cf")
                .join("v0.5.1")
        );
    }

    #[test]
    fn empty_default_target_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let config = CliConfig {
            default_target: "   ".to_string(),
            ..CliConfig::default()
        };
        let error = save_config(&path, &config).unwrap_err();
        assert!(matches!(error, CliReleaseError::Config(_)));
        assert!(!path.exists());
    }
}
