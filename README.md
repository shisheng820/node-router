# Node Router

Windows 上完全自包含的 Node.js 版本管理器与极速命令转发器。不依赖 vfox、nvm、fnm 或 mise，无需在 PowerShell profile 中加载激活脚本，PowerShell、CMD 以及任意通过 `PATH` 调用 Node 的工具都能按目录自动切换版本。

## 特性

- **零外部管理器依赖**：自带官方分发下载、纯 Rust SHA-256 校验与同卷原子解压，直接管理多版本 Node.js。
- **单跳极速转发**：纯同步轻量原生二进制（无异步运行时/重型依赖），通过 NTFS 硬链接提供 `node`、`npm`、`npx`、`corepack`、`pnpm`、`pnpx`、`yarn`、`yarnpkg`、`nodeenv` 入口；并拦截父进程 `Ctrl+C` 信号，保证 REPL 与 dev server 优雅退出。
- **严格版本解析**：支持完整版本号、npm 风格范围（如 `22`、`^22.20`、`~22.22`、`>=22 <23`、`20.x || 22.x`、`22.20.0 - 22.23.0`）、`lts/*`、`lts/jod`、`lts/-1`、`node`；拒绝非法范围与空交集。
- **Windows 友好**：`.node-version` / `.nvmrc` 兼容 UTF-8 / UTF-16LE / UTF-16BE BOM（包含 PowerShell 5.1 重定向生成的文件）以及 `#` 注释。
- **Corepack 原生路由**：优先调用所选 SDK 自带 Corepack，Node 25+ 自动回退 `<root>\corepack\dist` 或 `NODE_ROUTE_COREPACK_DIST`。

## 安装

### 方式一：PowerShell 一键安装（推荐）

自动下载对应架构（x64 / ARM64）的 GitHub Release、校验 `SHA256SUMS.txt`、通过 `node-router setup` 创建硬链接 shim，并将 `%LOCALAPPDATA%\NodeRouter\bin` 置顶到用户 `PATH`：

```powershell
irm https://raw.githubusercontent.com/shisheng820/node-router/main/scripts/install.ps1 | iex
```

如需指定版本或自定义目录，可下载 [scripts/install.ps1](scripts/install.ps1) 后传入 `-Version`、`-BinDir`、`-NoPath`、`-Force`。

### 方式二：Scoop

本仓库内置 [bucket/node-router.json](bucket/node-router.json)，可直接作为 Scoop bucket 安装。安装时通过 `post_install` 调用 `node-router setup` 并使用 `env_add_path` 暴露真实硬链接目录，**不经由 Scoop 二次 shim，保持单跳转发**：

```powershell
scoop bucket add node-router https://github.com/shisheng820/node-router
scoop install node-router/node-router
```

### 方式三：从源码构建

在 Windows 上使用 Rust 1.89 或更新版本：

```powershell
cargo build --release
.\target\release\node-router.exe setup "$env:LOCALAPPDATA\NodeRouter\bin"
```

`setup` 会将 `node-router.exe` 复制到目标目录，并在同目录通过 NTFS 硬链接创建 `node.exe`、`npm.exe`、`npx.exe`、`corepack.exe`、`pnpm.exe`、`pnpx.exe`、`yarn.exe`、`yarnpkg.exe` 和 `nodeenv.exe`。确保该目录排在 `PATH` 中其他 Node 安装路径之前。

### 安装第一个 Node.js 版本

```powershell
# 可选：中国大陆用户可设置镜像加速（仍默认向官方 nodejs.org 校验 SHA-256）
$env:NODE_ROUTE_MIRROR = 'https://npmmirror.com/mirrors/node'

node-router install lts/*
node-router doctor
node --version
npm --version
```

首次安装且尚未配置默认版本时，会自动初始化 `<root>\default`（完整版本号写入精确版本，范围保留原规格，`lts/*`/`lts/<name>`/`node` 落盘对应主版本号以避免跨大版本跳变）。

## 管理命令

| 命令 | 说明 |
|---|---|
| `node-router install [--offline] [--default] [<spec>]` | 下载、校验 SHA-256 并原子安装匹配的最高版本（别名 `i`；省略参数时读取当前目录 `.node-version`/`.nvmrc`；加 `--default`/`-d` 同步更新默认版本） |
| `node-router uninstall [--force] <version>` | 卸载指定精确版本（别名 `rm`、`remove`；若卸载会令默认配置失效，默认拒绝并提示先切换默认版本，加 `--force`/`-f` 强制卸载） |
| `node-router list` | 列出已安装版本，并标记当前目录生效版本（`active`）与默认版本（`default`）（别名 `ls`） |
| `node-router default [<spec>]` | 查看或设置默认版本规格（支持精确版本、范围、`lts/*` 等，保存在 `<root>\default`） |
| `node-router current` | 显示当前目录解析到的版本、来源与 `node.exe` 路径 |
| `node-router doctor` | 诊断数据目录、旧版 vfox 变量残留、已安装版本、默认版本、`PATH` 优先级与 Corepack 回退 |
| `node-router refresh` | 刷新缓存的 `node-releases.json`（用于离线 LTS 解析） |
| `node-router setup [--force] [<bin-dir>]` | 在指定目录（默认当前 exe 目录）创建/更新全部硬链接 shim；默认拒绝覆盖非本工具文件（加 `--force` 强制覆盖），运行中被占用的 shim 会自动改名热替换 |

`setup` 会先准备所有新入口。替换失败时会尝试恢复原文件，无法恢复的文件会保留并报告备份路径。`uninstall` 会先将 SDK 移出可选版本目录，再删除文件。如果文件占用导致清理未完成，命令会报告剩余文件的位置。

