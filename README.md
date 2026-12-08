# Node Router

Windows 上的 Node.js 命令转发器。vfox 负责安装和管理 SDK，Node Router 在运行命令时选版。把转发器放到 PATH 前面后，PowerShell 和 CMD 都可以使用，无需在 PowerShell profile 中运行 vfox 激活脚本。

## 构建

在 Windows 上使用 Rust 1.89 或更新版本。

~~~powershell
cargo build --release
foreach ($name in 'node','npm','npx','corepack','pnpm','pnpx','yarn','yarnpkg','nodeenv') {
    Copy-Item target\release\node-router.exe "target\release\$name.exe"
}
Invoke-WebRequest https://nodejs.org/dist/index.json -OutFile target\release\node-releases.json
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

转发器依次使用当前窗口的 NODE_ROUTE_VERSION、从工作目录向上找到的第一个版本文件、NODE_ROUTE_DEFAULT。未设置默认值时，使用 vfox 的全局 Node 目录联接。同一目录中 .node-version 优先于 .nvmrc。支持完整版本号、npm 风格范围（例如 22、>=22 <23、20.x || 22.x）及 lts/*、lts/jod。优先选择本机最高匹配版本。LTS 使用可执行文件旁的 node-releases.json，可重新下载刷新。SDK 目录应采用 vfox 的 cache/nodejs/v-<version>/nodejs-<version> 布局。

临时覆盖当前 PowerShell 窗口的版本，运行 $env:NODE_ROUTE_VERSION = '24.23.0'。在继承了上述设置的 CMD 中，可以用 set "NODE_ROUTE_VERSION=24.23.0"。清空该变量即可恢复自动选版。

运行 nodeenv.exe "%SystemRoot%\System32\cmd.exe"（CMD）或 nodeenv.exe $env:ComSpec（PowerShell），可启动一个把真实 SDK 路径放在 PATH 前面的子窗口。该子窗口会沿用启动时选中的版本。npm run 启动的子进程也会继承真实 SDK 路径。

## 安装与包管理器

默认只查找已安装的 Node。要在缺失时让 vfox 安装匹配的官方 Windows 版本，在当前窗口设置 NODE_ROUTE_AUTO_INSTALL=1 以及指向实际 vfox.exe 的绝对路径 NODE_ROUTE_VFOX。NODE_ROUTE_ROOT 必须对应这套 vfox 使用的 cache 目录。安装只会在执行命令且没有匹配版本时触发。

corepack、pnpm、pnpx、yarn 与 yarnpkg 走选定 SDK 的 Corepack，由它处理项目的 packageManager 约束及缓存。Node 25 起可以通过 NODE_ROUTE_COREPACK_DIST 指向一份兼容的独立 Corepack 的 dist 目录。npm 和 npx 使用 SDK 自带的 npm。

这是 Windows 原型。要减少现有 profile 耗时，请把转发器目录放在 Node 安装目录前，并移除 PowerShell 启动时的 vfox 激活调用。单次 Node 调用仍有转发开销。
