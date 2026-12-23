//! Subprocess clients wrapping the delegated `eucli-run` and `eucli-release` CLIs.
//!
//! Resolves executables through the portable config value first and then
//! through `PATH` (including Windows `.exe` / `.cmd` / `.bat` shims).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};

use serde_json::Value;

use crate::common::resolve_executable_in_path;
use crate::error::{CliReleaseError, Result};

const DEFAULT_RUN_BIN: &str = "eucli-run";
const DEFAULT_RELEASE_BIN: &str = "eucli-release";

const CLI_TAG_TEMPLATE: &str = "{id}-v{version}";
const CLI_INDEX_MODE: &str = "aggregate-array";
const CLI_ARRAY_FIELD: &str = "tools";
const CLI_ID_FIELD: &str = "id";
const CLI_VERSION_FIELD: &str = "version";
const CLI_SORT_BY: &str = "id";
const CLI_TIMESTAMP_FIELD: &str = "generatedAt";
const CLI_HISTORY_FIELD: &str = "versions";

/// A multi-asset stateless `eucli-release publish` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleasePublishRequest {
    /// Resolved `eucli-release` executable (empty means resolve default from PATH).
    pub release_bin: String,
    /// GitHub repository (`owner/repo`) where the GitHub Release and assets are uploaded.
    pub release_repo: String,
    /// Channel index GitHub repository (`owner/repo`).
    pub index_repo: String,
    /// Channel index repository branch.
    pub index_branch: String,
    /// Relative path to the index file inside `index_repo`.
    pub index_file: String,
    /// CLI id.
    pub id: String,
    /// CLI strict `x.y.z` version.
    pub version: String,
    /// Release display name, e.g. `eucli-cf v0.5.1`.
    pub name: String,
    /// Human-readable description.
    pub description: String,
    /// Ordered asset paths uploaded to the GitHub Release.
    pub assets: Vec<PathBuf>,
    /// Temporary catalog entry template JSON file.
    pub entry_json_path: PathBuf,
    /// Whether to overwrite existing release assets.
    pub force: bool,
    /// Whether to run without mutating remote state.
    pub dry_run: bool,
}

/// A stateless `eucli-release unpublish` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseUnpublishRequest {
    /// Resolved `eucli-release` executable.
    pub release_bin: String,
    /// Channel index GitHub repository (`owner/repo`).
    pub index_repo: String,
    /// Channel index repository branch.
    pub index_branch: String,
    /// Relative path to the index file inside `index_repo`.
    pub index_file: String,
    /// CLI id.
    pub id: String,
    /// Whether to run without mutating remote state.
    pub dry_run: bool,
}

/// Client for the delegated `eucli-run` repository registry CLI.
pub trait EucliRunClient {
    /// Resolve the directory of a registered repository.
    fn resolve_repo_dir(&self, repo_id: &str, registry_override: Option<&Path>) -> Result<PathBuf>;

    /// Invoke `<eucli-run> [--registry <PATH>] actions <repo_id> --json`.
    fn list_actions_json(&self, repo_id: &str, registry_override: Option<&Path>) -> Result<Value>;

    /// Invoke `<eucli-run> [--registry <PATH>] run <repo_id> <action> --json [-- <extra_args...>]`.
    fn run_action_json_with_args(
        &self,
        repo_id: &str,
        action: &str,
        extra_args: &[String],
        registry_override: Option<&Path>,
    ) -> Result<Value>;

    /// Invoke `<eucli-run> [--registry <PATH>] run <repo_id> <action> --json`.
    fn run_action_json(
        &self,
        repo_id: &str,
        action: &str,
        registry_override: Option<&Path>,
    ) -> Result<Value>;
}

/// Client for the delegated `eucli-release` CLI.
pub trait EucliReleaseClient {
    /// Publish release assets and update the remote catalog.
    fn publish(&self, request: &ReleasePublishRequest) -> Result<Value>;

