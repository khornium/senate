<#
.SYNOPSIS
Install prebuilt Senate binaries on Windows from GitHub Releases.

.DESCRIPTION
Downloads the latest (or specified) Windows release archive from GitHub Releases,
verifies its SHA-256 checksum against SHA256SUMS.txt, and installs `senate.exe`
and `senated.exe` into `$InstallDir` (default: `%LOCALAPPDATA%\Programs\senate\bin`).
Installs the `senatedw.exe` service launcher when the release includes it.

.EXAMPLE
irm https://raw.githubusercontent.com/oops-rs/senate/main/install.ps1 | iex

.EXAMPLE
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/oops-rs/senate/main/install.ps1))) -Version v0.15.0
#>
[CmdletBinding()]
param(
    [string]$Version = $env:SENATE_VERSION,
    [string]$InstallDir = $(if ($env:SENATE_INSTALL_DIR) { $env:SENATE_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Programs\senate\bin" }),
    [string]$Repo = $(if ($env:SENATE_REPO) { $env:SENATE_REPO } else { "oops-rs/senate" }),
    [switch]$DryRun
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Write-Info([string]$Message) {
    Write-Host "senate-install: $Message"
}

function Get-SenatePath([string]$CurrentPath, [string]$Directory) {
    # Keep older installations available for rollback, behind this release.
    $target = $Directory.TrimEnd('\', '/')
    $others = foreach ($part in $CurrentPath.Split(';')) {
        $expanded = [Environment]::ExpandEnvironmentVariables($part.Trim().Trim('"'))
        if ($part -and $expanded.TrimEnd('\', '/') -ne $target) { $part }
    }
    return (@($Directory) + @($others)) -join ';'
}

function Resolve-Target {
    $arch = $null
    try {
        Add-Type -AssemblyName System.Runtime.InteropServices.RuntimeInformation -ErrorAction SilentlyContinue
        $rt = 'System.Runtime.InteropServices.RuntimeInformation' -as [type]
        if ($rt -and $rt.GetProperty('OSArchitecture')) {
            $arch = $rt::OSArchitecture.ToString().ToLowerInvariant()
        }
    } catch {
    }
    if (-not $arch) {
        $raw = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
        if ($raw) {
            $lower = $raw.ToLowerInvariant()
            $arch = if ($lower -eq 'amd64') { 'x64' } else { $lower }
        }
    }
    switch ($arch) {
        'x64' { return 'x86_64-pc-windows-msvc' }
        default { throw "Unsupported Windows architecture: $arch (currently only x86_64-pc-windows-msvc is published)" }
    }
}

function Resolve-LatestTag([string]$Repository) {
    $latestUrl = "https://github.com/$Repository/releases/latest"
    try {
        $req = [System.Net.HttpWebRequest]::Create($latestUrl)
        $req.AllowAutoRedirect = $false
        $req.UserAgent = "senate-install"
        $resp = $req.GetResponse()
        try {
            $loc = $resp.Headers["Location"]
            if ($loc -match '/releases/tag/([^/?#]+)$') {
                return $Matches[1]
            }
        } finally {
            $resp.Close()
        }
    } catch [System.Net.WebException] {
        $resp = $_.Exception.Response
        if ($resp) {
            try {
                $loc = $resp.Headers["Location"]
                if ($loc -match '/releases/tag/([^/?#]+)$') {
                    return $Matches[1]
                }
            } finally {
                $resp.Close()
            }
        }
    }
    $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repository/releases/latest" -Headers @{ "User-Agent" = "senate-install" }
    if (-not $release.tag_name) {
        throw "Could not resolve latest release tag for $Repository; pass -Version vX.Y.Z explicitly."
    }
    return [string]$release.tag_name
}

$target = Resolve-Target
if ([string]::IsNullOrWhiteSpace($Version)) {
    $Version = Resolve-LatestTag -Repository $Repo
} elseif (-not $Version.StartsWith('v')) {
    $Version = "v$Version"
}

$archiveName = "senate-$Version-$target.zip"
$baseUrl = "https://github.com/$Repo/releases/download/$Version"
$archiveUrl = "$baseUrl/$archiveName"
$sumsUrl = "$baseUrl/SHA256SUMS.txt"

if ($DryRun) {
    Write-Info "dry run:"
    Write-Host "  repo:        $Repo"
    Write-Host "  version:     $Version"
    Write-Host "  target:      $target"
    Write-Host "  archive:     $archiveUrl"
    Write-Host "  checksums:   $sumsUrl"
    Write-Host "  install dir: $InstallDir"
    return
}

$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("senate-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null

try {
    $archivePath = Join-Path $tmpDir $archiveName
    $sumsPath = Join-Path $tmpDir "SHA256SUMS.txt"

    Write-Info "downloading $archiveName ($Version)..."
    Invoke-WebRequest -Uri $archiveUrl -OutFile $archivePath -UseBasicParsing
    Invoke-WebRequest -Uri $sumsUrl -OutFile $sumsPath -UseBasicParsing

    $expected = $null
    foreach ($line in Get-Content -Path $sumsPath) {
        if ($line -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
            if ($Matches[2].Trim() -eq $archiveName) {
                $expected = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }
    if (-not $expected) {
        throw "Checksum entry for $archiveName not found in SHA256SUMS.txt"
    }

    $actual = (Get-FileHash -Path $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected) {
        throw "SHA-256 mismatch for ${archiveName}: expected $expected, got $actual"
    }
    Write-Info "verified SHA-256 ($actual)"

    Expand-Archive -Path $archivePath -DestinationPath $tmpDir -Force
    $unpacked = Join-Path $tmpDir "senate-$Version-$target"
    $senateSrc = Join-Path $unpacked "senate.exe"
    $senatedSrc = Join-Path $unpacked "senated.exe"
    if (-not (Test-Path $senateSrc) -or -not (Test-Path $senatedSrc)) {
        throw "Archive $archiveName did not contain expected senate.exe and senated.exe binaries"
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $binaries = @("senate.exe", "senated.exe")
    if (Test-Path (Join-Path $unpacked "senatedw.exe") -PathType Leaf) {
        $binaries += "senatedw.exe"
    }
    foreach ($bin in $binaries) {
        $src = Join-Path $unpacked $bin
        $dst = Join-Path $InstallDir $bin
        $tmp = Join-Path $InstallDir ".$bin.new.$PID"
        Copy-Item -Path $src -Destination $tmp -Force
        Move-Item -Path $tmp -Destination $dst -Force
    }

    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $newPath = Get-SenatePath $userPath $InstallDir
    if ($newPath -ne $userPath) {
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        Write-Info "placed $InstallDir first on your User PATH (restart open terminals to pick it up)"
    }
    $env:Path = Get-SenatePath $env:Path $InstallDir
    # Windows puts the machine PATH ahead of the user PATH at login.
    $machinePath = [Environment]::GetEnvironmentVariable("Path", "Machine")
    foreach ($part in ($machinePath -split ';')) {
        if (-not $part) { continue }
        $candidate = [IO.Path]::Combine($part.Trim().Trim('"'), 'senate.exe')
        if ([IO.File]::Exists($candidate)) {
            if ($candidate -ne (Join-Path $InstallDir 'senate.exe')) {
                Write-Warning "Machine PATH takes precedence in new terminals: $candidate. Use $InstallDir\senate.exe or update the machine PATH."
            }
            break
        }
    }

    Write-Info "installed into ${InstallDir}:"
    & (Join-Path $InstallDir "senate.exe") --version
    & (Join-Path $InstallDir "senated.exe") --version

    Write-Host ""
    Write-Host "Next steps:"
    Write-Host "  senate setup init --local --person <you>"
    Write-Host "  senated --machine"
} finally {
    Remove-Item -Recurse -Force $tmpDir -ErrorAction SilentlyContinue
}
