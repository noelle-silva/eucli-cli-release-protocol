# `eucli-cli-release-protocol`

Eucli CLI 通道专用发布协议工具。它持有 **全部** `eucli-cli` 通道领域规则——`eucli-cli.json` 严格白名单清单、标准三件套封装（独立 `.exe` + `<id>-v<version>-windows-x86_64.zip` + `SHA256SUMS.txt`）、离线校验（含可执行文件版本探测）、标准目录条目模板——并把发布事务委托给通用的 `eucli-release`，把仓库寻址与构建/收尾动作委托给 `eucli-run`。

本工具**不包含任何 GitHub API 调用、令牌或 `gh` 逻辑**。

## 角色分工

| 工具 | 职责 |
| --- | --- |
| `eucli-run` | 与业务无关的仓库注册表与动作调度：登记目录、解析路径、执行构建与收尾动作。 |
| `eucli-release` | 完全无状态的发布事务引擎：把资产上传到指定 GitHub 仓库的 Release、按参数更新指定索引仓库的 JSON 文件、失败回滚、下架删除（本身不维护目标配置）。 |
| `eucli-cli-release-protocol` | CLI 通道领域层：三件套封装、离线校验（含版本探测）、从源码仓库 `git origin` 解析去中心化发布仓库、构造标准目录条目，然后把完整无状态参数传给 `eucli-release` 完成发布事务。 |

各 CLI 仓库只负责编译出可执行程序（或原始压缩包），**不持有发布逻辑与凭据**。去中心化发布模式下，各工具的 GitHub Release 资产默认发布到**工具自身的 GitHub 源码仓库**（由 `git remote get-url origin` 自动解析，也可用 `--release-repo` 覆盖），通道索引仓库（默认 `noelle-silva/eucli-cli-release`）仅负责维护聚合目录 `catalog.json`。

## 纯便携配置（`config.toml`）

配置永远跟随可执行文件，不使用全局配置目录（无 `%APPDATA%`、无 `~/.config`）。

解析优先级：

1. 显式 `--config <PATH>`
2. `<可执行文件所在目录>/config.toml`

```toml
# 通道索引仓库默认值（均可通过命令行全局选项临时覆盖）
index_repo = "noelle-silva/eucli-cli-release"
index_branch = "main"
index_file = "catalog.json"
# 可选；省略时按 PATH 解析（Windows 上依次探测 .exe / .cmd / .bat）
eucli_release_bin = "eucli-release"
eucli_run_bin = "eucli-run"
# 可选；CLI 三件套外部输出根目录。相对路径按 config.toml 所在目录解析，
# 省略时使用 <配置目录>/dist。最终落点为 <cli_out_dir>/<id>/v<version>。
cli_out_dir = "cli-bundles"
```

> **源码树纯只读**：本工具所有子命令（`pack`、`verify`、`publish`、`unpublish`）均不向目标源码目录写入任何文件或目录。三件套产物默认输出到 **`<配置目录>/dist/<id>/v<version>`**（或 `<cli_out_dir>/<id>/v<version>`）。

## 清单格式（`eucli-cli.json`）

清单默认按以下顺序查找，也可通过 `--manifest <PATH>` 显式指定（适合单仓库同时包含 APP 与 CLI 的场景，如 `eucli-code-factory`、`eucli-deep-wiki`、`fast-window`）：

1. 显式 `--manifest <PATH>`（相对 `--repo-dir` 或绝对路径）
2. `<repo_dir>/.eucli-cli-release/eucli-cli.json`
3. `<repo_dir>/eucli-cli.json`

采用严格白名单校验，未知字段一律拒绝：