    /// Unpublish a CLI entry from the remote catalog.
    fn unpublish(&self, request: &ReleaseUnpublishRequest) -> Result<Value>;
}

/// `eucli-run` client backed by a subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliEucliRunClient {
    bin_name: String,
}

impl CliEucliRunClient {
    /// Build a client for the given executable name or path.
    pub fn new(bin_name: impl Into<String>) -> Self {
        Self {
            bin_name: bin_name.into(),
        }
    }
}

impl Default for CliEucliRunClient {
    fn default() -> Self {
        Self::new(DEFAULT_RUN_BIN)
    }
}

impl EucliRunClient for CliEucliRunClient {
    fn resolve_repo_dir(&self, repo_id: &str, registry_override: Option<&Path>) -> Result<PathBuf> {
        let executable = resolve_bin(Some(&self.bin_name), DEFAULT_RUN_BIN)?;
        let action = format!("path {repo_id}");
        let mut args: Vec<OsString> = Vec::new();
        push_registry_arg(&mut args, registry_override);
        args.push("path".into());
        args.push(repo_id.into());

        let output = run_tool(&executable, &args, DEFAULT_RUN_BIN, &action)?;
        if !output.status.success() {
            return Err(failed_output(DEFAULT_RUN_BIN, &action, &output));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let trimmed = stdout.trim();
        let directory = PathBuf::from(trimmed);
        if trimmed.is_empty() || !directory.is_dir() {
            return Err(CliReleaseError::Runner(format!(
                "{DEFAULT_RUN_BIN} {action} 返回了无效目录：{trimmed:?}"
            )));
        }
        Ok(directory)
    }

    fn list_actions_json(&self, repo_id: &str, registry_override: Option<&Path>) -> Result<Value> {
        let executable = resolve_bin(Some(&self.bin_name), DEFAULT_RUN_BIN)?;
        let action = format!("actions {repo_id} --json");
        let mut args: Vec<OsString> = Vec::new();
        push_registry_arg(&mut args, registry_override);
        args.push("actions".into());
        args.push(repo_id.into());
        args.push("--json".into());

        let output = run_tool(&executable, &args, DEFAULT_RUN_BIN, &action)?;
        if !output.status.success() {
            return Err(failed_output(DEFAULT_RUN_BIN, &action, &output));
        }
        let value = parse_stdout_json(DEFAULT_RUN_BIN, &action, &output)?;
        if !value.is_array() {
            return Err(CliReleaseError::Runner(format!(
                "{DEFAULT_RUN_BIN} {action} 没有返回 JSON 数组：{value}"
            )));
        }
        Ok(value)
    }

    fn run_action_json_with_args(
        &self,
        repo_id: &str,
        action: &str,
        extra_args: &[String],
        registry_override: Option<&Path>,
    ) -> Result<Value> {
        let executable = resolve_bin(Some(&self.bin_name), DEFAULT_RUN_BIN)?;
        let call = format!("run {repo_id} {action}");
        let mut args: Vec<OsString> = Vec::new();
        push_registry_arg(&mut args, registry_override);
        args.push("run".into());
        args.push(repo_id.into());
        args.push(action.into());
        args.push("--json".into());
        if !extra_args.is_empty() {
            args.push("--".into());
            args.extend(extra_args.iter().map(OsString::from));
        }

        let output = run_tool_streaming_stderr(&executable, &args, DEFAULT_RUN_BIN, &call)?;
        if !output.status.success() {
            return Err(streamed_failure(DEFAULT_RUN_BIN, &call, &output));
        }
        let receipt = parse_stdout_json(DEFAULT_RUN_BIN, &call, &output)?;
        let status = receipt.get("status").and_then(Value::as_str);
        if status != Some("succeeded") {
            let detail = receipt_error_field(&receipt)
                .map(str::to_string)
                .unwrap_or_else(|| receipt.to_string());
            return Err(CliReleaseError::Runner(format!(
                "{DEFAULT_RUN_BIN} {call} 回执状态为 {}：{detail}",
                status.unwrap_or("（缺失）")
            )));
        }
        Ok(receipt)
    }

    fn run_action_json(
        &self,
        repo_id: &str,
        action: &str,
        registry_override: Option<&Path>,
    ) -> Result<Value> {
        self.run_action_json_with_args(repo_id, action, &[], registry_override)
    }
}

/// Whether an `eucli-run actions --json` array declares `action_name`.
pub fn has_action(actions_json: &Value, action_name: &str) -> bool {
    actions_json
        .as_array()
        .map(|items| {
            items
                .iter()
                .any(|item| item.get("name").and_then(Value::as_str) == Some(action_name))
        })
        .unwrap_or(false)
}

/// Read an optional trimmed string field under `receipt.data.artifact[field]`.
pub fn extract_optional_artifact_field(receipt: &Value, field: &str) -> Option<String> {
    receipt
        .get("data")
        .and_then(|data| data.get("artifact"))
        .and_then(|artifact| artifact.get(field))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Extract the packaged artifact path (`.exe` or `.zip`) from a `eucli-run run --json` receipt.
///
/// Reads `data.artifact.path` first, falling back to `data.artifact.exePath`.
/// Relative paths resolve against `repo_dir`, absolute paths are used verbatim.
pub fn extract_artifact_path(receipt: &Value, repo_dir: &Path) -> Result<PathBuf> {
    let raw_path = extract_optional_artifact_field(receipt, "path")
        .or_else(|| extract_optional_artifact_field(receipt, "exePath"))
        .ok_or_else(|| {
            CliReleaseError::Runner(format!(
                "{DEFAULT_RUN_BIN} 回执缺少 data.artifact.path（或 exePath），无法定位打包产物"
            ))
        })?;
    let candidate = Path::new(&raw_path);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        repo_dir.join(candidate)
    };
    if !resolved.is_file() {
        return Err(CliReleaseError::Runner(format!(
            "{DEFAULT_RUN_BIN} 回执中的打包产物不存在或不是文件：{}",
            resolved.display()
        )));
    }
    Ok(resolved)
}

/// `eucli-release` client backed by a subprocess.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CliEucliReleaseClient;

impl CliEucliReleaseClient {
    /// Build a client; the binary is resolved from each request.
    pub fn new() -> Self {
        Self
    }
}

impl EucliReleaseClient for CliEucliReleaseClient {
    fn publish(&self, request: &ReleasePublishRequest) -> Result<Value> {
        let executable = resolve_bin(Some(&request.release_bin), DEFAULT_RELEASE_BIN)?;
        let args = build_publish_args(request);
        run_json_success(&executable, &args, DEFAULT_RELEASE_BIN, "publish")
    }

