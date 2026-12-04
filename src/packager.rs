//! Standardized 3-asset CLI bundle construction.
//!
//! Turns either a compiled `.exe` binary OR a raw `.zip` archive produced by a
//! CLI repository into the uniform `eucli-cli` release bundle inside an
//! external output directory (strictly read-only to the source repository):
//!
//! 1. `<windowsExecutable>` (standalone binary)
//! 2. `<id>-v<version>-windows-x86_64.zip` (deterministic Deflate archive
//!    containing `<windowsExecutable>` plus any declared `package.include`
//!    files)
//! 3. `SHA256SUMS.txt` (LF-terminated SHA-256 checksums for the zip and exe)

use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

use crate::common::{
    artifact_facts, has_windows_drive_prefix, read_version, standard_archive_name, ArtifactFacts,
    CHECKSUMS_FILE_NAME,
};
use crate::error::{CliReleaseError, Result};
use crate::manifest::{self, ManifestFacts};

/// Output of packaging a standardized 3-asset CLI release bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackBundleResult {
    /// CLI id.
    pub id: String,
    /// Strict `x.y.z` version read from `versionSource`.
    pub version: String,
    /// Absolute directory holding all 3 bundle files.
    pub bundle_dir: PathBuf,
    /// Standardized `<id>-v<version>-windows-x86_64.zip` archive.
    pub archive: ArtifactFacts,
    /// Standalone `<windowsExecutable>` binary.
    pub executable: ArtifactFacts,
    /// `SHA256SUMS.txt` checksum file.
    pub checksums: ArtifactFacts,
}

impl PackBundleResult {
    /// Ordered asset paths uploaded to `eucli-release` (`zip`, `exe`, `SHA256SUMS.txt`).
    pub fn ordered_asset_paths(&self) -> Vec<PathBuf> {
        vec![
            self.archive.path.clone(),
            self.executable.path.clone(),
            self.checksums.path.clone(),
        ]
    }
}

/// Unpack a ZIP archive into `target_dir`, rejecting unsafe entry names.
pub fn unpack_zip_safe(archive_path: &Path, target_dir: &Path) -> Result<()> {
    let archive_file = fs::File::open(archive_path).map_err(|error| {
        CliReleaseError::io(format!("打开压缩包失败：{}", archive_path.display()), error)
    })?;
    let mut archive = ZipArchive::new(archive_file)
        .map_err(|error| CliReleaseError::Package(format!("压缩包结构损坏：{error}")))?;
    fs::create_dir_all(target_dir).map_err(|error| {
        CliReleaseError::io(format!("创建解包目录失败：{}", target_dir.display()), error)
    })?;

    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| CliReleaseError::Package(format!("读取压缩包条目失败：{error}")))?;
        if entry.enclosed_name().is_none() {
            return Err(unsafe_entry_error(entry.name()));
        }
        let relative = match safe_relative_entry_path(entry.name())? {
            Some(relative) => relative,
            None => continue,
        };
        let destination = target_dir.join(relative);
        if entry.is_dir() {
            fs::create_dir_all(&destination).map_err(|error| {
                CliReleaseError::io(
                    format!("创建解包目录失败：{}", destination.display()),
                    error,
                )
            })?;
            continue;
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                CliReleaseError::io(format!("创建解包目录失败：{}", parent.display()), error)
            })?;
        }
        let mut output = fs::File::create(&destination).map_err(|error| {
            CliReleaseError::io(
                format!("写入解包文件失败：{}", destination.display()),
                error,
            )
        })?;
        io::copy(&mut entry, &mut output).map_err(|error| {
            CliReleaseError::io(
                format!("写入解包文件失败：{}", destination.display()),
                error,
            )
        })?;
    }
    Ok(())
}

