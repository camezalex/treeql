# TreeQL

[![Tests](https://img.shields.io/badge/tests-256-brightgreen)](#status)
[![Version](https://img.shields.io/badge/version-0.9.1-blue)](https://github.com/camezalex/treeql/releases)
[![License](https://img.shields.io/badge/license-AGPL--3.0-blue)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.75%2B-orange)](https://www.rust-lang.org)

**Реляционная СУБД на Rust — от страницы на диске до HTTP API для FastAPI.**

Учебный, но по-настоящему работающий проект: B-tree, WAL, MVCC, SQL, TCP+JSON, HTTP API, Python-клиент.

---

## Содержание

- [Быстрый старт](#быстрый-старт)
- [Что умеет](#что-умеет)
- [Архитектура](#архитектура)
- [Установка](#установка)
- [HTTP API](#http-api)
- [Python-клиент](#python-клиент)
- [CLI](#cli)
- [Бэкапы](#бэкапы)
- [Статус](#статус)
- [Стек](#стек)
- [Лицензия](#лицензия)

---

## Быстрый старт

```bash
# Ubuntu/Debian (amd64 или arm64)
sudo dpkg -i treeql_0.9.1_amd64.deb
sudo systemctl start treeqld
curl http://127.0.0.1:8081/health
# → {"status":"ok"}

# SQL через HTTP
curl -X POST http://127.0.0.1:8081/query \
  -H "Content-Type: application/json" \
  -d '{"sql":"CREATE TABLE users (id INTEGER AUTOINCREMENT, name TEXT)"}'
