param(
    [string]$YtDlpPath = "",
    [string]$FfmpegPath = "",
    [string]$FfprobePath = "",
    [string]$DenoPath = "",
    [string]$DenoVersion = "v2.9.3",
    [string]$DenoSha256 = "60343461ac5fe3a31f4ef12667f2946bb852e20655c8610aeb7e751e87f7df3a",
    [string]$YtDlpVersion = "2026.07.04",
    [string]$ToolsSourceDir = "",
    [switch]$SkipZip,
    [switch]$FetchStandaloneYtDlp,
    [switch]$FetchDeno
)

$ErrorActionPreference = "Stop"

function Resolve-RequiredBinary {
    param(
        [string]$Name,
        [string]$ExplicitPath,
        [string]$VendorRelative,
        [string]$ToolsDir
    )

    if ($ExplicitPath) {
        if (-not (Test-Path -LiteralPath $ExplicitPath -PathType Leaf)) {
            throw "Required binary '$Name' not found at explicit path: $ExplicitPath"
        }
        return (Resolve-Path -LiteralPath $ExplicitPath).Path
    }

    if ($ToolsDir) {
        $fromTools = Join-Path $ToolsDir $Name
        if (Test-Path -LiteralPath $fromTools -PathType Leaf) {
            return (Resolve-Path -LiteralPath $fromTools).Path
        }
    }

    $vendorPath = Join-Path $RepoRoot $VendorRelative
    if (Test-Path -LiteralPath $vendorPath -PathType Leaf) {
        return (Resolve-Path -LiteralPath $vendorPath).Path
    }

    $commandName = [System.IO.Path]::GetFileNameWithoutExtension($Name)
    $cmd = Get-Command $commandName -ErrorAction SilentlyContinue
    if ($null -eq $cmd) {
        $cmd = Get-Command $Name -ErrorAction SilentlyContinue
    }
    if ($null -ne $cmd -and $cmd.Source -and (Test-Path -LiteralPath $cmd.Source -PathType Leaf)) {
        return $cmd.Source
    }

    throw "Required binary '$Name' was not found. Provide an explicit path, place it under vendor\bin\, or ensure it is on PATH."
}

function Resolve-FfmpegSiblingLicense {
    param([string]$FfmpegExe)

    $dir = Split-Path -Parent $FfmpegExe
    $candidates = @(
        (Join-Path $dir "LICENSE"),
        (Join-Path $dir "LICENSE.txt"),
        (Join-Path (Split-Path -Parent $dir) "LICENSE"),
        (Join-Path (Split-Path -Parent $dir) "LICENSE.txt")
    )
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            return $candidate
        }
    }
    return $null
}

