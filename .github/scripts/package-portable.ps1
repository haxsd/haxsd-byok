# 生成绿色免安装 zip：主程序 + WebView2Loader + 便携标记 + 说明/许可证。
# 只在 Windows 上运行；发布工作流与本地发布前验证共用这一份脚本。
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Version,
    [string]$Configuration = "release"
)

$ErrorActionPreference = "Stop"

$repositoryRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$binaryDirectory = Join-Path $repositoryRoot "target/$Configuration"
$binary = Join-Path $binaryDirectory "haxsd-byok-desktop.exe"
# 与 Tauri bundle 使用同一个签入的 Loader；不依赖构建目录里是否恰好留了副本。
$webviewLoader = Join-Path $repositoryRoot "apps/desktop/src-tauri/webview2/WebView2Loader.dll"
$stage = Join-Path $repositoryRoot "target/portable-stage"
$archive = Join-Path $repositoryRoot "target/haxsd-byok-$Version-windows-x64-portable.zip"

foreach ($required in @($binary, $webviewLoader, (Join-Path $repositoryRoot "LICENSE"), (Join-Path $repositoryRoot "THIRD_PARTY_NOTICES.md"), (Join-Path $repositoryRoot ".github/portable/README.txt"))) {
    if (-not (Test-Path -LiteralPath $required -PathType Leaf)) {
        throw "portable bundle input is missing: $required"
    }
}
if ($Version -notmatch '^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$') {
    throw "invalid semantic version: $Version"
}

if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
if (Test-Path -LiteralPath $archive) { Remove-Item -LiteralPath $archive -Force }
New-Item -ItemType Directory -Path $stage -Force | Out-Null

Copy-Item -LiteralPath $binary -Destination (Join-Path $stage "haxsd-byok-desktop.exe")
Copy-Item -LiteralPath $webviewLoader -Destination (Join-Path $stage "WebView2Loader.dll")
Copy-Item -LiteralPath (Join-Path $repositoryRoot "LICENSE") -Destination (Join-Path $stage "LICENSE")
Copy-Item -LiteralPath (Join-Path $repositoryRoot "THIRD_PARTY_NOTICES.md") -Destination (Join-Path $stage "THIRD_PARTY_NOTICES.md")
Copy-Item -LiteralPath (Join-Path $repositoryRoot ".github/portable/README.txt") -Destination (Join-Path $stage "README.txt")
# 内容不重要，文件存在就是便携模式开关；必须随包发布。
New-Item -ItemType File -Path (Join-Path $stage "portable.flag") | Out-Null

Add-Type -AssemblyName System.IO.Compression.FileSystem
[System.IO.Compression.ZipFile]::CreateFromDirectory($stage, $archive, [System.IO.Compression.CompressionLevel]::Optimal, $false)

# 发布资产缺一件就会让“绿色版”变成一个不能启动的 exe；打包后自校验。
$expectedEntries = @(
    "haxsd-byok-desktop.exe",
    "WebView2Loader.dll",
    "portable.flag",
    "README.txt",
    "LICENSE",
    "THIRD_PARTY_NOTICES.md"
)
$zip = [System.IO.Compression.ZipFile]::OpenRead($archive)
try {
    $entries = @($zip.Entries | ForEach-Object { $_.FullName })
} finally {
    $zip.Dispose()
}
foreach ($entry in $expectedEntries) {
    if ($entries -notcontains $entry) {
        throw "portable archive is missing $entry"
    }
}
if ($entries -contains "data/" -or $entries -contains "data") {
    throw "portable archive must not ship a data directory"
}

$hash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash
Write-Host "portable archive: $archive"
Write-Host "portable sha256: $hash"