    fn unpublish(&self, request: &ReleaseUnpublishRequest) -> Result<Value> {
        let executable = resolve_bin(Some(&request.release_bin), DEFAULT_RELEASE_BIN)?;
        let args = build_unpublish_args(request);
        run_json_success(&executable, &args, DEFAULT_RELEASE_BIN, "unpublish")
    }
}

/// Build the exact stateless CLI arguments forwarded to `eucli-release publish`.
pub fn build_publish_args(request: &ReleasePublishRequest) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "publish".into(),
        "--release-repo".into(),
        request.release_repo.as_str().into(),
        "--tag-template".into(),
        CLI_TAG_TEMPLATE.into(),
        "--id".into(),
        request.id.as_str().into(),
        "--version".into(),
        request.version.as_str().into(),
        "--name".into(),
        request.name.as_str().into(),
        "--description".into(),
        request.description.as_str().into(),
    ];
    for asset in &request.assets {
        args.push("--asset".into());
        args.push(asset.as_os_str().to_owned());
    }
    args.extend([
        OsString::from("--entry"),
        request.entry_json_path.as_os_str().to_owned(),
        "--index-repo".into(),
        request.index_repo.as_str().into(),
        "--index-branch".into(),
        request.index_branch.as_str().into(),
        "--index-mode".into(),
        CLI_INDEX_MODE.into(),
        "--index-file".into(),
        request.index_file.as_str().into(),
        "--array-field".into(),
        CLI_ARRAY_FIELD.into(),
        "--id-field".into(),
        CLI_ID_FIELD.into(),
        "--version-field".into(),
        CLI_VERSION_FIELD.into(),
        "--sort-by".into(),
        CLI_SORT_BY.into(),
        "--timestamp-field".into(),
        CLI_TIMESTAMP_FIELD.into(),
        "--require-existing-index".into(),
        "--history-field".into(),
        CLI_HISTORY_FIELD.into(),
    ]);
    if request.force {
        args.push("--force".into());
    }
    if request.dry_run {
        args.push("--dry-run".into());
    }
    args.push("--json".into());
    args
}

