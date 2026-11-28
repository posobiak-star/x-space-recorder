# Builds the Windows release: tests, the app and the command-line recorder, a checked yt-dlp, and the ZIP.
#
#   .\rust\build-release.ps1                      # newest yt-dlp nightly
#   .\rust\build-release.ps1 -YtDlpTag 2026.10.29.232701
#   .\rust\build-release.ps1 -SkipTests
param(
    [string]$YtDlpTag = "latest",
    [switch]$SkipTests
)

$ErrorActionPreference = 'Stop'
$RustDir = $PSScriptRoot
$Root = Split-Path $RustDir
$Version = (Select-String -Path (Join-Path $RustDir 'app\Cargo.toml') -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
$Name = "X-Space-Recorder-$Version-Windows"
$ReleaseDir = Join-Path $Root 'release'
$Package = Join-Path $ReleaseDir $Name

function Invoke-Checked([string]$What, [scriptblock]$Command) {
    & $Command
    if ($LASTEXITCODE -ne 0) { throw "$What に失敗しました（終了コード $LASTEXITCODE）。" }
}

Push-Location $RustDir
try {
    if (-not $SkipTests) {
        Invoke-Checked 'テスト' { cargo test --workspace --release }
    }
    Invoke-Checked 'ビルド' { cargo build --release -p x-space-recorder-app -p x-space-recorder }
} finally {
    Pop-Location
}

# yt-dlp: the nightly build, checked against the SHA-256 list published with the same release.
$base = if ($YtDlpTag -eq 'latest') {
    'https://github.com/yt-dlp/yt-dlp-nightly-builds/releases/latest/download'
} else {
    "https://github.com/yt-dlp/yt-dlp-nightly-builds/releases/download/$YtDlpTag"
}
$Download = Join-Path $RustDir 'target\yt-dlp-download'
New-Item -ItemType Directory -Force $Download | Out-Null
Invoke-WebRequest -UseBasicParsing -Uri "$base/yt-dlp.exe" -OutFile (Join-Path $Download 'yt-dlp.exe')
Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA2-256SUMS" -OutFile (Join-Path $Download 'SHA2-256SUMS')
$expected = (Get-Content (Join-Path $Download 'SHA2-256SUMS') | Where-Object { $_ -match '\s\*?yt-dlp\.exe$' } | ForEach-Object { ($_ -split '\s+')[0] }) | Select-Object -First 1
$actual = (Get-FileHash -Algorithm SHA256 (Join-Path $Download 'yt-dlp.exe')).Hash
if (-not $expected -or $expected -ne $actual) {
    throw "yt-dlp.exe のハッシュが公開値と一致しません（公開値: $expected、実際: $actual）。"
}
$YtDlpVersion = & (Join-Path $Download 'yt-dlp.exe') --version
Write-Host "yt-dlp $YtDlpVersion（SHA-256 一致）"

# The package: one folder, kept together, so the app finds yt-dlp and the plugin beside it.
if (Test-Path $Package) { Remove-Item -Recurse -Force $Package }
New-Item -ItemType Directory -Force $Package | Out-Null
Copy-Item (Join-Path $RustDir 'target\release\x-space-recorder-app.exe') (Join-Path $Package 'X Space Recorder.exe')
Copy-Item (Join-Path $RustDir 'target\release\x-space-recorder.exe') (Join-Path $Package 'x-space-recorder-cli.exe')
Copy-Item (Join-Path $Download 'yt-dlp.exe') $Package
Copy-Item -Recurse (Join-Path $Root 'ytdlp_plugins') (Join-Path $Package 'ytdlp_plugins')
Get-ChildItem (Join-Path $Package 'ytdlp_plugins') -Recurse -Directory -Filter '__pycache__' | Remove-Item -Recurse -Force
foreach ($file in 'README.md', 'LICENSE', 'SECURITY.md', 'THIRD_PARTY_NOTICES.md', '配布版の使い方.txt') {
    Copy-Item (Join-Path $Root $file) $Package
}
Set-Content -Encoding ascii -Path (Join-Path $Package 'yt-dlp-version.txt') -Value "yt-dlp $YtDlpVersion`r`nSHA-256 $actual"

$Zip = Join-Path $ReleaseDir "$Name.zip"
Compress-Archive -Path (Join-Path $Package '*') -DestinationPath $Zip -CompressionLevel Optimal -Force
$hash = (Get-FileHash -Algorithm SHA256 $Zip).Hash
Set-Content -Encoding ascii -Path "$Zip.sha256.txt" -Value "$hash  $Name.zip"
Write-Host ("作成しました: {0}（{1:N1} MB）" -f $Zip, ((Get-Item $Zip).Length / 1MB))
