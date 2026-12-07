param(
    [switch]$IncludeInstaller,
    [switch]$DebugBuild
)

$ErrorActionPreference = "Stop"

$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..\..")
$OutDir = Join-Path $RepoRoot "dist\windows"
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

Push-Location $RepoRoot
try {
    Write-Host "[Miryn] Building frontend bundle..."
    pnpm --dir apps/desktop build
    if ($LASTEXITCODE -ne 0) { throw "Frontend build failed" }

    if ($DebugBuild) {
        Write-Host "[Miryn] Building debug desktop binary..."
        pnpm --dir apps/desktop tauri build --debug --no-bundle
        if ($LASTEXITCODE -ne 0) { throw "Tauri debug build failed" }
        $SrcExe = Join-Path $RepoRoot "target\debug\miryn-desktop.exe"
    } elseif ($IncludeInstaller) {
        Write-Host "[Miryn] Building release portable + MSI/NSIS installer..."
        pnpm --dir apps/desktop tauri build
        if ($LASTEXITCODE -ne 0) { throw "Tauri release build failed" }
        $SrcExe = Join-Path $RepoRoot "target\release\miryn-desktop.exe"
    } else {
        Write-Host "[Miryn] Building release zero-driver portable binary..."
        pnpm --dir apps/desktop tauri build --no-bundle
        if ($LASTEXITCODE -ne 0) { throw "Tauri portable release build failed" }
        $SrcExe = Join-Path $RepoRoot "target\release\miryn-desktop.exe"
    }

    if (!(Test-Path $SrcExe)) {
        throw "Expected desktop binary not found at $SrcExe"
    }

    $PortableExe = Join-Path $OutDir "Miryn-portable.exe"
    Copy-Item -LiteralPath $SrcExe -Destination $PortableExe -Force

    $TierCandidates = @(
        (Join-Path $RepoRoot "target\release\easytier-core.exe"),
        (Join-Path $RepoRoot "target\debug\easytier-core.exe")
    )
    if ($env:MIRYN_EASYTIER_BIN) {
        if (Test-Path -LiteralPath $env:MIRYN_EASYTIER_BIN -PathType Container) {
            $TierCandidates += Join-Path $env:MIRYN_EASYTIER_BIN "easytier-core.exe"
        } else {
            $TierCandidates += $env:MIRYN_EASYTIER_BIN
        }
    }
    $TierCandidates += @(Get-Command "easytier-core.exe" -CommandType Application -All -ErrorAction SilentlyContinue |
        Select-Object -ExpandProperty Source)
    $TierCore = $TierCandidates | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } |
        Select-Object -First 1
    if ($TierCore) {
        $TierDir = Split-Path -Parent (Resolve-Path -LiteralPath $TierCore).Path
        Copy-Item -LiteralPath $TierCore -Destination (Join-Path $OutDir "easytier-core.exe") -Force
        foreach ($RuntimeFile in @("Packet.dll", "wintun.dll", "WinDivert64.sys")) {
            $RuntimePath = Join-Path $TierDir $RuntimeFile
            if (Test-Path -LiteralPath $RuntimePath -PathType Leaf) {
                Copy-Item -LiteralPath $RuntimePath -Destination $OutDir -Force
            }
        }
    } else {
        Write-Warning "EasyTier rooms require easytier-core.exe. Place it and its runtime files beside Miryn-portable.exe in $OutDir, or set MIRYN_EASYTIER_BIN and rebuild."
    }
    Write-Host "[Miryn] Portable package ready: $PortableExe"
}
finally {
    Pop-Location
}