fn safe_relative_entry_path(raw_name: &str) -> Result<Option<PathBuf>> {
    if raw_name.contains('\0') {
        return Err(unsafe_entry_error(raw_name));
    }
    let normalized = raw_name.replace('\\', "/");
    if normalized.is_empty() || normalized == "." {
        return Ok(None);
    }
    if normalized.starts_with('/') || has_windows_drive_prefix(&normalized) {
        return Err(unsafe_entry_error(raw_name));
    }
    let mut relative = PathBuf::new();
    for segment in normalized.split('/') {
        match segment {
            "" | "." => continue,
            ".." => return Err(unsafe_entry_error(raw_name)),
            segment => relative.push(segment),
        }
    }
    if relative.as_os_str().is_empty() {
        return Ok(None);
    }
    Ok(Some(relative))
}

fn unsafe_entry_error(raw_name: &str) -> CliReleaseError {
    CliReleaseError::Package(format!("压缩包含不安全路径：{raw_name}"))
}

/// Pack `source_dir` into a deterministic Deflate ZIP at `target_path`.
///
/// Entries are sorted ascending by forward-slash relative path and stamped
/// with the fixed DOS epoch timestamp so identical inputs always yield
/// byte-identical archives.
pub fn pack_zip_dir(source_dir: &Path, target_path: &Path) -> Result<()> {
    let files = collect_files(source_dir)?;
    let target_file = fs::File::create(target_path).map_err(|error| {
        CliReleaseError::io(
            format!("创建发布压缩包失败：{}", target_path.display()),
            error,
        )
    })?;
    let mut writer = ZipWriter::new(BufWriter::new(target_file));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .last_modified_time(DateTime::default())
        .unix_permissions(0o644);
    for (relative, absolute) in files {
        writer
            .start_file(relative.as_str(), options)
            .map_err(|error| CliReleaseError::Package(format!("写入发布压缩包失败：{error}")))?;
        let mut input = fs::File::open(&absolute).map_err(|error| {
            CliReleaseError::io(format!("读取待打包文件失败：{}", absolute.display()), error)
        })?;
        io::copy(&mut input, &mut writer)
            .map_err(|error| CliReleaseError::Package(format!("写入发布压缩包失败：{error}")))?;
    }
    let mut buffered = writer
        .finish()
        .map_err(|error| CliReleaseError::Package(format!("完成发布压缩包失败：{error}")))?;
    buffered.flush().map_err(|error| {
        CliReleaseError::io(
            format!("刷新发布压缩包失败：{}", target_path.display()),
            error,
        )
    })?;
    Ok(())
}

