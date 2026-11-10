<#
.SYNOPSIS
    Создание релизного тега и (опционально) GitHub Release.

.DESCRIPTION
    1. Проверяет, что версия не зарелизована.
    2. Собирает релизный бинарник (`cargo build --release`).
    3. Создаёт аннотированный тег и пушит его.
    4. Если установлен `gh` — создаёт GitHub Release с прикреплённым .exe.

.EXAMPLE
    .\release.ps1 "0.1.0"
#>
param(
    [Parameter(Mandatory = $true, Position = 0)]
    [string]$Version
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path ".git")) {
    Write-Host "ERROR: запустите скрипт из корня репозитория" -ForegroundColor Red
    exit 1
}

$tag = "v$Version"

# Проверка: тег ещё не существует
$existing = git tag -l $tag
if ($existing) {
    Write-Host "ERROR: тег $tag уже существует." -ForegroundColor Red
    exit 1
}

# Проверить, что версия в Cargo.toml совпадает с тегом
$cliVersion = (Select-String -Path "crates\cli\Cargo.toml" -Pattern '^version\s*=\s*"([^"]+)"').Matches.Groups[1].Value
if ($cliVersion -ne $Version) {
    Write-Host "ERROR: Cargo.toml has version '$cliVersion', but releasing '$Version'." -ForegroundColor Red
    Write-Host "Update crates/cli/Cargo.toml and crates/storage/Cargo.toml to '$Version' first." -ForegroundColor Yellow
    exit 1
}

# 1. Сборка
Write-Host "`n[1/3] Сборка релиза..." -ForegroundColor Cyan
cargo build --release
if ($LASTEXITCODE -ne 0) {
    Write-Host "ERROR: сборка не удалась." -ForegroundColor Red
    exit 1
}

# 2. Тег
Write-Host "`n[2/3] Создание тега $tag..." -ForegroundColor Cyan
git tag -a $tag -m "Release $tag"
git push origin $tag
if ($LASTEXITCODE -ne 0) {
    Write-Host "ERROR: пуш тега не удался." -ForegroundColor Red
    exit 1
}

# 3. GitHub Release (если gh установлен)
$gh = Get-Command gh -ErrorAction SilentlyContinue
if ($gh) {
    Write-Host "`n[3/3] Создание GitHub Release..." -ForegroundColor Cyan
    gh release create $tag "target\release\treeql.exe" `
        --title "$tag" `
        --notes "См. CHANGELOG.md — раздел [$Version]"
} else {
    Write-Host "`n[3/3] GitHub CLI (gh) не установлен — пропущено." -ForegroundColor Yellow
    Write-Host "Создайте релиз вручную: https://github.com/ВАШ_ЛОГИН/treeql/releases/new?tag=$tag" -ForegroundColor Yellow
}

Write-Host "`nГОТОВО: релиз $tag создан." -ForegroundColor Green