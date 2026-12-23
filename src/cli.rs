//! Command-line entry point: argument parsing, subcommand dispatch and output.
//!
//! All domain rules live in sibling modules; repository lookup and build/cleanup
//! execution are delegated to `eucli-run`, and remote GitHub Release + catalog
//! transactions are delegated to `eucli-release`.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use clap::{ArgGroup, Args, Parser, Subcommand};
use serde_json::Value;

use crate::catalog;
use crate::common::{self, is_safe_id, TargetPlatform};
use crate::config::{self, CliConfig};
use crate::error::{CliReleaseError, Result};
use crate::manifest::{self, ManifestFacts, DEFAULT_BUILD_ACTION, DEFAULT_CLEANUP_ACTION};
use crate::packager::{self, PlatformInput};
use crate::runner::{
    self, CliEucliReleaseClient, CliEucliRunClient, EucliReleaseClient, EucliRunClient,
    ReleasePublishRequest, ReleaseUnpublishRequest,
};
use crate::verify::{self, VerifyOptions};

/// Parse `args` and run the requested subcommand, returning the process exit code.
pub fn run_from_args<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) => {
            let exit_code = error.exit_code();
            let _ = error.print();
            return exit_code;
        }
    };
    match dispatch(cli) {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("错误：{error}");
            1
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "eucli-cli-release-protocol",
    version,
    about = "Eucli CLI 通道发布协议工具：统一多平台产物封装、离线校验（含本机版本自检）与发布事务编排"
)]
struct Cli {
    #[command(flatten)]
    global: GlobalArgs,
    #[command(subcommand)]
    command: Command,
}

/// Options shared by every subcommand.
#[derive(Debug, Args)]
struct GlobalArgs {
    /// 显式指定便携配置路径（默认取可执行文件同目录的 config.toml）
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    /// 覆盖通道索引仓库（owner/repo，默认 noelle-silva/eucli-cli-release；在 config set 中用于写入配置）
    #[arg(long = "index-repo", global = true, value_name = "OWNER/REPO")]
    index_repo: Option<String>,
    /// 覆盖通道索引分支（默认 main；在 config set 中用于写入配置）
    #[arg(long = "index-branch", global = true, value_name = "BRANCH")]
    index_branch: Option<String>,
    /// 覆盖通道索引文件相对路径（默认 catalog.json；在 config set 中用于写入配置）
    #[arg(long = "index-file", global = true, value_name = "PATH")]
    index_file: Option<String>,
    /// 透传给 eucli-run 的 --registry 路径
    #[arg(long = "eucli-run-registry", global = true, value_name = "PATH")]
    eucli_run_registry: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// 查看或修改便携配置
    #[command(subcommand)]
    Config(ConfigAction),
    /// 把原始可执行程序或压缩包封装成标准单平台/多平台发布包（各平台压缩包 + 独立可执行程序 + 统一 SHA256SUMS.txt）
    Pack(PackArgs),
    /// 离线校验标准 CLI 发布包（含本机平台版本探测）
    Verify(VerifyArgs),
    /// 校验并发布标准 CLI 发布包（先离线校验，再委托 eucli-release）
    #[command(after_help = "\
发布模式说明：
  1. 主分支一键发布（经 eucli-run 登记目录构建）：
     eucli-cli-release-protocol publish --repo <ID> --build
  2. CF 分支工作树发布（不碰主分支，禁止加 --build）：
     先在分支工作树内自行编译出可执行程序，再依次执行：
       eucli-cli-release-protocol pack --repo-dir <分支工作树> --input <可执行程序>
       eucli-cli-release-protocol publish --repo-dir <分支工作树>

注意：--build 只能配合 --repo <ID> 使用，禁止与 --repo-dir 混用，防止读分支清单却编主分支代码。")]
    Publish(PublishArgs),
    /// 从 CLI 目录中下架工具
    Unpublish(UnpublishArgs),
}

