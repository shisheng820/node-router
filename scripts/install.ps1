<#
.SYNOPSIS
    Install or upgrade Node Router on Windows.
.DESCRIPTION
    Downloads the matching Windows release zip from GitHub Releases, verifies
    its SHA-256 checksum against SHA256SUMS.txt, runs `node-router setup` to
    create hardlinked shims, and prepends the bin directory to the User PATH.
.EXAMPLE
    irm https://raw.githubusercontent.com/shisheng820/node-router/main/scripts/install.ps1 | iex
.EXAMPLE
    & .\scripts\install.ps1 -Version v0.2.0 -BinDir "$env:LOCALAPPDATA\NodeRouter\bin"
#>
[CmdletBinding()]
param(
    [string]$Version = 'latest',
    [string]$BinDir = '',
    [string]$Repo = 'shisheng820/node-router',
    [switch]$NoPath,
    [switch]$Force
)

$ErrorActionPreference = 'Stop'

# Ensure TLS 1.2+ on Windows PowerShell 5.1
try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {
}

function Get-NodeRouterArch {
    $arch = $null
    try {
        $arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    } catch {
    }
    if (-not $arch) {
        $arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    }
    switch -Regex ($arch) {
        '^(Arm64|ARM64)$' { return 'arm64' }
        '^(X64|AMD64)$'   { return 'x64' }
        default { throw "Unsupported Windows architecture: $arch (supported: x64, arm64)" }
    }
}

function Resolve-ReleaseTag {
    param([string]$RequestedVersion, [string]$Repository)
    if ($RequestedVersion -and $RequestedVersion -ne 'latest') {
        $trimmed = $RequestedVersion.Trim()
        if ($trimmed -notmatch '^v?[0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z.+-]+)?$') {
            throw "Invalid version format: $RequestedVersion"
        }
        if ($trimmed.StartsWith('v')) { return $trimmed }
        return "v$trimmed"
    }
    $apiUrl = "https://api.github.com/repos/$Repository/releases/latest"
    $headers = @{ 'User-Agent' = 'node-router-installer' }
    $release = Invoke-RestMethod -Uri $apiUrl -Headers $headers -UseBasicParsing
    if (-not $release.tag_name) {
        throw "Failed to determine latest release tag from $apiUrl"
    }
    return [string]$release.tag_name
}

function Get-ExpectedSha256 {
    param([string]$ChecksumsText, [string]$FileName)
    $clean = $ChecksumsText.TrimStart([char]0xFEFF)
    $matched = $null
    foreach ($line in ($clean -split "`r?`n")) {
        $trimmed = $line.Trim()
        if (-not $trimmed) { continue }
        $parts = $trimmed -split '\s+'
        if ($parts.Count -lt 2) { continue }
        $hash = $parts[0]
        $name = $parts[1].TrimStart('*')
        if ($name -eq $FileName) {
            if ($parts.Count -ne 2) {
                throw "Malformed line for $FileName in SHA256SUMS.txt"
            }
            if ($hash -notmatch '^[0-9a-fA-F]{64}$') {
                throw "Invalid SHA-256 hash format for $FileName in SHA256SUMS.txt"
            }
            $lower = $hash.ToLowerInvariant()
            if ($null -ne $matched -and $matched -ne $lower) {
                throw "Conflicting duplicate SHA-256 entries for $FileName in SHA256SUMS.txt"
            }
            $matched = $lower
        }
    }
    if ($null -eq $matched) {
        throw "$FileName not found in SHA256SUMS.txt"
    }
    return $matched
}

function Find-FirstNodeInPath {
    param(
        [string]$PathValue,
        [string]$PathExtValue
    )
    $rawExts = if ([string]::IsNullOrWhiteSpace($PathExtValue)) {
        '.COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC'
    } else {
        $PathExtValue
    }
    $exts = @($rawExts -split ';' | ForEach-Object { $_.Trim() } | Where-Object { $_ -match '^\.[^/\\:]+$' })
    foreach ($dir in ($PathValue -split ';')) {
        $cleanDir = [Environment]::ExpandEnvironmentVariables($dir.Trim().Trim('"'))
        if ([string]::IsNullOrWhiteSpace($cleanDir)) { continue }
        foreach ($ext in $exts) {
            $candidate = Join-Path $cleanDir "node$ext"
            if (Test-Path -LiteralPath $candidate -PathType Leaf) {
                return $candidate
            }
        }
    }
    return $null
}

