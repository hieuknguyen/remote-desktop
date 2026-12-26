<#
.SYNOPSIS
Prepare the pinned cloudflared helper embedded into the Windows build.

.DESCRIPTION
Downloads cloudflared 2026.12.2 for Windows amd64, verifies its SHA-256 digest,
and stores it at assets\cloudflared-windows-amd64.exe. The Rust build script
checks the same digest before embedding the helper, so a clean checkout can be
prepared by running this script once before `cargo build`.

.PARAMETER Force
Download again even when a matching helper already exists.
#>
[CmdletBinding()]
param(
    [switch]$Force
)

$ErrorActionPreference = 'Stop'

$Version = '2026.12.2'
$ExpectedSha256 = '6957105ACAF646BD45A85F651057BDE93738A7124DC41D6324F8ABFE530A7264'
$DownloadUrl = "https://github.com/cloudflare/cloudflared/releases/download/$Version/cloudflared-windows-amd64.exe"

$RepoRoot = Split-Path -Parent $PSScriptRoot
$Destination = Join-Path $RepoRoot 'assets\cloudflared-windows-amd64.exe'
$License = Join-Path $RepoRoot 'licenses\cloudflared.txt'

if (-not (Test-Path -LiteralPath $License -PathType Leaf)) {
    throw "Missing cloudflared license file: $License"
}

if ((Test-Path -LiteralPath $Destination -PathType Leaf) -and -not $Force) {
    $ExistingHash = (Get-FileHash -LiteralPath $Destination -Algorithm SHA256).Hash
    if ($ExistingHash -eq $ExpectedSha256) {
        Write-Host "cloudflared $Version is already prepared: $Destination"
        exit 0
    }
    Write-Host "Existing helper has an unexpected digest; downloading pinned version again."
}

New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Destination) | Out-Null
$Temporary = Join-Path ([System.IO.Path]::GetTempPath()) ("cloudflared-$([guid]::NewGuid().ToString('N')).exe")

try {
    Write-Host "Downloading cloudflared $Version from $DownloadUrl"
    Invoke-WebRequest -Uri $DownloadUrl -OutFile $Temporary -UseBasicParsing

    $ActualHash = (Get-FileHash -LiteralPath $Temporary -Algorithm SHA256).Hash
    if ($ActualHash -ne $ExpectedSha256) {
        throw "SHA-256 mismatch for downloaded cloudflared: expected $ExpectedSha256, got $ActualHash"
    }

    Move-Item -Force -LiteralPath $Temporary -Destination $Destination
} finally {
    if (Test-Path -LiteralPath $Temporary) {
        Remove-Item -Force -LiteralPath $Temporary
    }
}

Write-Host "Prepared cloudflared $Version at $Destination (SHA-256 $ExpectedSha256)"
Write-Host "License: $License"