#[derive(Debug, Subcommand)]
enum ConfigAction {
    /// 显示当前生效的配置
    Show(ConfigShowArgs),
    /// 修改配置项并写回配置文件
    Set(ConfigSetArgs),
}

#[derive(Debug, Args)]
struct ConfigShowArgs {
    /// 以 JSON 输出
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct ConfigSetArgs {
    /// 设置 eucli-release 可执行文件（传空字符串清除）
    #[arg(long = "eucli-release-bin", value_name = "PATH")]
    eucli_release_bin: Option<String>,
    /// 设置 eucli-run 可执行文件（传空字符串清除）
    #[arg(long = "eucli-run-bin", value_name = "PATH")]
    eucli_run_bin: Option<String>,
    /// 设置 CLI 发布产物外部输出根目录（传空字符串清除）
    #[arg(long = "cli-out-dir", value_name = "DIR")]
    cli_out_dir: Option<String>,
}

/// Repository addressing shared by pack / verify / publish.
#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("repo_source")
        .required(true)
        .args(["repo_dir", "repo"])
))]
struct RepoSourceArgs {
    /// 项目源码根目录（支持直接指向 CF 分支工作树；与 publish --build 互斥）
    #[arg(long = "repo-dir", value_name = "DIR")]
    repo_dir: Option<PathBuf>,
    /// 在 eucli-run 中登记的仓库 id（默认指向主仓库目录）
    #[arg(long, value_name = "ID")]
    repo: Option<String>,
    /// 显式指定 eucli-cli.json 路径（适合单仓库多产物，相对 repo-dir 或绝对路径）
    #[arg(long, value_name = "PATH")]
    manifest: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct PackArgs {
    #[command(flatten)]
    source: RepoSourceArgs,
    /// 单平台输入：编译产出的可执行程序或原始压缩包（.zip / .tar.gz），默认按 windows-x86_64 封装，可配合 --platform 指定平台
    #[arg(
        long,
        value_name = "EXE_OR_ARCHIVE",
        conflicts_with = "platform_inputs"
    )]
    input: Option<PathBuf>,
    /// 配合 --input 使用的目标平台（windows-x86_64 / linux-x86_64 / linux-aarch64；默认 windows-x86_64）
    #[arg(long, value_name = "TARGET", requires = "input")]
    platform: Option<String>,
    /// 多平台输入（可重复）：格式为 <TARGET>=<PATH>，如 windows-x86_64=dist/app.exe、linux-x86_64=dist/app-x64、linux-aarch64=dist/app-arm64
    #[arg(
        long = "platform-input",
        value_name = "TARGET=PATH",
        conflicts_with = "input"
    )]
    platform_inputs: Vec<String>,
    /// 输出目录（默认 <cli_out_dir>/<id>/v<version> 或 <配置目录>/dist/<id>/v<version>）
    #[arg(long = "out-dir", value_name = "DIR")]
    out_dir: Option<PathBuf>,
    /// 以 JSON 输出
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct VerifyArgs {
    #[command(flatten)]
    source: RepoSourceArgs,
    /// 待校验的标准三件套目录（默认取外部输出目录 <out_root>/<id>/v<version>）
    #[arg(long = "bundle-dir", value_name = "DIR")]
    bundle_dir: Option<PathBuf>,
    /// 本地 CLI 目录 JSON，用于比对条目与资产摘要
    #[arg(long, value_name = "LOCAL_CATALOG")]
    catalog: Option<PathBuf>,
    /// 跳过运行可执行文件探测版本号
    #[arg(long = "skip-version-probe")]
    skip_version_probe: bool,
    /// 以 JSON 输出
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct PublishArgs {
    #[command(flatten)]
    source: RepoSourceArgs,
    /// 覆盖上传 GitHub Release 的目标仓库（owner/repo 或 GitHub 地址；省略时自动从源码仓库 git origin 解析）
    #[arg(long = "release-repo", value_name = "OWNER/REPO")]
    release_repo: Option<String>,
    /// 待发布的标准三件套目录（默认取外部输出目录 <out_root>/<id>/v<version>）
    #[arg(long = "bundle-dir", value_name = "DIR")]
    bundle_dir: Option<PathBuf>,
    /// 发布前先调用 eucli-run 在已登记目录执行构建动作并封装标准三件套（仅配合 --repo 使用，与 --bundle-dir / --repo-dir 互斥）
    #[arg(long, conflicts_with = "bundle_dir")]
    build: bool,
    /// 配合 --build 指定三件套输出目录（与 --bundle-dir 互斥）
    #[arg(long = "out-dir", value_name = "DIR", conflicts_with = "bundle_dir")]
    out_dir: Option<PathBuf>,
    /// 配合 --build 使用的 eucli-run 动作名（默认取清单 build.action，否则 package-cli）
    #[arg(
        long = "build-action",
        value_name = "ACTION",
        conflicts_with = "bundle_dir"
    )]
    build_action: Option<String>,
    /// 配合 --build 在发布结束后调用的 eucli-run 收尾钩子（默认取清单 build.cleanupAction，否则 package-cli-cleanup；本工具不自行开 CF 分支，未声明则跳过，传空串禁用）
    #[arg(
        long = "cleanup-action",
        value_name = "ACTION",
        conflicts_with = "bundle_dir"
    )]
    cleanup_action: Option<String>,
    /// 跳过运行可执行文件探测版本号
    #[arg(long = "skip-version-probe")]
    skip_version_probe: bool,
    /// 覆盖已存在的发布资产
    #[arg(long)]
    force: bool,
    /// 只预演，不写远程
    #[arg(long = "dry-run")]
    dry_run: bool,
    /// 以 JSON 输出
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("unpublish_target")
        .required(true)
        .args(["id", "repo_dir", "repo"])
))]
struct UnpublishArgs {
    /// 直接指定 CLI id
    #[arg(long, value_name = "ID")]
    id: Option<String>,
    /// 项目源码根目录
    #[arg(long = "repo-dir", value_name = "DIR")]
    repo_dir: Option<PathBuf>,
    /// 在 eucli-run 中登记的仓库 id
    #[arg(long, value_name = "ID")]
    repo: Option<String>,
    /// 配合 --repo-dir / --repo 显式指定 eucli-cli.json 路径
    #[arg(long, value_name = "PATH")]
    manifest: Option<PathBuf>,
    /// 只预演，不写远程
    #[arg(long = "dry-run")]
    dry_run: bool,
    /// 以 JSON 输出
    #[arg(long)]
    json: bool,
}

