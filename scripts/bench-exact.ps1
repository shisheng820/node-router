# Requires real release builds of both revisions and an official Windows Node SDK.
# Intentionally separate from standard tests. Writes CSV only under the chosen new report path.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BaselineRouter,
    [Parameter(Mandatory)][string]$CandidateRouter,
    [Parameter(Mandatory)][string]$NodeSdk,
    [Parameter(Mandatory)][string]$Report,
    [ValidateRange(4,1000)][int]$Samples = 32,
    [ValidateSet(1,10,100,1000)][int[]]$Counts = @(1,10,100,1000)
)
$ErrorActionPreference = 'Stop'
$baseline = (Resolve-Path -LiteralPath $BaselineRouter).Path
$candidate = (Resolve-Path -LiteralPath $CandidateRouter).Path
$NodeSdk = (Resolve-Path -LiteralPath $NodeSdk).Path
$real = Join-Path $NodeSdk 'node.exe'
if (!(Test-Path -LiteralPath $real -PathType Leaf)) {
    throw "Benchmark not run: no real node.exe in supplied NodeSdk."
}
$real = (Resolve-Path -LiteralPath $real).Path
$reportPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Report)
if (Test-Path -LiteralPath $reportPath) { throw "Report already exists: $reportPath" }
$oldOptions = $env:NODE_OPTIONS
$oldRoot = $env:NODE_ROUTE_ROOT
$oldVersion = $env:NODE_ROUTE_VERSION
$oldAuto = $env:NODE_ROUTE_AUTO_INSTALL
$work = Join-Path ([IO.Path]::GetTempPath()) "nr-bench-$([guid]::NewGuid())"
[IO.Directory]::CreateDirectory($work) | Out-Null
$rows = [Collections.Generic.List[object]]::new()
Push-Location -LiteralPath $work
try {
    $env:NODE_OPTIONS = $null
    $env:NODE_ROUTE_AUTO_INSTALL = '0'
    $version = & $real --version
    if ($LASTEXITCODE -ne 0 -or $version -notmatch '^v([1-9][0-9]*)\.([0-9]+)\.([0-9]+)$') {
        throw "Expected a real stable Node SDK with major >= 1, got: $version"
    }
    $major = $Matches[1]
    $env:NODE_ROUTE_ROOT = Join-Path $work 'data'
    $versions = Join-Path $env:NODE_ROUTE_ROOT 'versions'
    $sdk = Join-Path $versions $version
    $npm = 'node_modules/npm/bin'
    [IO.Directory]::CreateDirectory((Join-Path $sdk $npm)) | Out-Null
    $direct = Join-Path $sdk 'node.exe'
    Copy-Item -LiteralPath $real -Destination $direct
    foreach ($cli in 'npm-cli.js','npx-cli.js') {
        Copy-Item -LiteralPath (Join-Path $NodeSdk "$npm/$cli") -Destination (Join-Path $sdk "$npm/$cli")
    }
    $executables = [ordered]@{direct = $direct}
    foreach ($name in 'baseline','candidate') {
        $folder = Join-Path $work $name
        [IO.Directory]::CreateDirectory($folder) | Out-Null
        $path = Join-Path $folder 'node.exe'
        $source = if ($name -eq 'baseline') { $baseline } else { $candidate }
        Copy-Item -LiteralPath $source -Destination $path
        $executables[$name] = $path
    }
    $n = 1
    foreach ($count in @($Counts | Sort-Object -Unique)) {
        while ($n -lt $count) {
            # These are inert data files on an unrelated major; never execute them.
            $other = Join-Path $versions "v0.0.$n"
            [IO.Directory]::CreateDirectory((Join-Path $other $npm)) | Out-Null
            foreach ($leaf in 'node.exe',"$npm/npm-cli.js","$npm/npx-cli.js") {
                [IO.File]::WriteAllBytes((Join-Path $other $leaf),[byte[]]@())
            }
            $n++
        }
        foreach ($spec in @($version.TrimStart('v'),$major)) {
            $env:NODE_ROUTE_VERSION = $spec
            $names = @('direct','baseline','candidate')
            for ($i = -1; $i -lt $Samples; $i++) {
                # One excluded warmup and rotating order to avoid first/last bias.
                for ($j = 0; $j -lt 3; $j++) {
                    $name = $names[($i + $j + 3) % 3]
                    $exe = $executables[$name]
                    $clock = [Diagnostics.Stopwatch]::StartNew()
                    $out = & $exe --version
                    $clock.Stop()
                    if ($LASTEXITCODE -ne 0 -or $out -ne $version) { throw "$name selected wrong SDK: $out" }
                    if ($i -ge 0) {
                        $rows.Add([pscustomobject]@{sdks=$count; spec=$spec; route=$name; iteration=$i; ms=$clock.Elapsed.TotalMilliseconds})
                    }
                }
            }
        }
    }
    $rows | Export-Csv -NoTypeInformation -LiteralPath $reportPath
    $rows | Group-Object sdks,spec,route | ForEach-Object {
        $v = @($_.Group.ms | Sort-Object)
        $len = $v.Length
        [pscustomobject]@{group=$_.Name; samples=$len; median_ms=($v[[math]::Floor(($len-1)/2)] + $v[[math]::Floor($len/2)])/2; p95_ms=$v[[math]::Ceiling(.95*$len)-1]}
    }
} finally {
    Pop-Location
    $env:NODE_OPTIONS = $oldOptions
    $env:NODE_ROUTE_ROOT = $oldRoot
    $env:NODE_ROUTE_VERSION = $oldVersion
    $env:NODE_ROUTE_AUTO_INSTALL = $oldAuto
    Remove-Item -LiteralPath $work -Recurse -Force
}
