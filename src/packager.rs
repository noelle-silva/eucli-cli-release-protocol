//! Standardized single- or multi-platform CLI bundle construction.
//!
//! Turns compiled executables (or raw `.zip` / `.tar.gz` archives) into the
//! uniform `eucli-cli` release bundle inside an external output directory
//! (strictly read-only to the source repository):
//!
//! - `windows-x86_64`:
//!   - `<windowsExecutable>` (standalone binary, e.g. `edm.exe`)
//!   - `<id>-v<version>-windows-x86_64.zip` (deterministic Deflate archive
//!     containing `<windowsExecutable>` plus any declared `package.include` files)
//! - `linux-x86_64` / `linux-aarch64`:
//!   - `<linuxExecutable>-<platform>` (standalone binary, e.g. `edm-linux-x86_64`, `0o755`)
//!   - `<id>-v<version>-<platform>.tar.gz` (deterministic gzip tar archive
//!     containing `<linuxExecutable>` with mode `0o755` plus any declared
//!     `package.include` files)
//! - Unified `SHA256SUMS.txt` (LF-terminated SHA-256 checksums for every
//!   packaged archive and standalone binary in canonical platform order)

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use flate2::{Compression, GzBuilder};
use serde::Serialize;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

use crate::common::{
    artifact_facts, has_windows_drive_prefix, read_version, ArtifactFacts, TargetPlatform,
    CHECKSUMS_FILE_NAME,
};
use crate::error::{CliReleaseError, Result};
use crate::manifest::{self, ManifestFacts};

/// One platform's input executable or raw archive passed to [`pack_cli_bundle_platforms`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformInput {
    /// Target platform for this input artifact.
    pub platform: TargetPlatform,
    /// Path to the compiled executable or raw archive (`.zip` / `.tar.gz`).
    pub input_path: PathBuf,
}

/// Packaged archive + standalone binary facts for one target platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackedPlatformBundle {
    /// Target platform identifier (`windows-x86_64`, `linux-x86_64`, `linux-aarch64`).
    pub platform: TargetPlatform,
    /// Standardized platform archive (`.zip` or `.tar.gz`).
    pub archive: ArtifactFacts,
    /// Standalone executable asset for this platform.
    pub executable: ArtifactFacts,
}

/// Output of packaging a standardized single- or multi-platform CLI release bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackBundleResult {
    /// CLI id.
    pub id: String,
    /// Strict `x.y.z` version read from `versionSource`.
    pub version: String,
    /// Absolute directory holding all bundle files.
    pub bundle_dir: PathBuf,
    /// Primary archive (first platform in canonical order; kept for v0.1 JSON compatibility).
    pub archive: ArtifactFacts,
    /// Primary standalone executable (first platform in canonical order; kept for v0.1 compatibility).
    pub executable: ArtifactFacts,
    /// All packaged platforms in canonical order (`windows-x86_64`, `linux-x86_64`, `linux-aarch64`).
    pub platforms: Vec<PackedPlatformBundle>,
    /// Unified `SHA256SUMS.txt` checksum file.
    pub checksums: ArtifactFacts,
}

