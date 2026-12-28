# Build treeql-<version>-windows-x86_64.zip
# Usage: .\scripts\build-zip.ps1
$ErrorActionPreference = "Stop"

cd $PSScriptRoot\..
$version = (Select-String -Path "crates\cli\Cargo.toml" -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
Write-Host "Building treeql $version for Windows (x86_64)"

# 1. Release build
cargo build --release -p treeql-server -p treeql-cli

# 2. Stage
$stage = "dist\windows-$version"
Remove-Item -Recurse -Force $stage -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $stage | Out-Null

Copy-Item "target\release\treeqld.exe" $stage
Copy-Item "target\release\treeql.exe" $stage
Copy-Item "scripts\windows\*" $stage

# 3. Zip
$zipName = "treeql-$version-windows-x86_64.zip"
$zipPath = "dist\$zipName"
Remove-Item -Force $zipPath -ErrorAction SilentlyContinue
Compress-Archive -Path "$stage\*" -DestinationPath $zipPath -Force

Write-Host ""
Write-Host "Built: dist\$zipName"
Get-Item $zipPath | Select-Object Name, Length