维护手册：[卸载、默认版本保护与残留清理](docs/maintenance.md) · [SDK 深度检查与修复](docs/sdk-health.md)。

## 选版规则与窗口隔离

转发器按以下优先级决定版本：

1. 当前窗口环境变量 `NODE_ROUTE_VERSION`
2. 从当前工作目录向上查找到的第一个版本文件（同一目录中 `.node-version` 优先于 `.nvmrc`）
3. 环境变量 `NODE_ROUTE_DEFAULT`
4. 数据目录下的 `<root>\default` 文件

- **临时覆盖当前窗口**：PowerShell 运行 `$env:NODE_ROUTE_VERSION = '24'`，CMD 运行 `set "NODE_ROUTE_VERSION=24"`；清空后立即恢复自动选版，不影响其他终端窗口。
- **启动真实 SDK 子窗口**：运行 `nodeenv.exe $env:ComSpec`（PowerShell）或 `nodeenv.exe "%SystemRoot%\System32\cmd.exe"`（CMD），可把当前选中的真实 SDK 目录放到 `PATH` 最前面，后续子进程直连 `node.exe` 零转发开销。`npm run` 启动的子进程同样继承真实 SDK `PATH`。

## 离线复用和更新提示

`node-router install --offline` 从当前项目读版本要求；也可以直接指定，如 `node-router install --offline --default "~22.20.0"`。只在本机通过常规完整性检查的 SDK 中选最高匹配项，不会下载、也不检查远端。没有匹配时退出失败，不改默认配置。`lts/jod`、`lts/-1` 等 LTS 规格还需要有效的本地发布索引，可提前联网执行 `node-router refresh`。成功后默认版本的写入规则与普通安装相同。不加 `--offline` 时保留原有行为：已装精确版本直接复用，范围和 LTS 仍在线查找。

`list` 的 `inventory` 表示该主版本的库存，不代表当前项目可以升级到它。项目和默认配置分别按自己的约束计算可用更新；`doctor` 只建议缓存中兼容的同主版本，并给出精确安装命令，不会修改项目或跨主版本。配置不可读、格式错误与合法但未安装的规格会分开提示。

## 自动安装与镜像

默认只匹配已安装版本。要在缺失时自动下载并安装，在当前窗口开启：

```powershell
$env:NODE_ROUTE_AUTO_INSTALL = '1'
```

自动安装日志与进度全部输出到 `stderr`（同时隔离 `stdin`），不会污染被调用命令的标准输出管道；安装完成后会顺便更新缓存的 `<root>\node-releases.json`。

如需使用国内镜像或内网源，设置 `NODE_ROUTE_MIRROR`（默认 `https://nodejs.org/dist`，默认仅允许 `https://`）。为避免镜像源同时篡改压缩包与校验清单，下载 `.zip` 走镜像时，默认仍从官方 `https://nodejs.org/dist` 拉取 `SHASUMS256.txt` 进行 SHA-256 校验；仅在无法直连官方源的纯内网环境中，可显式设置 `NODE_ROUTE_SHASUM_FROM_MIRROR=1` 从镜像拉取校验清单（或设置 `NODE_ROUTE_ALLOW_INSECURE_HTTP=1` 放行内网明文 HTTP）。

从 v0.1（vfox 上游）升级时，若旧终端或系统仍残留指向 `.vfox\cache` 的 `NODE_ROUTE_ROOT`，`node-router` 与 `node-router doctor` 会主动给出迁移提示。

## 包管理器与 Corepack

- `npm` 和 `npx` 直接使用选定 SDK 自带的 `npm-cli.js` / `npx-cli.js`（跳过 `.cmd` 包装器）。
- `corepack`、`pnpm`、`pnpx`、`yarn`、`yarnpkg` 走选定 SDK 自带的 Corepack；对于不再捆绑 Corepack 的 Node 25+，自动回退到 `NODE_ROUTE_COREPACK_DIST` 或 `<root>\corepack\dist`。
- 所有 Router 入口都会为子进程补上尚未设置的 `COREPACK_DEFAULT_TO_LATEST=0` 和 `COREPACK_ENABLE_AUTO_PIN=0`，包括 `npm run` 和 `nodeenv` 启动后直连 SDK 包装器的子进程。这是为了避免 Corepack 默认查询最新版、自动写入项目的 `packageManager` 字段，并不是禁止所有网络访问；显式设置的值（如 `1`）原样保留。Router 之外单独启动的进程不受影响。
- `doctor` 会分别检查当前与默认 SDK 的五个 Corepack 入口，以及 CMD 对九个命令的实际查找结果。它不执行找到的文件，也不检查 PowerShell 自己定义的别名或函数。

## 数据目录结构

默认数据目录为 `%LOCALAPPDATA%\NodeRouter`（可通过绝对路径环境变量 `NODE_ROUTE_ROOT` 覆盖）：

显式指定的 `NODE_ROUTE_ROOT` 可以是指向现有数据目录的 Windows 目录联接（junction）。无需移动已有 SDK 或重建默认配置；路由和管理命令使用同一目标。此例外只适用于指定的根目录，不放宽根下受管理目录和文件的检查。

```text
%LOCALAPPDATA%\NodeRouter\
├── bin\                  # node-router.exe 与 9 个硬链接 shim
├── versions\             # 已安装的 Node.js SDK（如 v22.22.2\node.exe）
├── default               # 默认版本规格
├── node-releases.json    # 缓存的 Node.js 发布索引
├── locks\                # 并发安装文件锁
└── corepack\dist\        # 可选的独立 Corepack 回退目录
```