struct Session {
    config_path: PathBuf,
    config: CliConfig,
    index_repo: String,
    index_branch: String,
    index_file: String,
    eucli_run_registry: Option<PathBuf>,
}

impl Session {
    fn load(global: &GlobalArgs) -> Result<Self> {
        let config_path = config::resolve_config_path(global.config.as_deref())?;
        let config = config::load_config(&config_path)?;
        let raw_index_repo = global.index_repo.as_deref().unwrap_or(&config.index_repo);
        let raw_index_branch = global
            .index_branch
            .as_deref()
            .unwrap_or(&config.index_branch);
        let raw_index_file = global.index_file.as_deref().unwrap_or(&config.index_file);
        let (index_repo, index_branch, index_file) =
            config::validate_index_settings(raw_index_repo, raw_index_branch, raw_index_file)?;
        Ok(Self {
            config_path,
            config,
            index_repo,
            index_branch,
            index_file,
            eucli_run_registry: global.eucli_run_registry.clone(),
        })
    }

    fn run_client(&self) -> CliEucliRunClient {
        CliEucliRunClient::new(self.config.eucli_run_bin.clone().unwrap_or_default())
    }

    fn release_client(&self) -> CliEucliReleaseClient {
        CliEucliReleaseClient::new()
    }

    fn release_bin(&self) -> String {
        self.config.eucli_release_bin.clone().unwrap_or_default()
    }