function Get-FileSha256 {
    param([string]$Path)
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Get-ToolVersionLine {
    param(
        [string]$Exe,
        [string]$Arg
    )
    $output = & $Exe $Arg 2>&1 | Out-String
    $line = ($output -split "`r?`n" | Where-Object { $_.Trim() -ne "" } | Select-Object -First 1)
    if (-not $line) { return "(version unavailable)" }
    return $line.Trim()
}

$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
Set-Location $RepoRoot

if ($FetchStandaloneYtDlp) {
    if (-not $YtDlpVersion) {
        throw "FetchStandaloneYtDlp requires -YtDlpVersion (pinned). Refusing silent 'latest'."
    }
    $vendorBin = Join-Path $RepoRoot "vendor\bin"
    New-Item -ItemType Directory -Force -Path $vendorBin | Out-Null
    $target = Join-Path $vendorBin "yt-dlp.exe"
    $url = "https://github.com/yt-dlp/yt-dlp/releases/download/$YtDlpVersion/yt-dlp.exe"
    Write-Host "==> Fetching pinned yt-dlp.exe $YtDlpVersion"
    Write-Host "    $url"
    Invoke-WebRequest -Uri $url -OutFile $target -UseBasicParsing
    $YtDlpPath = $target
}

if ($FetchDeno) {
    if (-not $DenoVersion -or -not $DenoSha256) {
        throw "FetchDeno requires a pinned -DenoVersion and -DenoSha256."
    }
    $vendorBin = Join-Path $RepoRoot "vendor\bin"
    $vendorDeno = Join-Path $RepoRoot "vendor\deno"
    New-Item -ItemType Directory -Force -Path $vendorBin, $vendorDeno | Out-Null
    $archive = Join-Path $vendorDeno "deno-x86_64-pc-windows-msvc.zip"
    $url = "https://github.com/denoland/deno/releases/download/$DenoVersion/deno-x86_64-pc-windows-msvc.zip"
    Write-Host "==> Fetching pinned Deno $DenoVersion"
    Invoke-WebRequest -Uri $url -OutFile $archive -UseBasicParsing
    $actual = Get-FileSha256 $archive
    if ($actual -ne $DenoSha256.ToLowerInvariant()) {
        throw "Deno archive SHA-256 mismatch: expected $DenoSha256 got $actual"
    }
    Expand-Archive -LiteralPath $archive -DestinationPath $vendorDeno -Force
    $downloadedDeno = Join-Path $vendorDeno "deno.exe"
    $cachedDeno = Join-Path $vendorBin "deno.exe"
    Copy-Item -LiteralPath $downloadedDeno -Destination $cachedDeno -Force
    $DenoPath = $cachedDeno
}

Write-Host "==> cargo build --release"
cargo build --release
if ($LASTEXITCODE -ne 0) {
    throw "cargo build --release failed with exit code $LASTEXITCODE"
}

$releaseExe = Join-Path $RepoRoot "target\release\auto_download_ytb_playlist.exe"
if (-not (Test-Path -LiteralPath $releaseExe -PathType Leaf)) {
    throw "Release binary missing: $releaseExe"
}

# Prefer real FFmpeg binaries over Chocolatey shims when resolving from PATH.
if (-not $FfmpegPath) {
    $chocoFfmpeg = "C:\ProgramData\chocolatey\lib\ffmpeg\tools\ffmpeg\bin\ffmpeg.exe"
    if (Test-Path -LiteralPath $chocoFfmpeg -PathType Leaf) {
        $FfmpegPath = $chocoFfmpeg
    }
}
if (-not $FfprobePath) {
    $chocoFfprobe = "C:\ProgramData\chocolatey\lib\ffmpeg\tools\ffmpeg\bin\ffprobe.exe"
    if (Test-Path -LiteralPath $chocoFfprobe -PathType Leaf) {
        $FfprobePath = $chocoFfprobe
    }
}

$ytDlp = Resolve-RequiredBinary -Name "yt-dlp.exe" -ExplicitPath $YtDlpPath -VendorRelative "vendor\bin\yt-dlp.exe" -ToolsDir $ToolsSourceDir
$ytSize = (Get-Item -LiteralPath $ytDlp).Length
if ($ytSize -lt 1MB) {
    Write-Warning @"
yt-dlp.exe at $ytDlp is only $ytSize bytes.
The pip/Python launcher is not portable. Prefer the official standalone
Windows build from https://github.com/yt-dlp/yt-dlp/releases (often >10 MB).
"@
}
$ffmpeg = Resolve-RequiredBinary -Name "ffmpeg.exe" -ExplicitPath $FfmpegPath -VendorRelative "vendor\bin\ffmpeg.exe" -ToolsDir $ToolsSourceDir
$ffprobe = Resolve-RequiredBinary -Name "ffprobe.exe" -ExplicitPath $FfprobePath -VendorRelative "vendor\bin\ffprobe.exe" -ToolsDir $ToolsSourceDir
$deno = Resolve-RequiredBinary -Name "deno.exe" -ExplicitPath $DenoPath -VendorRelative "vendor\bin\deno.exe" -ToolsDir $ToolsSourceDir

$platformLabel = "windows-x86_64"
$distRoot = Join-Path $RepoRoot "dist"
$portableDir = Join-Path $distRoot "auto-download-portable"
$namedDir = Join-Path $distRoot "auto-download-$platformLabel"
if (Test-Path -LiteralPath $portableDir) {
    Remove-Item -LiteralPath $portableDir -Recurse -Force
}
if (Test-Path -LiteralPath $namedDir) {
    Remove-Item -LiteralPath $namedDir -Recurse -Force
}
New-Item -ItemType Directory -Path $portableDir | Out-Null
New-Item -ItemType Directory -Path (Join-Path $portableDir "licenses") | Out-Null

Copy-Item -LiteralPath $releaseExe -Destination (Join-Path $portableDir "auto_download_ytb_playlist.exe") -Force
Copy-Item -LiteralPath $ytDlp -Destination (Join-Path $portableDir "yt-dlp.exe") -Force
Copy-Item -LiteralPath $ffmpeg -Destination (Join-Path $portableDir "ffmpeg.exe") -Force
Copy-Item -LiteralPath $ffprobe -Destination (Join-Path $portableDir "ffprobe.exe") -Force
Copy-Item -LiteralPath $deno -Destination (Join-Path $portableDir "deno.exe") -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot "portable\README.txt") -Destination (Join-Path $portableDir "README.txt") -Force
Copy-Item -Path (Join-Path $RepoRoot "portable\licenses\*") -Destination (Join-Path $portableDir "licenses") -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot "LICENSE") -Destination (Join-Path $portableDir "licenses\PROJECT-LICENSE") -Force

$ffmpegLicense = Resolve-FfmpegSiblingLicense -FfmpegExe $ffmpeg
$ffmpegLicenseStatus = "MISSING - FFmpeg LICENSE not found beside the source binary"
if ($ffmpegLicense) {
    Copy-Item -LiteralPath $ffmpegLicense -Destination (Join-Path $portableDir "licenses\FFMPEG-LICENSE") -Force
    Remove-Item -LiteralPath (Join-Path $portableDir "licenses\MISSING.txt") -Force -ErrorAction SilentlyContinue
    Write-Host "Copied FFmpeg LICENSE from $ffmpegLicense"
    $ffmpegLicenseStatus = "Included as licenses/FFMPEG-LICENSE (copied from $ffmpegLicense)"
} else {
    throw "FFmpeg LICENSE file not found next to $ffmpeg; refusing to create an incomplete redistributable package"
}

