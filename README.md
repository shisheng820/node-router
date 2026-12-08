# Node Router

Windows 上的 Node.js 命令转发器。vfox 负责安装和管理 SDK，Node Router 在运行命令时选版。把转发器放到 PATH 前面后，PowerShell 和 CMD 都可以使用，无需在 PowerShell profile 中运行 vfox 激活脚本。

## 构建

在 Windows 上使用 Rust 1.85 或更新版本。

~~~powershell
cargo build --release
Copy-Item target\release\node-router.exe target\release\node.exe
Copy-Item target\release\node-router.exe target\release\npm.exe
Copy-Item target\release\node-router.exe target\release\nodeenv.exe
~~~

## 试用

先用 vfox 安装所需的 Node.js 版本。以下变量只对当前 PowerShell 和它启动的子进程生效。把示例中的默认版本换成已安装版本。

~~~powershell
$env:NODE_ROUTE_ROOT = Join-Path $HOME '.vfox\cache'
$env:NODE_ROUTE_DEFAULT = '22.22.2'
$env:Path = "$(Resolve-Path target\release);$env:Path"
node --version
npm --version
~~~

转发器依次使用当前窗口的 NODE_ROUTE_VERSION、从工作目录向上找到的第一个版本文件、NODE_ROUTE_DEFAULT。同一目录中 .node-version 优先于 .nvmrc。版本文件目前只接受已安装的完整版本号，可带 v 前缀。SDK 目录应采用 vfox 的 cache/nodejs/v-<version>/nodejs-<version> 布局。

临时覆盖当前 PowerShell 窗口的版本，运行 $env:NODE_ROUTE_VERSION = '24.23.0'。在继承了上述设置的 CMD 中，可以用 set "NODE_ROUTE_VERSION=24.23.0"。清空该变量即可恢复自动选版。

运行 nodeenv.exe "%SystemRoot%\System32\cmd.exe"（CMD）或 nodeenv.exe $env:ComSpec（PowerShell），可启动一个把真实 SDK 路径放在 PATH 前面的子窗口。该子窗口会沿用启动时选中的版本。npm run 启动的子进程也会继承真实 SDK 路径。

## 当前范围

这是 Windows 原型，提供 node、npm 和 nodeenv 三个入口。版本范围、lts/*、自动安装、Corepack、pnpm 和 Yarn 暂未实现。要减少现有 profile 耗时，需要另行调整终端启动配置。单次 Node 调用仍有转发开销。
