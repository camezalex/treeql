<#
.SYNOPSIS
    Коммит с проверкой тестов и пушем.

.DESCRIPTION
    1. Прогоняет `cargo test`. Если тесты красные — коммит отменяется.
    2. Показывает `git status --short` для подтверждения.
    3. Делает git add + commit + push.

.EXAMPLE
    .\commit.ps1 "feat(sql): агрегатные функции COUNT, SUM, AVG"
    .\commit.ps1 "fix(btree): исправлен split при переполнении" -SkipTests
    .\commit.ps1 "wip: эксперимент" -NoPush
#>
param(
    [Parameter(Mandatory = $true, Position = 0)]
    [string]$Message,

    [switch]$SkipTests,
    [switch]$NoPush
)

$ErrorActionPreference = "Stop"

# Проверка: мы в корне git-репозитория
if (-not (Test-Path ".git")) {
    Write-Host "ERROR: запустите скрипт из корня репозитория (где находится .git)" -ForegroundColor Red
    exit 1
}

# 1. Тесты
if (-not $SkipTests) {
    Write-Host "`n[1/4] Запуск тестов..." -ForegroundColor Cyan
    cargo test --quiet
    if ($LASTEXITCODE -ne 0) {
        Write-Host "`nERROR: тесты упали — коммит отменён." -ForegroundColor Red
        Write-Host "Исправьте код или запустите с -SkipTests, если это осознанно." -ForegroundColor Yellow
        exit 1
    }
    Write-Host "OK: все тесты прошли." -ForegroundColor Green
} else {
    Write-Host "`n[1/4] Тесты пропущены (-SkipTests)." -ForegroundColor Yellow
}

# 2. Status
Write-Host "`n[2/4] Файлы для коммита:" -ForegroundColor Cyan
git status --short
if ($LASTEXITCODE -ne 0) {
    Write-Host "ERROR: git status не удался" -ForegroundColor Red
    exit 1
}

# Проверка, что есть что коммитить
$status = git status --porcelain
if ([string]::IsNullOrWhiteSpace($status)) {
    Write-Host "`nНечего коммитить — рабочее дерево чисто." -ForegroundColor Yellow
    exit 0
}

# 3. Commit
Write-Host "`n[3/4] Коммит: $Message" -ForegroundColor Cyan
git add -A
git commit -m $Message
if ($LASTEXITCODE -ne 0) {
    Write-Host "ERROR: коммит не удался" -ForegroundColor Red
    exit 1
}

# 4. Push
if (-not $NoPush) {
    Write-Host "`n[4/4] Пуш на GitHub..." -ForegroundColor Cyan
    git push
    if ($LASTEXITCODE -ne 0) {
        Write-Host "WARN: пуш не удался. Коммит сделан локально." -ForegroundColor Yellow
        Write-Host "Проверьте интернет / авторизацию: git push" -ForegroundColor Yellow
        exit 1
    }
} else {
    Write-Host "`n[4/4] Пуш пропущен (-NoPush)." -ForegroundColor Yellow
}

Write-Host "`nГОТОВО: закоммичено и запушено." -ForegroundColor Green