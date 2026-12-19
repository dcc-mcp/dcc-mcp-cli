param(
    [string] $Version = $env:DCC_MCP_VERSION,
    [string] $InstallDir = $env:DCC_MCP_INSTALL_DIR,
    [switch] $NoPathUpdate,
    [ValidateNotNullOrEmpty()] [string] $OfflineDir,
    [ValidateNotNullOrEmpty()] [string] $ManifestSha256
)

$ErrorActionPreference = "Stop"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

if ([string]::IsNullOrWhiteSpace($Version)) {
    $Version = "latest"
}
if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    $InstallDir = Join-Path $env:LOCALAPPDATA "dcc-mcp\bin"
}
$InstallDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($InstallDir)

$officialReleases = "https://github.com/dcc-mcp/dcc-mcp-cli/releases"
$platform = "windows-x86_64"
$asset = "dccmcp-windows-x86_64.exe"
$manifestName = "dcc-mcp-update-manifest-$platform.json"
$requestedVersion = $Version.TrimStart("v")
if ($Version -eq "latest") {
    $manifestUrl = "$officialReleases/latest/download/$manifestName"
} else {
    if ($requestedVersion -notmatch '^[0-9]+\.[0-9]+\.[0-9]+([.+-][0-9A-Za-z.-]+)?$') {
        throw "Invalid release version: $Version"
    }
    $manifestUrl = "$officialReleases/download/v$requestedVersion/$manifestName"
}
if ($OfflineDir -or $ManifestSha256) {
    if (-not $OfflineDir -or $Version -eq "latest" -or $ManifestSha256 -notmatch '\A[0-9a-fA-F]{64}\z') {
        throw "Offline installation requires -OfflineDir, an explicit -Version and -ManifestSha256 (64 hex digits)."
    }
}

function Copy-ReleaseFile([string] $Name, [string] $Url, [string] $Destination) {
    if ($OfflineDir) {
        Copy-Item -LiteralPath (Join-Path $OfflineDir $Name) -Destination $Destination
        return
    }
    Write-Host "Downloading $Url"
    try {
        Invoke-WebRequest -Uri $Url -OutFile $Destination
    } catch {
        $status = if ($_.Exception.Response) { " (HTTP $([int]$_.Exception.Response.StatusCode))" }
        throw @"
Download failed for $Name$status. Copy $manifestName and $asset from the same official release.
Obtain the manifest SHA-256 independently from GitHub Releases, then run
& .\install-cli.ps1 -Version VERSION -OfflineDir DIR -ManifestSha256 HEX
"@
    }
}

$target = Join-Path $InstallDir "dccmcp.exe"
$compatibilityTarget = Join-Path $InstallDir "dcc-mcp-cli.exe"
$manifestPath = Join-Path ([System.IO.Path]::GetTempPath()) ("dccmcp-manifest-" + [System.Guid]::NewGuid() + ".json")
$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("dccmcp-" + [System.Guid]::NewGuid() + ".exe")

try {
    Copy-ReleaseFile $manifestName $manifestUrl $manifestPath
    if ($OfflineDir -and (Get-FileHash -Algorithm SHA256 -LiteralPath $manifestPath).Hash -ine $ManifestSha256) {
        throw "Offline manifest SHA-256 mismatch."
    }
    $manifest = Get-Content -Raw -Path $manifestPath | ConvertFrom-Json
    $entry = $manifest.dccmcp
    if ($null -eq $entry) {
        $entry = $manifest.'dcc-mcp-cli'
    }
    if ($null -eq $entry) {
        throw "Official release manifest has no DCCMCP CLI entry."
    }
    if ([string]::IsNullOrWhiteSpace($entry.url) -or [string]::IsNullOrWhiteSpace($entry.sha256)) {
        throw "Official release manifest has an incomplete CLI entry."
    }
    $expectedPattern = '^https://github\.com/dcc-mcp/dcc-mcp-cli/releases/download/.*/' + [regex]::Escape($asset) + '$'
    if ($entry.url -notmatch $expectedPattern) {
        throw "Official release manifest contains a non-official CLI asset URL."
    }
    if ($OfflineDir -and $entry.url -cne "$officialReleases/download/v$requestedVersion/$asset") {
        throw "Offline manifest does not match the requested release."
    }
    if ($entry.sha256 -notmatch '^[0-9a-fA-F]{64}$') {
        throw "Official release manifest contains an invalid SHA-256."
    }

    Copy-ReleaseFile $asset $entry.url $tmp
    $actual = (Get-FileHash -Algorithm SHA256 -Path $tmp).Hash
    if ($actual -ine $entry.sha256) {
        throw "SHA-256 mismatch. Expected $($entry.sha256), got $actual."
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    Move-Item -Force -Path $tmp -Destination $target
    Copy-Item -Force -Path $target -Destination $compatibilityTarget
} finally {
    foreach ($path in @($manifestPath, $tmp)) {
        if (Test-Path -LiteralPath $path) {
            Remove-Item -Force -LiteralPath $path
        }
    }
}

Write-Host "Installed dccmcp to $target"
Write-Host "Installed compatibility alias to $compatibilityTarget"

if (-not $NoPathUpdate) {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $pathParts = if ($userPath) { $userPath -split ";" } else { @() }
    if ($pathParts -notcontains $InstallDir) {
        $newPath = if ($userPath) { "$userPath;$InstallDir" } else { $InstallDir }
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        Write-Host "Added $InstallDir to the user PATH. Open a new terminal before running dccmcp."
    }
}

foreach ($installed in @($target, $compatibilityTarget)) {
    $name = [IO.Path]::GetFileNameWithoutExtension($installed)
    $resolved = Get-Command -Name $name -ErrorAction SilentlyContinue
    if ($null -ne $resolved -and ($resolved.CommandType -ne "Application" -or $resolved.Path -ine $installed)) {
        Write-Warning "$name currently resolves to $($resolved.Source) [$($resolved.CommandType)]. Run '$installed' directly or check precedence with 'Get-Command $name -All'."
    }
}