```json
{
  "id": "eucli-recycle",
  "name": "eucli-recycle",
  "description": "Safe Windows command-line interface to the system Recycle Bin",
  "versionSource": "Cargo.toml",
  "package": {
    "windowsExecutable": "eucli-recycle.exe",
    "linuxExecutable": "eucli-recycle",
    "include": ["README.md", "SPEC.md"]
  },
  "verify": {
    "versionArgs": ["--version"],
    "skipVersionProbe": false
  },
  "build": {
    "action": "package-cli",
    "cleanupAction": "package-cli-cleanup"
  }
}
```

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `id` | 是 | 工具标识，仅允许字母、数字、`_`、`-`。 |
| `name` | 否 | 展示名，省略时回退为 `id`。 |
| `description` | 是 | 工具说明，写入远程目录。 |
| `versionSource` | 是 | 版本来源的相对路径，支持 `.json`（顶层 `version`）与 `.toml`（如 `Cargo.toml` 的 `[package].version`），要求严格 `x.y.z`。 |
| `package.windowsExecutable` | 条件必填 | Windows 单段文件名，必须以 `.exe` 结尾（与 `linuxExecutable` 至少声明其一）。 |
| `package.linuxExecutable` | 条件必填 | Linux 单段文件名，不能以 `.exe` 结尾（用于 `linux-x86_64` 与 `linux-aarch64` 打包）。 |
| `package.include` | 否 | 随可执行程序一起打入压缩包的额外文件相对路径数组（如 `README.md`）。 |
| `verify.versionArgs` | 否 | 版本探测参数，默认 `["--version"]`（例如 Go CLI 可配 `["version"]`）。 |
| `verify.skipVersionProbe` | 否 | 是否跳过运行程序做版本探测，默认 `false`。 |
| `build.action` | 否 | `--build` 时默认调用的 `eucli-run` 动作名，省略时回退 `package-cli`。 |
| `build.cleanupAction` | 否 | `--build` 结束后的默认收尾动作名，省略时回退 `package-cli-cleanup`；设为 `""` 禁用。 |

## 标准多平台产物

`pack` 支持单平台或多平台封装（目标平台：`windows-x86_64`、`linux-x86_64`、`linux-aarch64`），接受原始可执行程序或 `.zip` / `.tar.gz` 压缩包，输出到 `<out_root>/<id>/v<version>/`：

1. **`windows-x86_64`**（与 v0.1 100% 兼容）：
   - `<id>-v<version>-windows-x86_64.zip`：确定性 Deflate 压缩包（含 `<windowsExecutable>` 及 `package.include` 文件，固定时间戳、路径升序）。
   - `<windowsExecutable>`：独立可执行文件（与压缩包内二进制完全一致）。
2. **`linux-x86_64` / `linux-aarch64`**：
   - `<id>-v<version>-<platform>.tar.gz`：确定性 gzip tar 压缩包（内含 `0o755` 权限的 `<linuxExecutable>` 及 `package.include` 文件）。
   - `<linuxExecutable>-<platform>`：独立可执行文件（避免多架构二进制在同一次 Release 中重名）。
3. **统一校验清单**：
   - `SHA256SUMS.txt`：LF 换行、小写十六进制 SHA-256 校验清单（按规范平台顺序依次记录所有压缩包与独立可执行文件）。

## 命令一览

全局选项（对全部子命令生效）：

| 选项 | 含义 |
| --- | --- |
| `--config <PATH>` | 显式配置路径 |
| `--index-repo <OWNER/REPO>` | 覆盖通道索引仓库（默认 `noelle-silva/eucli-cli-release`） |
| `--index-branch <BRANCH>` | 覆盖通道索引分支（默认 `main`） |
| `--index-file <PATH>` | 覆盖通道索引文件相对路径（默认 `catalog.json`） |
| `--eucli-run-registry <PATH>` | 透传给 `eucli-run --registry` |

### `config show [--json]` / `config set`

```text
eucli-cli-release-protocol config show [--json]
eucli-cli-release-protocol config set [--index-repo <OWNER/REPO>] \
    [--index-branch <BRANCH>] [--index-file <PATH>] \
    [--eucli-release-bin <P>] [--eucli-run-bin <P>] [--cli-out-dir <DIR>]
```

### `pack`

```text
# 单平台（默认 windows-x86_64，兼容旧用法；可用 --platform 指定 linux-x86_64 / linux-aarch64）
eucli-cli-release-protocol pack (--repo-dir <DIR> | --repo <ID>) [--manifest <PATH>] \
    [--platform <TARGET>] --input <EXE_OR_ARCHIVE> [--out-dir <DIR>] [--json]

# 多平台一次性封包（生成统一 SHA256SUMS.txt）
eucli-cli-release-protocol pack (--repo-dir <DIR> | --repo <ID>) [--manifest <PATH>] \
    --platform-input windows-x86_64=<WIN_EXE> \
    --platform-input linux-x86_64=<LINUX_X64_BIN> \
    --platform-input linux-aarch64=<LINUX_ARM64_BIN> \
    [--out-dir <DIR>] [--json]
```

### `verify`

```text
eucli-cli-release-protocol verify (--repo-dir <DIR> | --repo <ID>) [--manifest <PATH>] \
    [--bundle-dir <DIR>] [--catalog <LOCAL_CATALOG>] [--skip-version-probe] [--json]
```

按顺序执行 5 项离线检查，首个失败即中止：

