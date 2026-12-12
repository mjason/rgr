# Windows PowerShell installer for rgr (x86_64-pc-windows-msvc).
#
# Usage:
#   irm https://raw.githubusercontent.com/mjason/rgr/main/scripts/install.ps1 | iex
#   $env:RGR_VERSION = "v0.1.0"; irm https://raw.githubusercontent.com/mjason/rgr/main/scripts/install.ps1 | iex

$ErrorActionPreference = "Stop"

$Repo = if ($env:RGR_REPO) { $env:RGR_REPO } else { "mjason/rgr" }
$InstallDir = if ($env:RGR_INSTALL_DIR) { $env:RGR_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "rgr\bin" }
$Version = if ($env:RGR_VERSION) { $env:RGR_VERSION } else { "latest" }
$Target = "x86_64-pc-windows-msvc"

if ([System.Environment]::Is64BitOperatingSystem -eq $false) {
    throw "Unsupported Windows architecture: 64-bit Windows is required."
}

if ($Version -eq "latest") {
    $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers @{ "User-Agent" = "rgr-installer" }
    $Tag = $release.tag_name
} else {
    $Tag = $Version
}

if (-not $Tag) {
    throw "Could not determine release tag for $Repo."
}

$Archive = "rgr-$Tag-$Target.zip"
$BaseUrl = "https://github.com/$Repo/releases/download/$Tag"
$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("rgr-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $TmpDir -Force | Out-Null

try {
    $ArchivePath = Join-Path $TmpDir $Archive
    Write-Host "[rgr-install] Downloading rgr $Tag ($Target)..."
    Invoke-WebRequest -Uri "$BaseUrl/$Archive" -OutFile $ArchivePath -UseBasicParsing

    $SumsPath = Join-Path $TmpDir "SHA256SUMS.txt"
    try {
        Invoke-WebRequest -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $SumsPath -UseBasicParsing
        $match = Select-String -Path $SumsPath -Pattern ([regex]::Escape($Archive) + "$") | Select-Object -First 1
        if ($match) {
            $expected = ($match.Line -split "\s+")[0].ToLowerInvariant()
            $actual = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($actual -ne $expected) {
                throw "Checksum mismatch for ${Archive}: expected $expected, got $actual"
            }
            Write-Host "[rgr-install] SHA256 checksum verified."
        }
    } catch {
        Write-Warning "[rgr-install] Could not verify SHA256SUMS.txt: $_"
    }

    Expand-Archive -Path $ArchivePath -DestinationPath $TmpDir -Force
    $Bin = Get-ChildItem -Path $TmpDir -Filter "rgr.exe" -Recurse | Select-Object -First 1
    if (-not $Bin) {
        throw "Archive did not contain rgr.exe"
    }

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    $Dest = Join-Path $InstallDir "rgr.exe"
    Copy-Item -Path $Bin.FullName -Destination $Dest -Force
    Write-Host "[rgr-install] Installed rgr.exe to $Dest"

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $PathParts = if ($UserPath) { $UserPath -split ";" } else { @() }
    if ($PathParts -notcontains $InstallDir) {
        $NewPath = if ($UserPath) { "$UserPath;$InstallDir" } else { $InstallDir }
        [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
        $env:Path = "$env:Path;$InstallDir"
        Write-Host "[rgr-install] Added $InstallDir to your User PATH (restart terminal if needed)."
    }

    & $Dest --version
    Write-Host "[rgr-install] Quick start: cd your-project; rgr init; rgr"
} finally {
    Remove-Item -Path $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
}