function Normalize-PathForCompare {
    param([string]$PathValue)
    $expanded = [Environment]::ExpandEnvironmentVariables($PathValue.Trim().Trim('"'))
    if ([string]::IsNullOrWhiteSpace($expanded)) { return '' }
    try {
        return [System.IO.Path]::GetFullPath($expanded).TrimEnd('\', '/')
    } catch {
        return $expanded.Replace('/', '\').TrimEnd('\')
    }
}

function Test-PersistedPathPrecedence {
    param([string]$BinDir)
    $machinePath = [Environment]::GetEnvironmentVariable('Path', 'Machine')
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $persistedPath = (@($machinePath, $userPath) | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }) -join ';'
    $persistedPathExt = [Environment]::GetEnvironmentVariable('PATHEXT', 'User')
    if ([string]::IsNullOrWhiteSpace($persistedPathExt)) {
        $persistedPathExt = [Environment]::GetEnvironmentVariable('PATHEXT', 'Machine')
    }

    $first = Find-FirstNodeInPath -PathValue $persistedPath -PathExtValue $persistedPathExt
    if (-not $first) { return }
    $expectedDir = Normalize-PathForCompare -PathValue $BinDir
    $actualDir = Normalize-PathForCompare -PathValue ([System.IO.Path]::GetDirectoryName($first))
    if ($actualDir -ine $expectedDir) {
        Write-Warning "In new terminals, '$first' will take precedence over '$BinDir\node.exe' (Windows merges Machine PATH before User PATH)."
        Write-Warning "Remove or reorder the conflicting system Node.js entry in Machine PATH, then verify with 'node-router doctor' in a new terminal."
    }
}

function Merge-RawPathEntries {
    param(
        [string]$RawPath,
        [string]$Directory
    )
    $normDir = $Directory.TrimEnd('\', '/')
    $expandedTarget = Normalize-PathForCompare -PathValue $normDir
    $entries = @()
    if ($RawPath) {
        $entries = @($RawPath -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    }
    $filtered = @($entries | Where-Object {
        $expandedEntry = Normalize-PathForCompare -PathValue $_
        $expandedEntry -ine $expandedTarget
    })
    return ((@($normDir) + $filtered) -join ';')
}

function Send-EnvironmentChangeBroadcast {
    try {
        if (-not ('NodeRouterWin32Env' -as [type])) {
            Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class NodeRouterWin32Env {
    [DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    public static extern IntPtr SendMessageTimeoutW(
        IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam,
        uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);
}
'@
        }
        $result = [UIntPtr]::Zero
        [void][NodeRouterWin32Env]::SendMessageTimeoutW(
            [IntPtr]0xFFFF, 0x001A, [UIntPtr]::Zero, 'Environment', 0x0002, 5000, [ref]$result
        )
    } catch {
    }
}

function Add-ToUserPath {
    param([string]$Directory)
    $norm = $Directory.TrimEnd('\', '/')
    $envKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    if (-not $envKey) {
        $envKey = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
    }
    try {
        $rawUserPath = $envKey.GetValue(
            'Path',
            '',
            [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames
        )
        $valueKind = [Microsoft.Win32.RegistryValueKind]::ExpandString
        if ($null -ne $envKey.GetValue('Path', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)) {
            $valueKind = $envKey.GetValueKind('Path')
        }
        $updated = Merge-RawPathEntries -RawPath ([string]$rawUserPath) -Directory $norm
        if ($updated -match '%[^%]+%') {
            $valueKind = [Microsoft.Win32.RegistryValueKind]::ExpandString
        }
        if ([string]$rawUserPath -ne $updated) {
            $envKey.SetValue('Path', $updated, $valueKind)
            Send-EnvironmentChangeBroadcast
            Write-Host "Prepended $norm to User PATH."
        }
    } finally {
        $envKey.Dispose()
    }

    # Update current session PATH as well
    $env:Path = Merge-RawPathEntries -RawPath $env:Path -Directory $norm
}

if ($Repo -notmatch '^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$') {
    throw "Invalid repository format: $Repo (expected owner/repo)"
}

if ([string]::IsNullOrWhiteSpace($BinDir)) {
    if ([string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        throw 'Cannot determine default BinDir: LOCALAPPDATA is not set; pass -BinDir <absolute-path>'
    }
    $BinDir = Join-Path $env:LOCALAPPDATA 'NodeRouter\bin'
}

if (-not [System.IO.Path]::IsPathRooted($BinDir) -or ($BinDir -notmatch '^[A-Za-z]:[\\/]' -and $BinDir -notmatch '^\\\\')) {
    throw "BinDir must be a fully qualified absolute path: $BinDir"
}

if ($BinDir -notmatch '%[^%]+%') {
    $fullBin = [System.IO.Path]::GetFullPath($BinDir)
    $BinDir = if ($fullBin -match '^[A-Za-z]:\\$') { $fullBin } else { $fullBin.TrimEnd('\', '/') }
}

$arch = Get-NodeRouterArch
$tag = Resolve-ReleaseTag -RequestedVersion $Version -Repository $Repo
$zipName = "node-router-$tag-windows-$arch.zip"

$baseUrl = if ($env:NODE_ROUTE_INSTALL_BASE_URL) {
    $u = $env:NODE_ROUTE_INSTALL_BASE_URL.Trim().TrimEnd('/')
    $allowHttp = ($env:NODE_ROUTE_ALLOW_INSECURE_HTTP -and $env:NODE_ROUTE_ALLOW_INSECURE_HTTP.Trim() -eq '1')
    if ($u -notmatch '^https://' -and (-not $allowHttp -or $u -notmatch '^http://')) {
        throw "NODE_ROUTE_INSTALL_BASE_URL must use https:// (got $u)"
    }
    $u
} else {
    "https://github.com/$Repo/releases/download/$tag"
}

$zipUrl = "$baseUrl/$zipName"
$sumsUrl = "$baseUrl/SHA256SUMS.txt"

$tempDir = Join-Path $env:TEMP "node-router-install-$PID-$([guid]::NewGuid().ToString('N').Substring(0, 8))"
New-Item -ItemType Directory -Path $tempDir -Force | Out-Null

try {
    $zipPath = Join-Path $tempDir $zipName
    $sumsPath = Join-Path $tempDir 'SHA256SUMS.txt'
    $extractDir = Join-Path $tempDir 'extract'

    Write-Host "Downloading Node Router $tag ($arch)..."
    Invoke-WebRequest -Uri $sumsUrl -OutFile $sumsPath -UseBasicParsing
    Invoke-WebRequest -Uri $zipUrl -OutFile $zipPath -UseBasicParsing

    $sumsText = Get-Content -Path $sumsPath -Raw -Encoding UTF8
    $expectedHash = Get-ExpectedSha256 -ChecksumsText $sumsText -FileName $zipName
    $actualHash = (Get-FileHash -Algorithm SHA256 -Path $zipPath).Hash.ToLowerInvariant()
    if ($actualHash -ne $expectedHash) {
        throw "SHA-256 mismatch for ${zipName}: expected $expectedHash, got $actualHash"
    }
    Write-Host "Verified SHA-256 ($actualHash)."

    Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force
    $routerExe = Join-Path $extractDir 'node-router.exe'
    if (-not (Test-Path $routerExe -PathType Leaf)) {
        throw "Release archive is missing node-router.exe"
    }

    $setupArgs = @('setup')
    if ($Force) { $setupArgs += '--force' }
    $setupArgs += $BinDir
    & $routerExe @setupArgs
    if ($LASTEXITCODE -ne 0) {
        throw "node-router setup failed with exit code $LASTEXITCODE"
    }

    if (-not $NoPath) {
        Add-ToUserPath -Directory $BinDir
        Test-PersistedPathPrecedence -BinDir $BinDir
    }

    Write-Host ""
    Write-Host "Node Router $tag installed to $BinDir"
    Write-Host "Next steps:"
    Write-Host "  1. Open a new terminal (or use the current one) and run: node-router install lts/*"
    Write-Host "     (China mirror optional: `$env:NODE_ROUTE_MIRROR = 'https://npmmirror.com/mirrors/node')"
    Write-Host "  2. Verify your environment: node-router doctor"
} finally {
    Remove-Item -Recurse -Force $tempDir -ErrorAction SilentlyContinue
}
