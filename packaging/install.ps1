param(
    [string]$Version = "latest",
    [string]$InstallDir = "$env:LOCALAPPDATA\conduit\bin"
)

$ErrorActionPreference = "Stop"

$Repo = "zensMI/conduit"
$Target = "x86_64-pc-windows-msvc"
$Archive = "conduit-$Target.zip"

if ($Version -eq "latest") {
    $BaseUrl = "https://github.com/$Repo/releases/latest/download"
} else {
    $Tag = if ($Version.StartsWith("v")) { $Version } else { "v$Version" }
    $BaseUrl = "https://github.com/$Repo/releases/download/$Tag"
}

$TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("conduit-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $TempDir -Force | Out-Null

try {
    $ArchivePath = Join-Path $TempDir $Archive
    $ChecksumsPath = Join-Path $TempDir "checksums.txt"

    Write-Host "[conduit-install] Downloading $Archive ($Version)..."
    Invoke-WebRequest -Uri "$BaseUrl/$Archive" -OutFile $ArchivePath -UseBasicParsing

    try {
        Invoke-WebRequest -Uri "$BaseUrl/checksums.txt" -OutFile $ChecksumsPath -UseBasicParsing
        $ExpectedLine = Get-Content $ChecksumsPath | Where-Object { $_ -match "\s+\*?$([regex]::Escape($Archive))$" } | Select-Object -First 1
        if ($ExpectedLine) {
            $ExpectedHash = ($ExpectedLine -split "\s+")[0].ToLowerInvariant()
            $ActualHash = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($ExpectedHash -ne $ActualHash) {
                throw "Checksum mismatch for $Archive (expected $ExpectedHash, got $ActualHash)"
            }
            Write-Host "[conduit-install] SHA-256 checksum verified."
        }
    } catch {
        if ($_.Exception.Message -like "Checksum mismatch*") {
            throw
        }
        Write-Warning "Skipping checksum verification (checksums.txt unavailable)."
    }

    Expand-Archive -Path $ArchivePath -DestinationPath $TempDir -Force
    $ExeSource = Join-Path $TempDir "conduit.exe"
    if (-not (Test-Path $ExeSource)) {
        throw "Archive did not contain conduit.exe"
    }

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    $ExeDest = Join-Path $InstallDir "conduit.exe"
    Copy-Item -Path $ExeSource -Destination $ExeDest -Force

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $PathParts = if ($UserPath) { $UserPath -split ";" } else { @() }
    if ($PathParts -notcontains $InstallDir) {
        $NewPath = if ($UserPath) { "$UserPath;$InstallDir" } else { $InstallDir }
        [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
        $env:Path = "$env:Path;$InstallDir"
        Write-Host "[conduit-install] Added $InstallDir to user PATH."
    }

    Write-Host "[conduit-install] Installed conduit.exe to $ExeDest"
    & $ExeDest --version
} finally {
    if (Test-Path $TempDir) {
        Remove-Item -Path $TempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