fn collect_files(source_dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let mut pending = vec![source_dir.to_path_buf()];
    while let Some(current_dir) = pending.pop() {
        let entries = fs::read_dir(&current_dir).map_err(|error| {
            CliReleaseError::io(format!("读取目录失败：{}", current_dir.display()), error)
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                CliReleaseError::io(format!("读取目录失败：{}", current_dir.display()), error)
            })?;
            let file_type = entry.file_type().map_err(|error| {
                CliReleaseError::io(
                    format!("读取文件类型失败：{}", entry.path().display()),
                    error,
                )
            })?;
            if file_type.is_dir() {
                pending.push(entry.path());
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let path = entry.path();
            let relative = path
                .strip_prefix(source_dir)
                .map_err(|error| CliReleaseError::Package(format!("解析相对路径失败：{error}")))?
                .components()
                .map(|component| component.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            files.push((relative, path));
        }
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

/// Package a compiled `.exe` or raw `.zip` into the standardized 3-asset CLI bundle.
pub fn pack_cli_bundle(
    repo_dir: &Path,
    manifest_override: Option<&Path>,
    input_path: &Path,
    out_dir: &Path,
) -> Result<PackBundleResult> {
    let (_, facts) = manifest::load_manifest_facts(repo_dir, manifest_override)?;
    pack_cli_bundle_with_facts(repo_dir, &facts, input_path, out_dir)
}

/// Same as [`pack_cli_bundle`] when `ManifestFacts` have already been loaded.
pub fn pack_cli_bundle_with_facts(
    repo_dir: &Path,
    facts: &ManifestFacts,
    input_path: &Path,
    out_dir: &Path,
) -> Result<PackBundleResult> {
    let version = read_version(repo_dir, &facts.version_source)?;
    let input_meta = fs::metadata(input_path).map_err(|_| {
        CliReleaseError::Package(format!("输入产物不存在：{}", input_path.display()))
    })?;
    if !input_meta.is_file() || input_meta.len() == 0 {
        return Err(CliReleaseError::Package(format!(
            "输入产物必须是非空文件：{}",
            input_path.display()
        )));
    }

    let temp_dir =
        tempfile::tempdir().map_err(|error| CliReleaseError::io("创建临时打包目录失败", error))?;
    let source_exe =
        extract_executable_from_input(input_path, &facts.windows_executable, temp_dir.path())?;

    let stage_dir = temp_dir.path().join("stage");
    fs::create_dir_all(&stage_dir)
        .map_err(|error| CliReleaseError::io("创建压缩包暂存目录失败", error))?;

    let staged_exe = stage_dir.join(&facts.windows_executable);
    fs::copy(&source_exe, &staged_exe).map_err(|error| {
        CliReleaseError::io(
            format!("复制可执行文件到暂存目录失败：{}", staged_exe.display()),
            error,
        )
    })?;

    for include_rel in &facts.include {
        let source_file = repo_dir.join(include_rel);
        let meta = fs::metadata(&source_file).map_err(|_| {
            CliReleaseError::Package(format!("package.include 指定的文件不存在：{include_rel}"))
        })?;
        if !meta.is_file() {
            return Err(CliReleaseError::Package(format!(
                "package.include 必须是普通文件：{include_rel}"
            )));
        }
        let dest = stage_dir.join(include_rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                CliReleaseError::io(format!("创建暂存子目录失败：{}", parent.display()), error)
            })?;
        }
        fs::copy(&source_file, &dest).map_err(|error| {
            CliReleaseError::io(format!("复制附加文件失败：{include_rel}"), error)
        })?;
    }

    let resolved_out_dir = std::path::absolute(out_dir).map_err(|error| {
        CliReleaseError::io(format!("解析输出目录失败：{}", out_dir.display()), error)
    })?;
    fs::create_dir_all(&resolved_out_dir).map_err(|error| {
        CliReleaseError::io(
            format!("创建输出目录失败：{}", resolved_out_dir.display()),
            error,
        )
    })?;

    let exe_out_path = resolved_out_dir.join(&facts.windows_executable);
    fs::copy(&source_exe, &exe_out_path).map_err(|error| {
        CliReleaseError::io(
            format!("写出独立可执行文件失败：{}", exe_out_path.display()),
            error,
        )
    })?;

    let archive_name = standard_archive_name(&facts.id, &version);
    let archive_out_path = resolved_out_dir.join(&archive_name);
    pack_zip_dir(&stage_dir, &archive_out_path)?;

    let archive_facts = artifact_facts(&archive_out_path)?;
    let exe_facts = artifact_facts(&exe_out_path)?;

    let checksums_text = format_checksums(&archive_facts, &exe_facts);
    let checksums_out_path = resolved_out_dir.join(CHECKSUMS_FILE_NAME);
    fs::write(&checksums_out_path, checksums_text.as_bytes()).map_err(|error| {
        CliReleaseError::io(
            format!("写出校验清单失败：{}", checksums_out_path.display()),
            error,
        )
    })?;
    let checksums_facts = artifact_facts(&checksums_out_path)?;

    Ok(PackBundleResult {
        id: facts.id.clone(),
        version,
        bundle_dir: resolved_out_dir,
        archive: archive_facts,
        executable: exe_facts,
        checksums: checksums_facts,
    })
}

/// Format `SHA256SUMS.txt` content in canonical order (archive first, exe second).
pub fn format_checksums(archive: &ArtifactFacts, executable: &ArtifactFacts) -> String {
    format!(
        "{}  {}\n{}  {}\n",
        archive.sha256, archive.file_name, executable.sha256, executable.file_name
    )
}

fn extract_executable_from_input(
    input_path: &Path,
    expected_exe_name: &str,
    temp_root: &Path,
) -> Result<PathBuf> {
    let ext = input_path
        .extension()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase);

    if ext.as_deref() == Some("zip") {
        let unpack_dir = temp_root.join("unpacked");
        unpack_zip_safe(input_path, &unpack_dir)?;
        return find_executable_in_dir(&unpack_dir, expected_exe_name);
    }

    Ok(input_path.to_path_buf())
}