/// Build the exact stateless CLI arguments forwarded to `eucli-release unpublish`.
pub fn build_unpublish_args(request: &ReleaseUnpublishRequest) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "unpublish".into(),
        "--index-repo".into(),
        request.index_repo.as_str().into(),
        "--index-branch".into(),
        request.index_branch.as_str().into(),
        "--index-mode".into(),
        CLI_INDEX_MODE.into(),
        "--index-file".into(),
        request.index_file.as_str().into(),
        "--array-field".into(),
        CLI_ARRAY_FIELD.into(),
        "--id-field".into(),
        CLI_ID_FIELD.into(),
        "--version-field".into(),
        CLI_VERSION_FIELD.into(),
        "--timestamp-field".into(),
        CLI_TIMESTAMP_FIELD.into(),
        "--id".into(),
        request.id.as_str().into(),
    ];
    if request.dry_run {
        args.push("--dry-run".into());
    }
    args.push("--json".into());
    args
}

fn resolve_bin(configured: Option<&str>, fallback: &str) -> Result<PathBuf> {
    let name = configured
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(fallback);
    resolve_executable_in_path(name)
        .ok_or_else(|| CliReleaseError::Runner(format!("在 PATH 中找不到可执行文件：{name}")))
}

fn push_registry_arg(args: &mut Vec<OsString>, registry_override: Option<&Path>) {
    if let Some(registry) = registry_override {
        args.push("--registry".into());
        args.push(registry.as_os_str().to_owned());
    }
}

fn run_tool(executable: &Path, args: &[OsString], label: &str, action: &str) -> Result<Output> {
    Command::new(executable)
        .args(args)
        .output()
        .map_err(|error| CliReleaseError::Runner(format!("启动 {label} {action} 失败：{error}")))
}

fn run_tool_streaming_stderr(
    executable: &Path,
    args: &[OsString],
    label: &str,
    action: &str,
) -> Result<Output> {
    Command::new(executable)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| CliReleaseError::Runner(format!("启动 {label} {action} 失败：{error}")))
}

fn streamed_failure(label: &str, action: &str, output: &Output) -> CliReleaseError {
    let receipt_error = serde_json::from_slice::<Value>(&output.stdout)
        .ok()
        .and_then(|receipt| receipt_error_field(&receipt).map(str::to_string));
    match receipt_error {
        Some(detail) => CliReleaseError::Runner(format!(
            "{label} {action} 执行失败（{}）：{detail}",
            describe_exit_status(&output.status)
        )),
        None => failed_output(label, action, output),
    }
}

fn describe_exit_status(status: &ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("退出码 {code}"),
        None => "被信号终止".to_string(),
    }
}

fn receipt_error_field(receipt: &Value) -> Option<&str> {
    receipt
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|error| !error.is_empty())
}

fn run_json_success(
    executable: &Path,
    args: &[OsString],
    label: &str,
    action: &str,
) -> Result<Value> {
    let output = run_tool(executable, args, label, action)?;
    if !output.status.success() {
        return Err(failed_output(label, action, &output));
    }
    parse_stdout_json(label, action, &output)
}