    fn default_bundle_out_dir(&self, cli_id: &str, version: &str) -> Result<PathBuf> {
        config::resolve_bundle_out_dir(&self.config_path, &self.config, cli_id, version)
    }

    fn resolve_repo_dir(&self, repo_dir: Option<&Path>, repo_id: Option<&str>) -> Result<PathBuf> {
        if let Some(dir) = repo_dir {
            return Ok(dir.to_path_buf());
        }
        match repo_id {
            Some(id) => self
                .run_client()
                .resolve_repo_dir(id, self.eucli_run_registry.as_deref()),
            None => Err(CliReleaseError::Validation(
                "必须提供 --repo-dir 或 --repo".to_string(),
            )),
        }
    }
}

fn dispatch(cli: Cli) -> Result<i32> {
    let session = Session::load(&cli.global)?;
    match cli.command {
        Command::Config(action) => run_config(&session, &cli.global, action),
        Command::Pack(args) => run_pack(&session, &args),
        Command::Verify(args) => run_verify(&session, &args),
        Command::Publish(args) => run_publish(&session, &args),
        Command::Unpublish(args) => run_unpublish(&session, &args),
    }
}

fn run_config(session: &Session, global: &GlobalArgs, action: ConfigAction) -> Result<i32> {
    match action {
        ConfigAction::Show(args) => {
            if args.json {
                print_json(&serde_json::json!({
                    "configPath": session.config_path.to_string_lossy(),
                    "config": &session.config,
                }))?;
            } else {
                let mut out = String::new();
                let _ = writeln!(out, "配置文件：{}", session.config_path.display());
                let _ = writeln!(out, "index_repo：{}", session.config.index_repo);
                let _ = writeln!(out, "index_branch：{}", session.config.index_branch);
                let _ = writeln!(out, "index_file：{}", session.config.index_file);
                let _ = writeln!(
                    out,
                    "eucli_release_bin：{}",
                    or_unset(session.config.eucli_release_bin.as_deref())
                );
                let _ = writeln!(
                    out,
                    "eucli_run_bin：{}",
                    or_unset(session.config.eucli_run_bin.as_deref())
                );
                let _ = writeln!(
                    out,
                    "cli_out_dir：{}",
                    or_unset(session.config.cli_out_dir.as_deref())
                );
                print_text(out.trim_end())?;
            }
            Ok(0)
        }
        ConfigAction::Set(args) => {
            let mut config = session.config.clone();
            if global.index_repo.is_some() {
                config.index_repo = session.index_repo.clone();
            }
            if global.index_branch.is_some() {
                config.index_branch = session.index_branch.clone();
            }
            if global.index_file.is_some() {
                config.index_file = session.index_file.clone();
            }
            if let Some(value) = &args.eucli_release_bin {
                config.eucli_release_bin = optional_trimmed(value);
            }
            if let Some(value) = &args.eucli_run_bin {
                config.eucli_run_bin = optional_trimmed(value);
            }
            if let Some(value) = &args.cli_out_dir {
                config.cli_out_dir = optional_trimmed(value);
            }
            config::save_config(&session.config_path, &config)?;
            print_text(&format!("已写入配置：{}", session.config_path.display()))?;
            Ok(0)
        }
    }
}