fn find_executable_in_dir(root: &Path, expected_exe_name: &str) -> Result<PathBuf> {
    let direct = root.join(expected_exe_name);
    if direct.is_file() {
        return Ok(direct);
    }
    let expected_lower = expected_exe_name.to_ascii_lowercase();
    let files = collect_files(root)?;
    let matches: Vec<PathBuf> = files
        .into_iter()
        .filter_map(|(_, abs)| {
            let file_name = abs.file_name()?.to_string_lossy().to_ascii_lowercase();
            (file_name == expected_lower).then_some(abs)
        })
        .collect();
    match matches.len() {
        1 => Ok(matches.into_iter().next().unwrap()),
        0 => Err(CliReleaseError::Package(format!(
            "输入压缩包中找不到可执行文件：{expected_exe_name}"
        ))),
        count => Err(CliReleaseError::Package(format!(
            "输入压缩包中存在 {count} 个同名可执行文件：{expected_exe_name}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_sample_repo(dir: &Path) {
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"demo-cli\"\nversion = \"0.2.3\"\n",
        )
        .unwrap();
        fs::write(dir.join("README.md"), "# demo-cli\n").unwrap();
        fs::write(
            dir.join("eucli-cli.json"),
            r#"{
              "id": "demo-cli",
              "name": "demo-cli",
              "description": "Demo CLI tool",
              "versionSource": "Cargo.toml",
              "package": {
                "windowsExecutable": "demo-cli.exe",
                "include": ["README.md"]
              }
            }"#,
        )
        .unwrap();
    }

    #[test]
    fn packs_from_raw_exe_deterministically_without_touching_repo() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        create_sample_repo(&repo);

        let raw_exe = dir.path().join("built").join("demo-cli.exe");
        fs::create_dir_all(raw_exe.parent().unwrap()).unwrap();
        fs::write(&raw_exe, b"MZ-fake-exe-payload").unwrap();

        let out1 = dir.path().join("out1");
        let out2 = dir.path().join("out2");
        let res1 = pack_cli_bundle(&repo, None, &raw_exe, &out1).unwrap();
        let res2 = pack_cli_bundle(&repo, None, &raw_exe, &out2).unwrap();

        assert_eq!(res1.id, "demo-cli");
        assert_eq!(res1.version, "0.2.3");
        assert_eq!(res1.archive.file_name, "demo-cli-v0.2.3-windows-x86_64.zip");
        assert_eq!(res1.executable.file_name, "demo-cli.exe");
        assert_eq!(res1.checksums.file_name, "SHA256SUMS.txt");
        assert_eq!(res1.archive.sha256, res2.archive.sha256);
        assert_eq!(res1.executable.sha256, res2.executable.sha256);
        assert_eq!(res1.checksums.sha256, res2.checksums.sha256);

        // Source repo must remain untouched (still exactly the 3 original files).
        let repo_entries: Vec<String> = fs::read_dir(&repo)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(repo_entries.len(), 3);
    }

    #[test]
    fn packs_from_raw_zip_input() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        create_sample_repo(&repo);

        let raw_stage = dir.path().join("raw-stage");
        fs::create_dir_all(raw_stage.join("nested")).unwrap();
        fs::write(raw_stage.join("nested").join("demo-cli.exe"), b"MZ-zip-exe").unwrap();
        let raw_zip = dir.path().join("raw.zip");
        pack_zip_dir(&raw_stage, &raw_zip).unwrap();

        let out = dir.path().join("bundle");
        let res = pack_cli_bundle(&repo, None, &raw_zip, &out).unwrap();
        assert_eq!(fs::read(&res.executable.path).unwrap(), b"MZ-zip-exe");
        let sums = fs::read_to_string(&res.checksums.path).unwrap();
        assert!(sums.contains(&res.archive.sha256));
        assert!(sums.contains(&res.executable.sha256));
    }
}
