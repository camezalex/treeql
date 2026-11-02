# Changelog

Все значимые изменения проекта TreeQL.

Формат основан на [Keep a Changelog](https://keepachangelog.com/ru/1.1.0/),
проект придерживается [Semantic Versioning](https://semver.org/lang/ru/).

## [Unreleased]

### Fixed
- `.gitignore`: паттерн `*.wal` — файлы WAL любой базы больше не коммитятся
- CLI: мета-команды принимают хвостовую `;` (`.schema users;`)
- CLI: пустые statements после `;` игнорируются (`INSERT ...;;` не падает)

### Added
- `INSERT` / `UPDATE` / `DELETE` обновляют **все** индексы таблицы:
  - INSERT добавляет `row_id` в список по ключу
  - DELETE убирает `row_id` (и удаляет ключ, если список пуст)
  - UPDATE обрабатывает смену значения колонки: убирает из старого ключа, добавляет в новый
- Публичные методы `Database::get_from_btree` / `delete_from_btree` для SQL-слоя

### Fixed
- Индексы больше не «отстают» от данных после первой операции записи

### Known Issues
- `EXPLAIN`: Sort/Filter/SeqScan печатаются на одном уровне (косметика; будет исправлено при добавлении `IndexScan`)
- `WHERE` ещё не использует индексы — поиск всегда `SeqScan`

### Added
- `CREATE INDEX <name> ON <table> (<column>)` — индекс B-tree по INTEGER-колонке (v1: равенство, без UNIQUE)
- `DROP INDEX <name>`
- `IndexMeta` в каталоге таблицы; `.schema <name>` показывает индексы
- Обратная совместимость: старые файлы `treeql.db` (без индексов) читаются корректно

### Added
- `EXPLAIN <stmt>` — печать плана выполнения запроса без его выполнения
  - Поддержка SELECT (Project → Sort → Filter → SeqScan, агрегаты), INSERT, UPDATE, DELETE, CREATE TABLE, DROP TABLE
  - Проверка существования таблицы до построения плана
  - Защита от вложенного `EXPLAIN EXPLAIN ...`
- Многострочный SQL в REPL — ввод продолжается до `;` вне строковых литералов
- Мета-команда `.schema <name>` для просмотра схемы таблицы

### Fixed
- `target/` больше не отслеживается Git (правило `/target/` в `.gitignore`); сборка больше не попадает в коммиты

### Added
- Заготовка для `EXPLAIN` (планировщик запросов)

## [0.1.0] — 2026-11-01

Первый рабочий релиз: учебная реляционная СУБД на Rust.

### Added

**Storage engine:**
- `Page`: фиксированный блок 4 KiB с заголовком, CRC32-checksum и валидацией
- `FilePager`: чтение/запись/аллокация страниц с fsync-точкой durability
- `Wal`: журнал операций (Begin/Update/Commit/Abort) с CRC-валидацией записей
- `recover()`: воспроизведение закоммиченных транзакций после краха, откат незакоммиченных
- `BufferPool`: LRU-кэш с pin/unpin, интеграция WAL-first (страница не пишется на диск, пока запись не в WAL)
- `BTree`: B+ tree с insert/get/scan/delete, split при переполнении
- `Database`: superblock (страница 0), каталог таблиц, CRUD строк

**SQL:**
- Лексер: ключевые слова, идентификаторы, числа, строки с экранированием `''`
- Парсер: AST для CREATE TABLE, DROP TABLE, INSERT, SELECT, UPDATE, DELETE
- Исполнитель: WHERE-фильтрация, ORDER BY (ASC/DESC), проекция колонок
- Агрегаты: COUNT, SUM, AVG, MIN, MAX (без GROUP BY)
- Типы: INTEGER (U64), TEXT

**CLI:**
- REPL с многострочным SQL (накопление до `;` вне строковых литералов)
- Мета-команды: `.help`, `.tables`, `.schema <name>`, `.quit`
- Неинтерактивный режим: `treeql -e "SELECT * FROM users"`
- Печать результатов ASCII-таблицей

**Тесты:**
- 80 тестов: unit (page, pager, wal, buffer pool, btree, database, sql) + integration (cli)
- Покрытие гарантий: durability после commit, потеря незакоммиченных, WAL-recovery, torn write

### Известные ограничения

- Нет индексов по колонкам (WHERE — всегда полный scan)
- Нет MVCC (одна транзакция за раз)
- WAL не сжимается (нет checkpointing)
- `DROP TABLE` не освобождает страницы (page-free-list — TODO)
- NULL хранится как `0`/`""` (нет полной NULL-семантики)
- Нет GROUP BY, JOIN, UPDATE с выражениями
- Нет сетевого протокола (только локальный файл)
- Нет репликации, backup/restore

[Unreleased]: https://github.com/ВАШ_ЛОГИН/treeql/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/ВАШ_ЛОГИН/treeql/releases/tag/v0.1.0