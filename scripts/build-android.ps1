[CmdletBinding()]
param(
    [string]$AndroidSdk = (Join-Path $env:LOCALAPPDATA 'Android\Sdk'),
    [string]$NdkVersion = '28.2.13676358',
    [string]$JavaHome = 'C:\tool\java\jdk-21.0.6',
    [string]$CargoTargetDir = (Join-Path $env:TEMP 'miryn-android-target'),
    [string]$SigningProfileDir = 'E:\bulid\Miryn-signing-20261207',
    [string]$EasyTierVersion = 'v2.6.4'
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot -Parent
$desktop = Join-Path $repo 'apps\desktop'
$android = Join-Path $desktop 'src-tauri\gen\android'
$env:ANDROID_HOME = $AndroidSdk
$env:NDK_HOME = Join-Path $AndroidSdk "ndk\$NdkVersion"
$env:JAVA_HOME = $JavaHome
$env:CARGO_TARGET_DIR = $CargoTargetDir
foreach ($path in @($env:ANDROID_HOME, $env:NDK_HOME, $env:JAVA_HOME)) {
    if (-not (Test-Path -LiteralPath $path -PathType Container)) { throw "Missing toolchain directory $path" }
}
if ($CargoTargetDir -cmatch '[^\x20-\x7e]') { throw 'Use an ASCII-only CargoTargetDir with the Windows NDK linker.' }

function Unescape-JavaProperty([string]$value) {
    return ($value -replace '\\\\', '\' -replace '\\:', ':' -replace '\\=', '=')
}

$expectedCertificate = '4d74fb5e24ee3f647e33fbebd9b0cb44040b61d5b9bd58a4b247696a4734fb17'
$apksigner = Get-ChildItem -LiteralPath (Join-Path $AndroidSdk 'build-tools') -Directory |
    Sort-Object Name -Descending |
    ForEach-Object { Join-Path $_.FullName 'apksigner.bat' } |
    Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } |
    Select-Object -First 1
if (-not $apksigner) { throw 'Android SDK build-tools apksigner.bat is required.' }

$mode = 'release'
$buildArgs = @('android', 'build', '--apk', '--target', 'aarch64', '--split-per-abi')

try {
    $propsFile = Join-Path $SigningProfileDir 'signing.local.properties'
    if (-not (Test-Path -LiteralPath $propsFile -PathType Leaf)) {
        throw "Required Frostmark signing profile not found: $propsFile. Generate or restore E:\bulid\Miryn-signing-20261207 before building."
    }
    $props = @{}
    foreach ($line in Get-Content -LiteralPath $propsFile -Encoding UTF8) {
        $trimmed = $line.Trim()
        if (-not $trimmed -or $trimmed.StartsWith('#') -or $trimmed.StartsWith('!')) { continue }
        $idx = $trimmed.IndexOf('=')
        if ($idx -gt 0) {
            $k = $trimmed.Substring(0, $idx).Trim()
            $v = Unescape-JavaProperty ($trimmed.Substring($idx + 1).Trim())
            $props[$k] = $v
        }
    }
    $resolvedStore = $props['storeFile']
    if (-not $resolvedStore -or -not (Test-Path -LiteralPath $resolvedStore -PathType Leaf)) {
        $fallbackStore = Join-Path $SigningProfileDir 'release-key.jks'
        if (Test-Path -LiteralPath $fallbackStore -PathType Leaf) {
            $resolvedStore = $fallbackStore
        } else {
            throw "Keystore file not found in signing profile: $SigningProfileDir"
        }
    }
    if (-not $props['keyAlias'] -or -not $props['storePassword'] -or -not $props['keyPassword']) {
        throw "Incomplete signing.local.properties in $SigningProfileDir"
    }
    $env:MIRYN_ANDROID_KEYSTORE = (Resolve-Path -LiteralPath $resolvedStore).Path
    $env:MIRYN_ANDROID_KEY_ALIAS = $props['keyAlias']
    $env:MIRYN_ANDROID_STORE_PASSWORD = $props['storePassword']
    $env:MIRYN_ANDROID_KEY_PASSWORD = $props['keyPassword']
    Write-Output "Using Frostmark signing profile: $SigningProfileDir"

    # Stage static ARM64 easytier-core as libeasytier_core.so so Android 10+ W^X allows executing it.
    $jniArm64 = Join-Path $android 'app\src\main\jniLibs\arm64-v8a'
    New-Item -ItemType Directory -Force -Path $jniArm64 | Out-Null
    $easytierDest = Join-Path $jniArm64 'libeasytier_core.so'
    $easytierCacheDir = Join-Path $env:TEMP "miryn-android-easytier-$EasyTierVersion"
    $easytierCachedBin = Join-Path $easytierCacheDir 'easytier-linux-aarch64\easytier-core'
    if (-not (Test-Path -LiteralPath $easytierCachedBin -PathType Leaf)) {
        New-Item -ItemType Directory -Force -Path $easytierCacheDir | Out-Null
        $zipPath = Join-Path $easytierCacheDir "easytier-linux-aarch64-$EasyTierVersion.zip"
        $downloadUrl = "https://github.com/EasyTier/EasyTier/releases/download/$EasyTierVersion/easytier-linux-aarch64-$EasyTierVersion.zip"
        Write-Output "Downloading EasyTier ARM64 ($EasyTierVersion)..."
        Invoke-WebRequest -Uri $downloadUrl -OutFile $zipPath -UseBasicParsing
        Expand-Archive -Force -LiteralPath $zipPath -DestinationPath $easytierCacheDir
    }
    if (-not (Test-Path -LiteralPath $easytierCachedBin -PathType Leaf)) {
        throw "Failed to stage ARM64 easytier-core binary at $easytierCachedBin"
    }
    Copy-Item -LiteralPath $easytierCachedBin -Destination $easytierDest -Force
    Write-Output "Staged Android EasyTier binary: $easytierDest"

    $output = Join-Path $android "app\build\outputs\apk\arm64\$mode"
    $expectedApk = Join-Path $output "app-arm64-$mode.apk"
    # Force a fresh ZIP so Gradle incremental packaging does not retain old native-library padding.
    if (Test-Path -LiteralPath $expectedApk -PathType Leaf) {
        Remove-Item -LiteralPath $expectedApk
    }
    Push-Location -LiteralPath $desktop
    try {
        if (Get-Command cargo-tauri -ErrorAction SilentlyContinue) {
            & cargo tauri @buildArgs
        } else {
            & npm exec -- tauri @buildArgs
        }
        if ($LASTEXITCODE -ne 0) { throw "Tauri Android build failed ($LASTEXITCODE)" }
    } finally {
        Pop-Location
    }
    $apk = Get-ChildItem -LiteralPath $output -Filter '*.apk' -File | Sort-Object LastWriteTime -Descending | Select-Object -First 1
    if (-not $apk) { throw "No arm64 APK in $output" }
    $dist = Join-Path $repo 'dist\android'
    New-Item -ItemType Directory -Force -Path $dist | Out-Null
    $destination = Join-Path $dist 'Miryn-android-arm64.apk'
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $archive = [System.IO.Compression.ZipFile]::OpenRead($apk.FullName)
    try {
        $libraries = @($archive.Entries | Where-Object { $_.FullName -like 'lib/*.so' })
        if (-not ($libraries.FullName -contains 'lib/arm64-v8a/libmiryn_desktop_lib.so') -or
            -not ($libraries.FullName -contains 'lib/arm64-v8a/libeasytier_core.so') -or
            ($libraries | Where-Object { $_.FullName -notlike 'lib/arm64-v8a/*' })) {
            throw 'The APK does not contain an ARM64-only Miryn runtime with bundled libeasytier_core.so.'
        }
    } finally {
        $archive.Dispose()
    }
    $verification = & $apksigner verify --print-certs $apk.FullName
    if ($LASTEXITCODE -ne 0) { throw 'Release APK signature verification failed.' }
    $certificates = @($verification | Select-String '^Signer #\d+ certificate SHA-256 digest: ([0-9a-fA-F]{64})$')
    if ($certificates.Count -ne 1 -or $certificates[0].Matches[0].Groups[1].Value -ne $expectedCertificate) {
        throw 'Release APK does not match the Frostmark signing certificate.'
    }
    Copy-Item -LiteralPath $apk.FullName -Destination $destination -Force
    Write-Output "Verified Frostmark certificate SHA-256: $expectedCertificate"
    $size = (Get-Item -LiteralPath $destination).Length
    $sha = (Get-FileHash -LiteralPath $destination -Algorithm SHA256).Hash
    Write-Output "APK: $destination"
    Write-Output "Mode: $mode"
    Write-Output "Bytes: $size"
    Write-Output "SHA-256: $sha"
} finally {
    Remove-Item Env:MIRYN_ANDROID_KEYSTORE, Env:MIRYN_ANDROID_KEY_ALIAS -ErrorAction SilentlyContinue
    Remove-Item Env:MIRYN_ANDROID_STORE_PASSWORD, Env:MIRYN_ANDROID_KEY_PASSWORD -ErrorAction SilentlyContinue
}