fn parse_pack_inputs(args: &PackArgs) -> Result<Vec<PlatformInput>> {
    if !args.platform_inputs.is_empty() {
        let mut parsed = Vec::with_capacity(args.platform_inputs.len());
        for raw in &args.platform_inputs {
            let (target_str, path_str) = raw.split_once('=').ok_or_else(|| {
                CliReleaseError::Validation(format!(
                    "--platform-input 格式无效（期望 <TARGET>=<PATH>）：{raw}"
                ))
            })?;
            let platform = TargetPlatform::from_str(target_str)?;
            let trimmed_path = path_str.trim();
            if trimmed_path.is_empty() {
                return Err(CliReleaseError::Validation(format!(
                    "--platform-input 缺少文件路径：{raw}"
                )));
            }
            parsed.push(PlatformInput {
                platform,
                input_path: PathBuf::from(trimmed_path),
            });
        }
        return Ok(parsed);
    }

    let input_path = args.input.clone().ok_or_else(|| {
        CliReleaseError::Validation("必须提供 --input 或至少一个 --platform-input".to_string())
    })?;
    let platform = match args.platform.as_deref() {
        Some(raw) => TargetPlatform::from_str(raw)?,
        None => TargetPlatform::WindowsX86_64,
    };
    Ok(vec![PlatformInput {
        platform,
        input_path,
    }])
}

fn run_pack(session: &Session, args: &PackArgs) -> Result<i32> {
    let inputs = parse_pack_inputs(args)?;
    let repo_dir =
        session.resolve_repo_dir(args.source.repo_dir.as_deref(), args.source.repo.as_deref())?;
    let (_, facts) = manifest::load_manifest_facts(&repo_dir, args.source.manifest.as_deref())?;
    let version = common::read_version(&repo_dir, &facts.version_source)?;
    let out_dir = match &args.out_dir {
        Some(dir) => dir.clone(),
        None => session.default_bundle_out_dir(&facts.id, &version)?,
    };
    let result =
        packager::pack_cli_bundle_platforms_with_facts(&repo_dir, &facts, &inputs, &out_dir)?;
    if args.json {
        print_json(&result)?;
    } else {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "已生成 CLI 发布包（{} 个平台）：{} v{}",
            result.platforms.len(),
            result.id,
            result.version
        );
        let _ = writeln!(out, "目录：{}", result.bundle_dir.display());
        for item in &result.platforms {
            let _ = writeln!(out, "[{}]", item.platform);
            let _ = writeln!(
                out,
                "  压缩包：{}（{} 字节，sha256: {}）",
                item.archive.file_name, item.archive.size_bytes, item.archive.sha256
            );
            let _ = writeln!(
                out,
                "  程序：{}（{} 字节，sha256: {}）",
                item.executable.file_name, item.executable.size_bytes, item.executable.sha256
            );
        }
        let _ = writeln!(
            out,
            "校验清单：{}（{} 字节，sha256: {}）",
            result.checksums.file_name, result.checksums.size_bytes, result.checksums.sha256
        );
        print_text(out.trim_end())?;
    }
    Ok(0)
}

fn run_verify(session: &Session, args: &VerifyArgs) -> Result<i32> {
    let repo_dir =
        session.resolve_repo_dir(args.source.repo_dir.as_deref(), args.source.repo.as_deref())?;
    let (_, facts) = manifest::load_manifest_facts(&repo_dir, args.source.manifest.as_deref())?;
    let version = common::read_version(&repo_dir, &facts.version_source)?;
    let bundle_dir = match &args.bundle_dir {
        Some(dir) => dir.clone(),
        None => session.default_bundle_out_dir(&facts.id, &version)?,
    };
    let result = verify::verify_cli_bundle_with_facts(
        &repo_dir,
        &facts,
        &bundle_dir,
        &VerifyOptions {
            skip_version_probe: args.skip_version_probe,
            catalog_path: args.catalog.clone(),
        },
    )?;

    if args.json {
        print_json(&result)?;
    } else {
        let mut out = String::new();
        let _ = writeln!(out, "校验通过：{} v{}", result.id, result.version);
        let _ = writeln!(out, "产物目录：{}", result.bundle_dir.display());
        for check in &result.checks {
            match &check.detail {
                Some(detail) => {
                    let _ = writeln!(out, "  [通过] {}（{detail}）", check.name);
                }
                None => {
                    let _ = writeln!(out, "  [通过] {}", check.name);
                }
            }
        }
        if let Some(cat) = &result.catalog {
            let _ = writeln!(
                out,
                "目录条目：{} v{}（tag={}，{} 个资产）",
                cat.id, cat.version, cat.tag, cat.asset_count
            );
        }
        print_text(out.trim_end())?;
    }
    Ok(0)
}

