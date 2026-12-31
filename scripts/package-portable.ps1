param(
    [string]$Version = "0.9.1",
    [string]$Tag = "",
    [string]$OutputDirectory = "artifacts\releases"
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$release = Join-Path $root "target\release"
$releaseLabel = if ([string]::IsNullOrWhiteSpace($Tag)) { $Version } else { "$Version-$Tag" }
$name = "NewZip-$releaseLabel-windows-x64"
$stage = Join-Path $root ".work\package-$name"
$output = Join-Path $root $OutputDirectory
$zip = Join-Path $output "$name.zip"
$hashFile = Join-Path $output "$name.sha256.txt"

foreach ($file in @("newzip-gui.exe", "newzip.exe", "newzip-sfx.exe", "newzip-game.exe", "7z.exe", "7z.dll")) {
    $path = Join-Path $release $file
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        throw "缺少 Release 文件：$path"
    }
}

if (Test-Path -LiteralPath $stage) {
    cmd /c "rmdir /s /q `"$stage`"" | Out-Null
}
New-Item -ItemType Directory -Path (Join-Path $stage "vendor\7zip") -Force | Out-Null
New-Item -ItemType Directory -Path $output -Force | Out-Null

Copy-Item -LiteralPath @(
    (Join-Path $release "newzip-gui.exe"),
    (Join-Path $release "newzip.exe"),
    (Join-Path $release "newzip-sfx.exe"),
    (Join-Path $release "newzip-game.exe"),
    (Join-Path $release "7z.exe"),
    (Join-Path $release "7z.dll")
) -Destination $stage -Force
Copy-Item -LiteralPath "vendor\7zip\License.txt", "vendor\7zip\readme.txt" -Destination (Join-Path $stage "vendor\7zip") -Force
Copy-Item -LiteralPath "README.md" -Destination $stage -Force

@"
NewZip $Version 便携版

1. 解压整个文件夹，保持里面的文件结构不变。
2. 双击 newzip-gui.exe 启动桌面程序。
3. 7z.exe 和 7z.dll 需要与程序放在一起，用于读取 7Z 和 RAR。
4. 命令行工具是 newzip.exe。自解压前缀是 newzip-sfx.exe，游戏助手是 newzip-game.exe。
5. 首次使用建议先打开设置，按需注册文件关联。
6. 这是便携版，不会自动安装到系统。压缩包内的 EXE 只应在你信任来源时运行。

许可文件位于 vendor/7zip/。完整使用说明请参阅项目 README。
"@ | Set-Content -LiteralPath (Join-Path $stage "启动说明.txt") -Encoding UTF8

if (Test-Path -LiteralPath $zip) {
    cmd /c "del /q `"$zip`"" | Out-Null
}
Compress-Archive -Path (Join-Path $stage "*") -DestinationPath $zip -CompressionLevel Optimal
$hash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash
"$hash  $name.zip" | Set-Content -LiteralPath $hashFile -Encoding ASCII

Write-Output "便携包：$zip"
Write-Output "SHA-256：$hash"

