# Бэкапы TreeQL

## Уровень 0 — «прямо сейчас» (offline copy)
> **Если `treeql` не в PATH** (локальная разработка, не после `E7`-деплоя):
> используйте полный путь `.\target\debug\treeql.exe` или `.\target\release\treeql.exe`.
> Пример: `.\target\release\treeql.exe --db data.db --dump -o backup.sql`.
> Аналогично `treeqld` → `.\target\release\treeqld.exe --db data.db`.

Остановить `treeqld`, скопировать `data.db` + `data.wal` (если есть):

```powershell
Stop-Process -Name treeqld -Force -ErrorAction SilentlyContinue
$stamp = Get-Date -Format "yyyyMMdd_HHmmss"
Copy-Item data.db  "backups/data_$stamp.db"
Copy-Item data.wal "backups/data_$stamp.wal" -ErrorAction SilentlyContinue