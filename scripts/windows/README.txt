TreeQL for Windows (x64)
========================

Requirements:
  - Windows 10/11 (x64)
  - NSSM (https://nssm.cc/download) — put nssm.exe in this folder

Install as Windows service:
  install-service.bat

Uninstall:
  uninstall-service.bat

Run manually (without service):
  treeqld.exe --db data.db --http 127.0.0.1:8081
  treeql.exe --db data.db

HTTP API:
  GET  http://127.0.0.1:8081/health
  POST http://127.0.0.1:8081/query     {"sql": "SELECT * FROM users"}

CLI:
  treeql.exe --db data.db -e "SELECT * FROM users ORDER BY id"
  treeql.exe --db data.db --dump -o backup.sql
  treeql.exe --db data.db -f backup.sql

Notes:
  - Data: data.db + data.wal in this folder.
  - Logs: treeqld.log / treeqld.err.log (after service install).
  - Port: 8081 (edit install-service.bat to change).