fn failed_output(label: &str, action: &str, output: &Output) -> CliReleaseError {
    let code = output
        .status
        .code()
        .map(|code| code.to_string())
        .unwrap_or_else(|| "terminated by signal".to_string());
    let mut message = format!("{label} {action} 执行失败（退出码 {code}）");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    if !stderr.is_empty() {
        message.push_str(&format!("；stderr: {stderr}"));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stdout = stdout.trim();
    if !stdout.is_empty() {
        message.push_str(&format!("；stdout: {stdout}"));
    }
    CliReleaseError::Runner(message)
}

fn parse_stdout_json(label: &str, action: &str, output: &Output) -> Result<Value> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err(CliReleaseError::Runner(format!(
            "{label} {action} 没有输出 JSON"
        )));
    }
    serde_json::from_str(trimmed).map_err(|error| {
        CliReleaseError::Runner(format!(
            "解析 {label} {action} 输出失败：{error}；stdout: {trimmed}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_strings(args: Vec<OsString>) -> Vec<String> {
        args.into_iter()
            .map(|item| item.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn builds_exact_stateless_publish_args() {
        let request = ReleasePublishRequest {
            release_bin: String::new(),
            release_repo: "noelle-silva/eucli-recycle".to_string(),
            index_repo: "noelle-silva/eucli-cli-release".to_string(),
            index_branch: "main".to_string(),
            index_file: "catalog.json".to_string(),
            id: "eucli-recycle".to_string(),
            version: "0.2.0".to_string(),
            name: "eucli-recycle v0.2.0".to_string(),
            description: "Safe Recycle Bin CLI".to_string(),
            assets: vec![
                PathBuf::from("a.zip"),
                PathBuf::from("eucli-recycle.exe"),
                PathBuf::from("SHA256SUMS.txt"),
            ],
            entry_json_path: PathBuf::from("entry.json"),
            force: true,
            dry_run: true,
        };

        assert_eq!(
            to_strings(build_publish_args(&request)),
            vec![
                "publish",
                "--release-repo",
                "noelle-silva/eucli-recycle",
                "--tag-template",
                "{id}-v{version}",
                "--id",
                "eucli-recycle",
                "--version",
                "0.2.0",
                "--name",
                "eucli-recycle v0.2.0",
                "--description",
                "Safe Recycle Bin CLI",
                "--asset",
                "a.zip",
                "--asset",
                "eucli-recycle.exe",
                "--asset",
                "SHA256SUMS.txt",
                "--entry",
                "entry.json",
                "--index-repo",
                "noelle-silva/eucli-cli-release",
                "--index-branch",
                "main",
                "--index-mode",
                "aggregate-array",
                "--index-file",
                "catalog.json",
                "--array-field",
                "tools",
                "--id-field",
                "id",
                "--version-field",
                "version",
                "--sort-by",
                "id",
                "--timestamp-field",
                "generatedAt",
                "--require-existing-index",
                "--history-field",
                "versions",
                "--force",
                "--dry-run",
                "--json",
            ]
        );
    }

    #[test]
    fn builds_exact_stateless_unpublish_args() {
        let request = ReleaseUnpublishRequest {
            release_bin: String::new(),
            index_repo: "noelle-silva/eucli-cli-release".to_string(),
            index_branch: "main".to_string(),
            index_file: "catalog.json".to_string(),
            id: "eucli-recycle".to_string(),
            dry_run: false,
        };

        assert_eq!(
            to_strings(build_unpublish_args(&request)),
            vec![
                "unpublish",
                "--index-repo",
                "noelle-silva/eucli-cli-release",
                "--index-branch",
                "main",
                "--index-mode",
                "aggregate-array",
                "--index-file",
                "catalog.json",
                "--array-field",
                "tools",
                "--id-field",
                "id",
                "--version-field",
                "version",
                "--timestamp-field",
                "generatedAt",
                "--id",
                "eucli-recycle",
                "--json",
            ]
        );
    }
}