1. `bundle-files`：自动发现产物目录中所有已封装的目标平台，确认每个平台压缩包与独立程序成对存在且非空，以及 `SHA256SUMS.txt` 完整。
2. `archive-contents`：安全解包 `.zip` / `.tar.gz`，确认包内可执行文件与独立程序字节一致（`.tar.gz` 额外核验 `+x` 权限位），且所有 `package.include` 文件与源码一致。
3. `checksums`：`SHA256SUMS.txt` 格式正确，条目与所有已封装平台的压缩包及独立程序摘要完全匹配。
4. `executable-version`：对匹配当前宿主机平台的可执行文件执行 `verify.versionArgs`（要求退出码为 0 且输出包含精确版本号）；非本机架构产物自动标记跳过。
5. `catalog-entry`（提供 `--catalog` 时）：核对本地 `catalog.json` 中对应条目的 `version`、`tag` 与全部资产的 `sha256`、`sizeBytes`。

### `publish`

```text
eucli-cli-release-protocol publish (--repo-dir <DIR> | --repo <ID>) [--manifest <PATH>] \
    [--release-repo <OWNER/REPO>] [--bundle-dir <DIR>] \
    [--build [--build-action <ACTION>] [--cleanup-action <ACTION>] [--out-dir <DIR>]] \
    [--skip-version-probe] [--force] [--dry-run] [--json]
```

先本地封装与离线校验，全部通过后解析发布仓库（默认从源码目录执行 `git remote get-url origin` 自动识别 GitHub `owner/repo`，或由 `--release-repo` 显式覆盖），组装统一目录条目模板并调用无状态 `eucli-release publish`：将全部资产上传至工具自身仓库的 GitHub Release（标签模板 `{id}-v{version}`），并按 `aggregate-array` 模式更新通道索引仓库（默认 `noelle-silva/eucli-cli-release` 的 `main` 分支 `catalog.json`）。

#### 主分支发布 vs CF 分支工作树发布

这两种发布路径的边界明确分开，不要混用：

- **主分支一键发布（`--repo <ID> --build`）**：`eucli-run` 注册表里登记的通常是主仓库目录，执行 `publish --repo <ID> --build` 会在该已登记目录里触发构建动作并完成封装、校验与发布。
- **CF 分支工作树发布（`--repo-dir <分支工作树>`，不加 `--build`）**：如果你在 `eucli-cf` 开发空间里开了独立分支（例如 `...\worktrees\<任务>\<主题>`），想直接从该分支发布而不碰主分支，请按以下三步执行：

```text
# 1. 在 CF 分支工作树内自行编译出可执行程序（或原始压缩包）
# 2. 用 --repo-dir 指向分支工作树封装标准三件套（对分支源码只读）
eucli-cli-release-protocol pack --repo-dir <分支工作树路径> --input <编译出的可执行程序>

# 3. 用 --repo-dir 指向同一分支工作树完成校验与发布（不要加 --build）
eucli-cli-release-protocol verify --repo-dir <分支工作树路径>
eucli-cli-release-protocol publish --repo-dir <分支工作树路径> --dry-run
eucli-cli-release-protocol publish --repo-dir <分支工作树路径>
```

> 为什么禁止 `--repo-dir <分支工作树> --build`？因为 `--build` 底层会调 `eucli-run run <ID> <build-action>`，执行目录来自 `eucli-run` 登记的主仓库，而不是 `--repo-dir`；为防止“清单读的是分支、编出来的却是主分支代码”，代码层面已直接拦截该组合。
>
> **关于收尾钩子（`--cleanup-action`）**：本工具自身不会调用 `eucli-cf` 创建临时分支；当前大多数仓库的构建动作也仍在主仓库目录直接执行。`--cleanup-action` 仅作为预留钩子，供在构建动作内部自行开临时 CF 分支的仓库在发布结束后清理；未声明该动作的仓库会自动静默跳过。

常用示例：

```text
# 分步发布（既可用于主分支，也可用 --repo-dir 指向 CF 分支工作树）
eucli-cli-release-protocol pack --repo eucli-recycle --input target\release\eucli-recycle.exe
eucli-cli-release-protocol verify --repo eucli-recycle
eucli-cli-release-protocol publish --repo eucli-recycle --dry-run
eucli-cli-release-protocol publish --repo eucli-recycle

# 主分支一键构建 + 封装 + 校验 + 上传 + 可选收尾
eucli-cli-release-protocol publish --repo eucli-code-factory --build --dry-run
eucli-cli-release-protocol publish --repo eucli-code-factory --build
```

### `unpublish`

```text
eucli-cli-release-protocol unpublish (--id <ID> | --repo-dir <DIR> | --repo <ID>) \
    [--manifest <PATH>] [--dry-run] [--json]
```

## 构建与验证

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```
