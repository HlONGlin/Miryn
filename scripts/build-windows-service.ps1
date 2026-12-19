$ErrorActionPreference = 'Stop'
Push-Location (Split-Path -Parent $PSScriptRoot)
try {
    $nsis = Join-Path $env:LOCALAPPDATA 'tauri\NSIS\makensis.exe'
    if (!(Test-Path -LiteralPath $nsis)) { $nsis = (Get-Command makensis.exe).Source }
    $version = (Get-Content -Raw apps/desktop/package.json | ConvertFrom-Json).version
    $output = "dist/windows/Miryn-v$version-windows-x64-setup.exe"
    if (!(Select-String -LiteralPath apps/windows-service/installer.nsi -SimpleMatch (Split-Path -Leaf $output))) {
        throw 'Update installer.nsi to match the desktop version first.'
    }
    New-Item -ItemType Directory -Force -Path dist/windows | Out-Null
    pnpm.cmd --dir apps/desktop tauri build --no-bundle
    if ($LASTEXITCODE -ne 0 -or (Get-Item target/release/miryn-desktop.exe).VersionInfo.ProductVersion -ne $version) {
        throw 'Desktop build or version check failed.'
    }
    cargo build --release -p miryn-host --bin miryn-service
    if ($LASTEXITCODE -ne 0) { throw 'MirynService build failed.' }
    $service = (Resolve-Path target/release/miryn-service.exe).Path
    $test = Start-Process -FilePath $service -ArgumentList '--self-test' -Wait -PassThru -WindowStyle Hidden
    if ($test.ExitCode -ne 0) { throw 'MirynService self-test failed.' }
    & $nsis /V2 apps\windows-service\installer.nsi
    if ($LASTEXITCODE -ne 0) { throw 'Installer build failed.' }
    Get-FileHash -LiteralPath $output
} finally {
    Pop-Location
}
