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
$sdkTools = Join-Path $tools 'android-sdk\build-tools\36.0.0'
$cargoSo = Join-Path $tauri 'target\aarch64-linux-android\release\liblampa_desktop_lib.so'
$jniSo = Join-Path $android 'app\src\main\jniLibs\arm64-v8a\liblampa_desktop_lib.so'
$apk = Join-Path $android 'app\build\outputs\apk\arm64\release\app-arm64-release.apk'
$maxApkBytes = [int64]30000000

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

function Assert-Elf16K {
    param([string]$Path)
    $elf = & (Join-Path $ndkBin 'llvm-readelf.exe') -lW $Path
    if ($LASTEXITCODE -ne 0) { throw "Cannot inspect ELF: $Path" }
    $loads = @($elf | Where-Object { $_ -match '^\s*LOAD\s' })
    if ($loads.Count -lt 2 -or @($loads | Where-Object { $_ -notmatch '0x4000\s*$' }).Count) {
        throw "ELF is not aligned for Android 16 KiB memory pages: $Path"
    }
    $sections = & (Join-Path $ndkBin 'llvm-readelf.exe') -SW $Path
    if ($LASTEXITCODE -ne 0) { throw "Cannot inspect ELF sections: $Path" }
    if ($sections -match '\.(debug_|zdebug_)') {
        throw "ELF contains debug symbols: $Path"
    }
}

$offlineArgs = @()
if (!$Online) { $offlineArgs = @('--offline') }
Push-Location $tauri
try {
    & cargo build --lib --target aarch64-linux-android --release @offlineArgs
    if ($LASTEXITCODE -ne 0) { throw "ARM64 Rust release build failed ($LASTEXITCODE)" }
}
finally { Pop-Location }

Assert-Elf16K $cargoSo

New-Item -ItemType Directory -Force -Path (Split-Path $jniSo -Parent) | Out-Null
Copy-Item -LiteralPath $cargoSo -Destination $jniSo -Force
if ((Get-FileHash $cargoSo -Algorithm SHA256).Hash -ne (Get-FileHash $jniSo -Algorithm SHA256).Hash) {
    throw 'Rust JNI copy SHA-256 mismatch'
}

Push-Location $android
try {
    & '.\gradlew.bat' :android-player:testDebugUnitTest :app:testArm64DebugUnitTest :app:assembleArm64Release -x :app:rustBuildArm64Release @offlineArgs --console=plain
    if ($LASTEXITCODE -ne 0) { throw "Android Gradle release build failed ($LASTEXITCODE)" }
}
finally { Pop-Location }

if (!(Test-Path -LiteralPath $apk)) { throw "Signed release APK was not produced: $apk" }

$apkLength = (Get-Item -LiteralPath $apk).Length
if ($apkLength -gt $maxApkBytes) {
    throw "Release APK exceeds 30 MB: $apkLength bytes"
}

$signatureOutput = & (Join-Path $sdkTools 'apksigner.bat') verify --verbose $apk 2>&1
$signatureOutput | Write-Output
if ($LASTEXITCODE -ne 0) { throw 'APK signing verification failed' }
if (!($signatureOutput -match 'Verified using v2 scheme \(APK Signature Scheme v2\): true')) {
    throw 'APK Signature Scheme v2 verification failed'
}
& (Join-Path $sdkTools 'zipalign.exe') -c -P 16 4 $apk
if ($LASTEXITCODE -ne 0) { throw 'APK 16 KiB alignment verification failed' }

Add-Type -AssemblyName System.IO.Compression.FileSystem
$inspectDir = Join-Path $env:TEMP ('lampa-release-apk-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $inspectDir | Out-Null
try {
    $zip = [System.IO.Compression.ZipFile]::OpenRead($apk)
    try {
        $nativeEntries = @($zip.Entries | Where-Object { $_.FullName -like 'lib/*.so' })
        if ($nativeEntries.Count -eq 0) { throw 'Release APK contains no native libraries' }
        if (@($nativeEntries | Where-Object { $_.FullName -notlike 'lib/arm64-v8a/*.so' }).Count) {
            throw 'Release APK contains native libraries for an unexpected ABI'
        }
        foreach ($entry in $nativeEntries) {
            $relative = $entry.FullName.Substring(4)
            $destination = Join-Path $inspectDir $relative
            New-Item -ItemType Directory -Force -Path (Split-Path $destination -Parent) | Out-Null
            [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $destination, $true)
            Assert-Elf16K $destination
        }
    }
    finally { $zip.Dispose() }
}
finally { Remove-Item -LiteralPath $inspectDir -Recurse -Force }

Write-Output "Built and verified: $apk"
Write-Output "Size: $apkLength bytes ($([math]::Round($apkLength / 1MB, 3)) MiB)"
Write-Output "SHA-256: $((Get-FileHash $apk -Algorithm SHA256).Hash)"
Write-Output 'Signing uses the existing local Android debug key; installation is deliberately separate.'
