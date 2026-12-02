param(
    [switch]$Online
)

$ErrorActionPreference = 'Stop'
$project = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$tools = Join-Path (Split-Path $project -Parent) '.tools'
$tauri = Join-Path $project 'src-tauri'
$android = Join-Path $tauri 'gen\android'
$ndk = Join-Path $tools 'android-ndk\android-ndk-r27'
$ndkBin = Join-Path $ndk 'toolchains\llvm\prebuilt\windows-x86_64\bin'
$sdkTools = Join-Path $tools 'android-sdk\build-tools\35.0.0'
$cargoSo = Join-Path $tauri 'target\aarch64-linux-android\debug\liblampa_desktop_lib.so'
$jniSo = Join-Path $android 'app\src\main\jniLibs\arm64-v8a\liblampa_desktop_lib.so'
$apk = Join-Path $android 'app\build\outputs\apk\arm64\debug\app-arm64-debug.apk'

$env:CARGO_HOME = Join-Path $tools 'cargo'
$env:RUSTUP_HOME = Join-Path $tools 'rustup'
$env:GRADLE_USER_HOME = Join-Path $tools 'gradle'
$env:ANDROID_USER_HOME = Join-Path $tools 'home\.android'
$env:ANDROID_HOME = Join-Path $tools 'android-sdk'
$env:ANDROID_NDK_HOME = $ndk
$env:JAVA_HOME = Join-Path $tools 'jdk21\jdk-21.0.13.1+2'
$env:TEMP = Join-Path $tools 'tmp'
$env:TMP = $env:TEMP
$env:CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER = Join-Path $ndkBin 'aarch64-linux-android24-clang.cmd'
$env:PATH = (Join-Path $tools 'tmp\android-yarn-shim') + ';' + $ndkBin + ';' +
    (Join-Path $env:CARGO_HOME 'bin') + ';' + (Join-Path $env:JAVA_HOME 'bin') + ';' + $env:PATH

$rustFlags = Join-Path $tauri '.cargo\config.toml'
if (!(Test-Path -LiteralPath $rustFlags)) {
    throw 'Android 16 KiB ELF linker settings are missing from src-tauri/.cargo/config.toml'
}

$offlineArgs = @()
if (!$Online) { $offlineArgs = @('--offline') }
Push-Location $tauri
try {
    & cargo build --lib --target aarch64-linux-android @offlineArgs
    if ($LASTEXITCODE -ne 0) { throw "ARM64 Rust build failed ($LASTEXITCODE)" }
}
finally { Pop-Location }

$elf = & (Join-Path $ndkBin 'llvm-readelf.exe') -lW $cargoSo
if ($LASTEXITCODE -ne 0) { throw 'Cannot inspect Rust ELF' }
$loads = @($elf | Where-Object { $_ -match '^\s*LOAD\s' })
if ($loads.Count -lt 2 -or @($loads | Where-Object { $_ -notmatch '0x4000\s*$' }).Count) {
    throw 'Rust ELF is not aligned for Android 16 KiB memory pages'
}

New-Item -ItemType Directory -Force -Path (Split-Path $jniSo -Parent) | Out-Null
Copy-Item -LiteralPath $cargoSo -Destination $jniSo -Force
if ((Get-FileHash $cargoSo -Algorithm SHA256).Hash -ne (Get-FileHash $jniSo -Algorithm SHA256).Hash) {
    throw 'Rust JNI copy SHA-256 mismatch'
}

Push-Location $android
try {
    & '.\gradlew.bat' :android-player:testDebugUnitTest :app:testArm64DebugUnitTest :app:assembleArm64Debug -x :app:rustBuildArm64Debug @offlineArgs --console=plain
    if ($LASTEXITCODE -ne 0) { throw "Android Gradle build failed ($LASTEXITCODE)" }
}
finally { Pop-Location }

& (Join-Path $sdkTools 'apksigner.bat') verify --verbose $apk
if ($LASTEXITCODE -ne 0) { throw 'APK signing verification failed' }
& (Join-Path $sdkTools 'zipalign.exe') -c -P 16 4 $apk
if ($LASTEXITCODE -ne 0) { throw 'APK 16 KiB alignment verification failed' }

Write-Output "Built and verified: $apk"
Write-Output "SHA-256: $((Get-FileHash $apk -Algorithm SHA256).Hash)"
Write-Output 'Installation is deliberately separate; this script never changes a connected Android device.'