$packagedYt = Join-Path $portableDir "yt-dlp.exe"
$packagedFf = Join-Path $portableDir "ffmpeg.exe"
$packagedFp = Join-Path $portableDir "ffprobe.exe"
$packagedApp = Join-Path $portableDir "auto_download_ytb_playlist.exe"
$packagedDeno = Join-Path $portableDir "deno.exe"

Write-Host "==> Verifying packaged binaries"
& $packagedYt --version | Out-Host
& $packagedFf -version | Select-Object -First 5 | Out-Host
& $packagedFp -version | Select-Object -First 3 | Out-Host
& $packagedDeno --version | Select-Object -First 1 | Out-Host

$ytVersion = Get-ToolVersionLine -Exe $packagedYt -Arg "--version"
$ffVersion = Get-ToolVersionLine -Exe $packagedFf -Arg "-version"
$fpVersion = Get-ToolVersionLine -Exe $packagedFp -Arg "-version"
$denoVersion = Get-ToolVersionLine -Exe $packagedDeno -Arg "--version"
if ($denoVersion -notmatch '^deno\s+(\d+)\.(\d+)\.(\d+)') {
    throw "Unable to parse packaged Deno version: $denoVersion"
}
$parsedDenoVersion = [version]::new([int]$Matches[1], [int]$Matches[2], [int]$Matches[3])
if ($parsedDenoVersion -lt [version]'2.3.0') {
    throw "Packaged Deno $parsedDenoVersion is too old; version 2.3.0 or newer is required"
}
$ffFull = & $packagedFf -version 2>&1 | Out-String
$ffConfig = ($ffFull -split "`r?`n" | Where-Object { $_ -match "configuration:" } | Select-Object -First 1)
if (-not $ffConfig) { $ffConfig = "(configuration line unavailable)" }

$retrieved = Get-Date -Format "yyyy-MM-dd"
$thirdParty = @"
THIRD_PARTY_VERSIONS
====================
Platform / arch : $platformLabel
Packaged on     : $retrieved

auto_download_ytb_playlist
  path     : auto_download_ytb_playlist.exe
  SHA-256  : $(Get-FileSha256 $packagedApp)

yt-dlp
  version  : $ytVersion
  source   : $ytDlp
  path     : yt-dlp.exe
  SHA-256  : $(Get-FileSha256 $packagedYt)
  pinned fetch version (if used): $YtDlpVersion
  license  : licenses/yt-dlp.txt (Unlicense summary)

FFmpeg
  version  : $ffVersion
  source   : $ffmpeg
  path     : ffmpeg.exe
  SHA-256  : $(Get-FileSha256 $packagedFf)
  config   : $ffConfig
  license  : $ffmpegLicenseStatus

ffprobe
  version  : $fpVersion
  source   : $ffprobe
  path     : ffprobe.exe
  SHA-256  : $(Get-FileSha256 $packagedFp)

Deno
  version  : $denoVersion
  pinned fetch version (if used): $DenoVersion
  source   : $deno
  path     : deno.exe
  SHA-256  : $(Get-FileSha256 $packagedDeno)
  license  : licenses/DENO-LICENSE (MIT)
"@
Set-Content -LiteralPath (Join-Path $portableDir "THIRD_PARTY_VERSIONS.txt") -Value $thirdParty -Encoding UTF8

Copy-Item -LiteralPath $portableDir -Destination $namedDir -Recurse -Force

Write-Host ""
Write-Host "==> Portable tree"
Get-ChildItem -LiteralPath $portableDir -Recurse | ForEach-Object {
    $rel = $_.FullName.Substring($portableDir.Length).TrimStart('\')
    if ($_.PSIsContainer) {
        Write-Host ("  {0}\" -f $rel)
    } else {
        Write-Host ("  {0}  ({1:N0} bytes)" -f $rel, $_.Length)
    }
}

$legacyZip = Join-Path $distRoot "auto-download-portable.zip"
$namedZip = Join-Path $distRoot "auto-download-$platformLabel.zip"
if (-not $SkipZip) {
    foreach ($zipPath in @($legacyZip, $namedZip)) {
        if (Test-Path -LiteralPath $zipPath) {
            Remove-Item -LiteralPath $zipPath -Force
        }
    }
    Compress-Archive -Path $portableDir -DestinationPath $legacyZip -Force
    Compress-Archive -Path $namedDir -DestinationPath $namedZip -Force
    Write-Host ""
    Write-Host ("ZIP: {0} ({1:N0} bytes)" -f $legacyZip, (Get-Item $legacyZip).Length)
    Write-Host ("ZIP: {0} ({1:N0} bytes)" -f $namedZip, (Get-Item $namedZip).Length)
}

$total = (Get-ChildItem -LiteralPath $portableDir -Recurse -File | Measure-Object Length -Sum).Sum
Write-Host ""
Write-Host ("Portable folder size: {0:N0} bytes" -f $total)
Write-Host "Done: $portableDir"
Write-Host "Also: $namedDir"