impl PackBundleResult {
    /// Ordered asset paths uploaded to `eucli-release` (all platform archives +
    /// standalone binaries in canonical platform order, followed by `SHA256SUMS.txt`).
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

/// Safely unpack a `.tar.gz` archive into `target_dir` and return a map of
/// normalized relative file paths to their recorded Unix mode bits.
///
/// Rejects symlinks, hardlinks, special files, absolute paths, and `..` traversal.
pub fn unpack_tar_gz_safe(archive_path: &Path, target_dir: &Path) -> Result<BTreeMap<String, u32>> {
    let archive_file = fs::File::open(archive_path).map_err(|error| {
        CliReleaseError::io(format!("打开压缩包失败：{}", archive_path.display()), error)
    })?;
    let decoder = GzDecoder::new(archive_file);
    let mut archive = tar::Archive::new(decoder);
    fs::create_dir_all(target_dir).map_err(|error| {
        CliReleaseError::io(format!("创建解包目录失败：{}", target_dir.display()), error)
    })?;

    let mut modes = BTreeMap::new();
    let entries = archive
        .entries()
        .map_err(|error| CliReleaseError::Package(format!("压缩包结构损坏：{error}")))?;
    for entry in entries {
        let mut entry = entry
            .map_err(|error| CliReleaseError::Package(format!("读取压缩包条目失败：{error}")))?;
        let entry_type = entry.header().entry_type();
        let raw_path = entry
            .path()
            .map_err(|error| CliReleaseError::Package(format!("读取压缩包路径失败：{error}")))?
            .to_string_lossy()
            .into_owned();
        if !(entry_type.is_file() || entry_type.is_dir()) {
            return Err(CliReleaseError::Package(format!(
                "压缩包含不允许的条目类型（{entry_type:?}）：{raw_path}"
            )));
        }
        let relative = match safe_relative_entry_path(&raw_path)? {
            Some(relative) => relative,
            None => continue,
        };
        let destination = target_dir.join(&relative);
        if entry_type.is_dir() {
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
        let mode = entry.header().mode().unwrap_or(0o644);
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
        if (mode & 0o111) != 0 {
            set_unix_executable(&destination)?;
        }
        let normalized_key = relative
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        modes.insert(normalized_key, mode);
    }
    Ok(modes)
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

/// Pack `source_dir` into a deterministic `.tar.gz` archive at `target_path`.
///
/// Entries are sorted ascending by forward-slash relative path with zeroed
/// mtime/uid/gid; `executable_rel` is stamped with mode `0o755` while all
/// other files receive `0o644`.
pub fn pack_tar_gz_dir(source_dir: &Path, target_path: &Path, executable_rel: &str) -> Result<()> {
    let files = collect_files(source_dir)?;
    let target_file = fs::File::create(target_path).map_err(|error| {
        CliReleaseError::io(
            format!("创建发布压缩包失败：{}", target_path.display()),
            error,
        )
    })?;
    let gz = GzBuilder::new()
        .mtime(0)
        .write(BufWriter::new(target_file), Compression::default());
    let mut builder = tar::Builder::new(gz);

    for (relative, absolute) in files {
        let meta = fs::metadata(&absolute).map_err(|error| {
            CliReleaseError::io(format!("读取待打包文件失败：{}", absolute.display()), error)
        })?;
        let mut header = tar::Header::new_gnu();
        header.set_size(meta.len());
        header.set_mode(if relative == executable_rel {
            0o755
        } else {
            0o644
        });
        header.set_mtime(0);
        header.set_uid(0);
        header.set_gid(0);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();

        let mut input = fs::File::open(&absolute).map_err(|error| {
            CliReleaseError::io(format!("读取待打包文件失败：{}", absolute.display()), error)
        })?;
        builder
            .append_data(&mut header, &relative, &mut input)
            .map_err(|error| CliReleaseError::Package(format!("写入发布压缩包失败：{error}")))?;
    }

    let gz = builder
        .into_inner()
        .map_err(|error| CliReleaseError::Package(format!("完成发布压缩包失败：{error}")))?;
    let mut buffered = gz
        .finish()
        .map_err(|error| CliReleaseError::Package(format!("完成 gzip 压缩失败：{error}")))?;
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

/// Package a single Windows x86_64 executable or raw `.zip` into the standardized
/// 3-asset CLI bundle (kept for backward compatibility).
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
    pack_cli_bundle_platforms_with_facts(
        repo_dir,
        facts,
        &[PlatformInput {
            platform: TargetPlatform::WindowsX86_64,
            input_path: input_path.to_path_buf(),
        }],
        out_dir,
    )
}

/// Package one or more target platforms into a unified release bundle directory.
pub fn pack_cli_bundle_platforms(
    repo_dir: &Path,
    manifest_override: Option<&Path>,
    inputs: &[PlatformInput],
    out_dir: &Path,
) -> Result<PackBundleResult> {
    let (_, facts) = manifest::load_manifest_facts(repo_dir, manifest_override)?;
    pack_cli_bundle_platforms_with_facts(repo_dir, &facts, inputs, out_dir)
}

/// Same as [`pack_cli_bundle_platforms`] when `ManifestFacts` have already been loaded.
pub fn pack_cli_bundle_platforms_with_facts(
    repo_dir: &Path,
    facts: &ManifestFacts,
    inputs: &[PlatformInput],
    out_dir: &Path,
) -> Result<PackBundleResult> {
    if inputs.is_empty() {
        return Err(CliReleaseError::Validation(
            "至少需要提供一个平台的输入产物".to_string(),
        ));
    }

    // Deduplicate and order inputs by canonical TargetPlatform order.
    let mut ordered_inputs: BTreeMap<TargetPlatform, &Path> = BTreeMap::new();
    for item in inputs {
        if ordered_inputs
            .insert(item.platform, item.input_path.as_path())
            .is_some()
        {
            return Err(CliReleaseError::Validation(format!(
                "重复指定了目标平台：{}",
                item.platform
            )));
        }
    }

    let version = read_version(repo_dir, &facts.version_source)?;

    let resolved_out_dir = std::path::absolute(out_dir).map_err(|error| {
        CliReleaseError::io(format!("解析输出目录失败：{}", out_dir.display()), error)
    })?;
    fs::create_dir_all(&resolved_out_dir).map_err(|error| {
        CliReleaseError::io(
            format!("创建输出目录失败：{}", resolved_out_dir.display()),
            error,
        )
    })?;

    let mut packed_platforms: Vec<PackedPlatformBundle> = Vec::with_capacity(ordered_inputs.len());
    for (platform, input_path) in ordered_inputs {
        let internal_exe_name = facts.executable_for(platform)?;
        let input_meta = fs::metadata(input_path).map_err(|_| {
            CliReleaseError::Package(format!(
                "目标平台 {platform} 的输入产物不存在：{}",
                input_path.display()
            ))
        })?;
        if !input_meta.is_file() || input_meta.len() == 0 {
            return Err(CliReleaseError::Package(format!(
                "目标平台 {platform} 的输入产物必须是非空文件：{}",
                input_path.display()
            )));
        }

        let temp_dir = tempfile::tempdir()
            .map_err(|error| CliReleaseError::io("创建临时打包目录失败", error))?;
        let source_exe =
            extract_executable_from_input(input_path, internal_exe_name, temp_dir.path())?;

        let stage_dir = temp_dir.path().join("stage");
        fs::create_dir_all(&stage_dir)
            .map_err(|error| CliReleaseError::io("创建压缩包暂存目录失败", error))?;

        let staged_exe = stage_dir.join(internal_exe_name);
        fs::copy(&source_exe, &staged_exe).map_err(|error| {
            CliReleaseError::io(
                format!("复制可执行文件到暂存目录失败：{}", staged_exe.display()),
                error,
            )
        })?;
        if platform.is_linux() {
            set_unix_executable(&staged_exe)?;
        }

        copy_include_files(repo_dir, &facts.include, &stage_dir)?;

        let standalone_name = platform.standalone_executable_name(internal_exe_name);
        let exe_out_path = resolved_out_dir.join(&standalone_name);
        fs::copy(&source_exe, &exe_out_path).map_err(|error| {
            CliReleaseError::io(
                format!("写出独立可执行文件失败：{}", exe_out_path.display()),
                error,
            )
        })?;
        if platform.is_linux() {
            set_unix_executable(&exe_out_path)?;
        }

        let archive_name = platform.archive_name(&facts.id, &version);
        let archive_out_path = resolved_out_dir.join(&archive_name);
        if platform.is_windows() {
            pack_zip_dir(&stage_dir, &archive_out_path)?;
        } else {
            pack_tar_gz_dir(&stage_dir, &archive_out_path, internal_exe_name)?;
        }

        let archive_facts = artifact_facts(&archive_out_path)?;
        let exe_facts = artifact_facts(&exe_out_path)?;
        packed_platforms.push(PackedPlatformBundle {
            platform,
            archive: archive_facts,
            executable: exe_facts,
        });
    }

    let checksums_text = format_checksums_multi(&packed_platforms);
    let checksums_out_path = resolved_out_dir.join(CHECKSUMS_FILE_NAME);
    fs::write(&checksums_out_path, checksums_text.as_bytes()).map_err(|error| {
        CliReleaseError::io(
            format!("写出校验清单失败：{}", checksums_out_path.display()),
            error,
        )
    })?;
    let checksums_facts = artifact_facts(&checksums_out_path)?;

    let primary = packed_platforms[0].clone();
    Ok(PackBundleResult {
        id: facts.id.clone(),
        version,
        bundle_dir: resolved_out_dir,
        archive: primary.archive,
        executable: primary.executable,
        platforms: packed_platforms,
        checksums: checksums_facts,
    })
}

fn copy_include_files(repo_dir: &Path, include: &[String], stage_dir: &Path) -> Result<()> {
    for include_rel in include {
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
    Ok(())
}

/// Format `SHA256SUMS.txt` content for a single platform (archive first, exe second).
pub fn format_checksums(archive: &ArtifactFacts, executable: &ArtifactFacts) -> String {
    format!(
        "{}  {}\n{}  {}\n",
        archive.sha256, archive.file_name, executable.sha256, executable.file_name
    )
}

/// Format `SHA256SUMS.txt` content across one or more platforms in canonical order.
pub fn format_checksums_multi(platforms: &[PackedPlatformBundle]) -> String {
    let mut out = String::new();
    for item in platforms {
        out.push_str(&format_checksums(&item.archive, &item.executable));
    }
    out
}

fn extract_executable_from_input(
    input_path: &Path,
    expected_exe_name: &str,
    temp_root: &Path,
) -> Result<PathBuf> {
    let lower_name = input_path
        .file_name()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    if lower_name.ends_with(".zip") {
        let unpack_dir = temp_root.join("unpacked");
        unpack_zip_safe(input_path, &unpack_dir)?;
        return find_executable_in_dir(&unpack_dir, expected_exe_name);
    }

    if lower_name.ends_with(".tar.gz") || lower_name.ends_with(".tgz") {
        let unpack_dir = temp_root.join("unpacked");
        unpack_tar_gz_safe(input_path, &unpack_dir)?;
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

#[cfg(unix)]
fn set_unix_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)
        .map_err(|error| CliReleaseError::io(format!("读取权限失败：{}", path.display()), error))?
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).map_err(|error| {
        CliReleaseError::io(format!("设置执行权限失败：{}", path.display()), error)
    })
}

#[cfg(not(unix))]
fn set_unix_executable(_path: &Path) -> Result<()> {
    Ok(())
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
                "linuxExecutable": "demo-cli",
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
        assert_eq!(res1.platforms.len(), 1);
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
    fn packs_three_platforms_deterministically() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        create_sample_repo(&repo);

        let built = dir.path().join("built");
        fs::create_dir_all(&built).unwrap();
        let win_bin = built.join("demo-cli.exe");
        let x64_bin = built.join("demo-cli-x64");
        let arm_bin = built.join("demo-cli-arm64");
        fs::write(&win_bin, b"MZ-win").unwrap();
        fs::write(&x64_bin, b"\x7fELF-x86_64").unwrap();
        fs::write(&arm_bin, b"\x7fELF-aarch64").unwrap();

        let inputs = vec![
            PlatformInput {
                platform: TargetPlatform::LinuxAarch64,
                input_path: arm_bin,
            },
            PlatformInput {
                platform: TargetPlatform::WindowsX86_64,
                input_path: win_bin,
            },
            PlatformInput {
                platform: TargetPlatform::LinuxX86_64,
                input_path: x64_bin,
            },
        ];

        let out1 = dir.path().join("out1");
        let out2 = dir.path().join("out2");
        let res1 = pack_cli_bundle_platforms(&repo, None, &inputs, &out1).unwrap();
        let res2 = pack_cli_bundle_platforms(&repo, None, &inputs, &out2).unwrap();

        assert_eq!(res1.platforms.len(), 3);
        assert_eq!(res1.platforms[0].platform, TargetPlatform::WindowsX86_64);
        assert_eq!(res1.platforms[1].platform, TargetPlatform::LinuxX86_64);
        assert_eq!(res1.platforms[2].platform, TargetPlatform::LinuxAarch64);
        assert_eq!(
            res1.platforms[1].archive.file_name,
            "demo-cli-v0.2.3-linux-x86_64.tar.gz"
        );
        assert_eq!(
            res1.platforms[1].executable.file_name,
            "demo-cli-linux-x86_64"
        );
        assert_eq!(
            res1.platforms[2].archive.file_name,
            "demo-cli-v0.2.3-linux-aarch64.tar.gz"
        );
        assert_eq!(
            res1.platforms[2].executable.file_name,
            "demo-cli-linux-aarch64"
        );
        assert_eq!(res1.ordered_asset_paths().len(), 7);
        assert_eq!(res1.checksums.sha256, res2.checksums.sha256);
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