fn run_publish(session: &Session, args: &PublishArgs) -> Result<i32> {
    let repo_dir =
        session.resolve_repo_dir(args.source.repo_dir.as_deref(), args.source.repo.as_deref())?;
    let (_, facts) = manifest::load_manifest_facts(&repo_dir, args.source.manifest.as_deref())?;
    let version = common::read_version(&repo_dir, &facts.version_source)?;

    if !args.build {
        let bundle_dir = match &args.bundle_dir {
            Some(dir) => dir.clone(),
            None => session.default_bundle_out_dir(&facts.id, &version)?,
        };
        return publish_cli_bundle(session, args, &repo_dir, &facts, &bundle_dir);
    }

    if args.source.repo_dir.is_some() {
        return Err(CliReleaseError::Validation(
            "--build 不能与 --repo-dir 混用：--build 会通过 eucli-run 在已登记的主仓库目录执行构建，不会编译 --repo-dir 指定的分支目录。若要在 CF 分支工作树发布，请先在该分支目录自行编译出可执行程序，再依次执行 pack --repo-dir <DIR> --input <EXE> 与 publish --repo-dir <DIR>（不要加 --build）；若要发布已登记的主分支，请改用 --repo <ID> --build".to_string(),
        ));
    }

    let build_action = resolve_build_action(args.build_action.as_deref(), &facts)?;
    let cleanup_action = resolve_cleanup_action(args.cleanup_action.as_deref(), &facts);

    let repo_id = args.source.repo.as_deref().ok_or_else(|| {
        CliReleaseError::Validation("--build 必须配合 --repo <ID> 使用".to_string())
    })?;
    let receipt = session.run_client().run_action_json(
        repo_id,
        &build_action,
        session.eucli_run_registry.as_deref(),
    )?;
    let cleanup_branch = runner::extract_optional_artifact_field(&receipt, "branch");

    let main_result = (|| -> Result<i32> {
        let raw_input = runner::extract_artifact_path(&receipt, &repo_dir)?;
        let out_dir = match &args.out_dir {
            Some(dir) => dir.clone(),
            None => session.default_bundle_out_dir(&facts.id, &version)?,
        };
        let packed = packager::pack_cli_bundle_with_facts(&repo_dir, &facts, &raw_input, &out_dir)?;
        publish_cli_bundle(session, args, &repo_dir, &facts, &packed.bundle_dir)
    })();

    match main_result {
        Ok(code) => {
            run_publish_cleanup(session, repo_id, &cleanup_action, cleanup_branch.as_deref())?;
            Ok(code)
        }
        Err(main_err) => {
            if let Err(cleanup_err) =
                run_publish_cleanup(session, repo_id, &cleanup_action, cleanup_branch.as_deref())
            {
                eprintln!("警告：发布失败后的收尾动作执行失败：{cleanup_err}");
            }
            Err(main_err)
        }
    }
}

fn resolve_build_action(cli_override: Option<&str>, facts: &ManifestFacts) -> Result<String> {
    let raw = cli_override
        .or(facts.build_action.as_deref())
        .unwrap_or(DEFAULT_BUILD_ACTION);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliReleaseError::Validation(
            "--build-action 不能为空".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

fn resolve_cleanup_action(cli_override: Option<&str>, facts: &ManifestFacts) -> String {
    cli_override
        .or(facts.cleanup_action.as_deref())
        .unwrap_or(DEFAULT_CLEANUP_ACTION)
        .trim()
        .to_string()
}

fn publish_cli_bundle(
    session: &Session,
    args: &PublishArgs,
    repo_dir: &Path,
    facts: &ManifestFacts,
    bundle_dir: &Path,
) -> Result<i32> {
    let verified = verify::verify_cli_bundle_with_facts(
        repo_dir,
        facts,
        bundle_dir,
        &VerifyOptions {
            skip_version_probe: args.skip_version_probe,
            catalog_path: None,
        },
    )?;

    let release_repo = match args.release_repo.as_deref() {
        Some(raw) => common::parse_github_owner_repo(raw)?,
        None => common::resolve_git_origin_repo(repo_dir)?,
    };

    let entry = catalog::build_cli_catalog_entry(facts);
    let entry_file = write_entry_temp_file(&entry)?;

    let request = ReleasePublishRequest {
        release_bin: session.release_bin(),
        release_repo: release_repo.clone(),
        index_repo: session.index_repo.clone(),
        index_branch: session.index_branch.clone(),
        index_file: session.index_file.clone(),
        id: facts.id.clone(),
        version: verified.version.clone(),
        name: format!("{} v{}", facts.name, verified.version),
        description: facts.description.clone(),
        assets: verified.ordered_asset_paths(),
        entry_json_path: entry_file.path().to_path_buf(),
        force: args.force,
        dry_run: args.dry_run,
    };

    let response = session.release_client().publish(&request)?;
    drop(entry_file);

    if args.json {
        print_json(&response)?;
    } else {
        let mut out = String::new();
        let verb = if args.dry_run {
            "发布预演完成"
        } else {
            "发布完成"
        };
        let _ = writeln!(
            out,
            "{verb}：{} v{} → {}（索引：{}:{}@{}）",
            facts.id,
            verified.version,
            release_repo,
            session.index_repo,
            session.index_file,
            session.index_branch
        );
        let _ = writeln!(out, "产物目录：{}", verified.bundle_dir.display());
        for item in &verified.platforms {
            let _ = writeln!(out, "[{}]", item.platform);
            let _ = writeln!(
                out,
                "  压缩包：{}（sha256: {}）",
                item.archive.file_name, item.archive.sha256
            );
            let _ = writeln!(
                out,
                "  程序：{}（sha256: {}）",
                item.executable.file_name, item.executable.sha256
            );
        }
        let _ = writeln!(
            out,
            "校验清单：{}（sha256: {}）",
            verified.checksums.file_name, verified.checksums.sha256
        );
        print_text(out.trim_end())?;
    }
    Ok(0)
}

fn run_publish_cleanup(
    session: &Session,
    repo_id: &str,
    cleanup_action: &str,
    cleanup_branch: Option<&str>,
) -> Result<()> {
    if cleanup_action.is_empty() {
        return Ok(());
    }
    let actions = session
        .run_client()
        .list_actions_json(repo_id, session.eucli_run_registry.as_deref())?;
    if !runner::has_action(&actions, cleanup_action) {
        return Ok(());
    }
    let extra_args: Vec<String> = cleanup_branch.map(str::to_string).into_iter().collect();
    session.run_client().run_action_json_with_args(
        repo_id,
        cleanup_action,
        &extra_args,
        session.eucli_run_registry.as_deref(),
    )?;
    Ok(())
}

fn run_unpublish(session: &Session, args: &UnpublishArgs) -> Result<i32> {
    let cli_id = resolve_unpublish_id(session, args)?;
    let request = ReleaseUnpublishRequest {
        release_bin: session.release_bin(),
        index_repo: session.index_repo.clone(),
        index_branch: session.index_branch.clone(),
        index_file: session.index_file.clone(),
        id: cli_id.clone(),
        dry_run: args.dry_run,
    };
    let response = session.release_client().unpublish(&request)?;
    if args.json {
        print_json(&response)?;
    } else {
        let verb = if args.dry_run {
            "下架预演完成"
        } else {
            "下架完成"
        };
        print_text(&format!(
            "{verb}：{cli_id} ← {}（{}@{}）",
            session.index_repo, session.index_file, session.index_branch
        ))?;
    }
    Ok(0)
}

fn resolve_unpublish_id(session: &Session, args: &UnpublishArgs) -> Result<String> {
    if let Some(id) = &args.id {
        let trimmed = id.trim();
        if !is_safe_id(trimmed) {
            return Err(CliReleaseError::Validation(format!(
                "--id 不合法（只允许字母、数字、_ 和 -）：{id}"
            )));
        }
        return Ok(trimmed.to_string());
    }
    let repo_dir = session.resolve_repo_dir(args.repo_dir.as_deref(), args.repo.as_deref())?;
    let (_, facts) = manifest::load_manifest_facts(&repo_dir, args.manifest.as_deref())?;
    Ok(facts.id)
}

fn write_entry_temp_file(entry: &Value) -> Result<tempfile::NamedTempFile> {
    let mut file = tempfile::Builder::new()
        .prefix("eucli-cli-entry-")
        .suffix(".json")
        .tempfile()
        .map_err(|error| CliReleaseError::io("创建临时目录条目文件失败", error))?;
    let payload = serde_json::to_vec_pretty(entry)
        .map_err(|error| CliReleaseError::Catalog(format!("序列化目录条目失败：{error}")))?;
    file.write_all(&payload)
        .map_err(|error| CliReleaseError::io("写入临时目录条目文件失败", error))?;
    file.flush()
        .map_err(|error| CliReleaseError::io("刷新临时目录条目文件失败", error))?;
    Ok(file)
}

fn optional_trimmed(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn or_unset(value: Option<&str>) -> &str {
    value.unwrap_or("（未设置）")
}

fn print_json<T: serde::Serialize>(value: &T) -> Result<()> {
    let rendered = serde_json::to_string_pretty(value)
        .map_err(|error| CliReleaseError::Validation(format!("序列化 JSON 输出失败：{error}")))?;
    print_text(&rendered)
}

fn print_text(text: &str) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{text}").map_err(|error| CliReleaseError::io("写入标准输出失败", error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn clap_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_index_overrides_on_config_set_and_publish() {
        let cli = Cli::try_parse_from([
            "eucli-cli-release-protocol",
            "config",
            "set",
            "--index-repo",
            "acme/index",
            "--index-branch",
            "dev",
            "--index-file",
            "cli/catalog.json",
            "--cli-out-dir",
            "bundles",
        ])
        .unwrap();
        assert_eq!(cli.global.index_repo.as_deref(), Some("acme/index"));
        assert_eq!(cli.global.index_branch.as_deref(), Some("dev"));
        assert_eq!(cli.global.index_file.as_deref(), Some("cli/catalog.json"));

        let cli = Cli::try_parse_from([
            "eucli-cli-release-protocol",
            "--index-repo",
            "acme/index",
            "publish",
            "--repo-dir",
            "demo",
            "--release-repo",
            "acme/tool",
            "--dry-run",
        ])
        .unwrap();
        assert_eq!(cli.global.index_repo.as_deref(), Some("acme/index"));
        match cli.command {
            Command::Publish(args) => {
                assert_eq!(args.release_repo.as_deref(), Some("acme/tool"));
                assert!(args.dry_run);
            }
            other => panic!("expected Publish, got {other:?}"),
        }
    }

    #[test]
    fn rejects_removed_target_and_eucli_release_config_flags() {
        assert!(Cli::try_parse_from([
            "eucli-cli-release-protocol",
            "--target",
            "eucli-cli",
            "config",
            "show",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "eucli-cli-release-protocol",
            "--eucli-release-config",
            "release.toml",
            "config",
            "show",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "eucli-cli-release-protocol",
            "config",
            "set",
            "--default-target",
            "eucli-cli",
        ])
        .is_err());
    }
}
