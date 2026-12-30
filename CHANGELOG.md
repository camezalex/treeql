# Changelog

Все значимые изменения проекта TreeQL.

Формат основан на [Keep a Changelog](https://keepachangelog.com/ru/1.1.0/),
проект придерживается [Semantic Versioning](https://semver.org/lang/ru/).

## [Unreleased]

## [0.9.2] — 2026-12-30

### Fixed
- **Лексер: корректная UTF-8 в строковых литералах.**
  `'Алиса'` раньше сохранялось как `'Ð\u0090...'` (UTF-8 байты, прочитанные
  как Latin-1). Теперь UTF-8 читается правильно — кириллица, эмодзи, акценты
  во всех путях: HTTP `/query`, CLI `-f`, TCP.
- **HTTP: `Content-Type: application/json; charset=utf-8` в ответах.**
  PowerShell 5.1 `Invoke-WebRequest` теперь корректно декодирует кириллицу.

## [0.9.1] — 2026-12-12

Бэкапы: логический SQL-дамп и атомарное восстановление.

### Added

- **`treeql --db <db> --dump`** — логический дамп в SQL (CREATE TABLE / INSERT / CREATE INDEX).
  `AUTO_INCREMENT` пишется с явным `id` — при restore значения сохраняются.
- **`treeql --db <db> -f <file.sql>`** — атомарное восстановление.
  BEGIN → все стейтменты → COMMIT. При ошибке — откат, БД остаётся в исходном состоянии.
- **`-o / --output <file>`** — запись дампа в файл напрямую (UTF-8, обходит PowerShell `>` = UTF-16).
- **`docs/BACKUP.md`** — процедура бэкапов: offline copy, dump/restore, cron/Task Scheduler + off-site.

### Known Issues

- `--dump` / `-f` — только offline (локальный режим, не с `--connect`).
- TEXT-значения с `\n` внутри не поддерживаются в дампе (не экранируются).

## [0.9.0] — 2026-12-XX

HTTP API: TreeQL теперь доступен из FastAPI/браузера через `POST /query`.

### Added

- **HTTP-сервер в `treeqld`** (`tiny_http`), опционально — флаг `--http <addr:port>`.
  По умолчанию выключен, слушает `127.0.0.1:8080` (только localhost).
- **`GET /health`** → `{"status":"ok"}` — для health-check в FastAPI/orchestrator.
- **`POST /query`** — принимает `{"sql": "..."}`, вызывает тот же `execute()`, что и CLI.
  - Успех → `{"columns": [...], "rows": [[...]], "message": null|"..."}`
  - Ошибка SQL → HTTP 400, `{"error": "Execution: ..."}`
  - Невалидный JSON → HTTP 400, `{"error": "bad json: ..."}`
- **Формат `Value` в JSON** — как в TCP-протоколе: `{"U64": 42}`, `{"Text": "alice"}`,
  `{"I64": -1}`, `{"F64": 3.14}`, `{"Null": null}`.
- Зависимость `tiny_http = "0.12"` (синхронный, без tokio/hyper).

### Changed

- `treeqld` умеет работать в двух режимах одновременно: TCP (JSON-протокол, порт 5433)
  и HTTP (порт 8080), если указан `--http`.

### Known Issues

- Нет TLS на HTTP-порту — только localhost. Для интернета — nginx/FastAPI сверху.
- Нет auth на HTTP-порту (в отличие от TCP, где bcrypt). FastAPI сам решает, кому что можно.
- Нет CORS-заголовков — браузер не сможет обращаться напрямую к treeqld
  (и не должен: FastAPI на той же машине).
- `Value` в JSON — «обёрнутый» (`{"U64": 1}`), не плоский. Распаковка — на стороне клиента.
- JOIN (INNER/LEFT) не поддерживается.

## [0.8.0] — 2026-12-10

SQL-расширение «сайтовый минимум»: пагинация, INSERT (cols), AUTO_INCREMENT.

### Added

- **LIMIT / OFFSET** — пагинация: `SELECT * FROM t ORDER BY id LIMIT 10 OFFSET 20`.
  Любой порядок (`LIMIT n OFFSET m` или `OFFSET m LIMIT n`). Работает и с GROUP BY.
- **INSERT со списком колонок**: `INSERT INTO t (col1, col2) VALUES (v1, v2)`.
  Порядок колонок не важен. Валидация: неизвестные колонки, дубли, несоответствие
  числа values и колонок — ошибки.
- **AUTO_INCREMENT** (синоним `AUTOINCREMENT`): `CREATE TABLE t (id INTEGER AUTOINCREMENT, ...)`.
  При `INSERT` без явного id — генерируется `max(existing) + 1`.
  Если id задан явно (или `NULL`/не указан в column list) — работает как ожидается.
  Только на `INTEGER`, не более одной auto-колонки на таблицу.
- `Column.auto_increment` в схеме хранится обратно-совместимо (старые `.db`-файлы
  декодируются без потерь, флаг = `false`).

### Changed

- `Statement::Insert` теперь содержит `columns: Option<Vec<String>>`.
- `ColumnDef` теперь содержит `auto_increment: bool`.
- `Column::new(name, kind)` — как раньше (`auto_increment: false`).
  Для auto — `Column::new_with_auto(name, kind, true)`.

### Known Issues

- JOIN (INNER/LEFT) не поддерживается → v0.9.0.
- HTTP/REST API отсутствует → v0.9.0.
- `ORDER BY` принимает только имя колонки или алиас (не выражение).
- `.schema` не показывает `AUTOINCREMENT` (флаг в схеме есть, вывод — косметика).
- `AUTO_INCREMENT` — через `max+1` (O(N) scan). Для 10k+ строк — узкое место.

## [0.7.0] — 2026-12-10

SQL-расширение: арифметика, алиасы, GROUP BY/HAVING, LIMIT/OFFSET.

### Added
- Арифметика в SELECT и UPDATE: `+ - * /`, унарный минус
- Алиасы колонок и агрегатов: `SELECT price * qty AS total`
- ORDER BY по алиасу: `ORDER BY total DESC`
- GROUP BY (BTreeMap, стабильный порядок)
- HAVING: фильтр по группам и агрегатам
- LIMIT/OFFSET: пагинация
- EXPLAIN показывает `AS` для алиасов, `Project([expr AS name])`

### Known Issues
- JOIN не поддерживается (→ v0.8.0)
- ORDER BY принимает только имя колонки или алиас (не выражение)
- AUTO_INCREMENT не поддерживается (→ v0.9.0)
- HTTP/REST API отсутствует (→ v0.9.0)

## [0.6.0] — 2026-11-11

Клиент-серверная СУБД: сервер `treeqld`, JSON-протокол, удалённые клиенты, MVCC между ними.

### Added

**Сетевой протокол:**
- **Сервер `treeqld`** — TCP-listener на `127.0.0.1:5433` (настраивается через `--bind`). Держит `Arc<Mutex<Database>>`, обслуживает клиентов в потоках.
- **JSON-протокол построчно**: `sql`, `begin`, `commit`, `rollback`, `tables`, `schema`, `quit` — запросы; `ok`, `tables`, `schema`, `error`, `bye` — ответы.
- **Клиент `treeql --connect <addr:port>`** — удалённое подключение. REPL и `-e` работают через TCP. Локальный режим (`--db`) сохранён.
- **MVCC между клиентами**: snapshot isolation и write-write conflict работают при нескольких одновременных клиентах через один сервер.
- **Graceful shutdown** сервера (Ctrl+C): non-blocking accept + флаг `shutdown`; при shutdown — `db.flush()`, данные сохраняются.
- **Обработка разрывов**: при RST (Ctrl+C у клиента) `read_line` возвращает ошибку, цикл завершается, активная транзакция клиента **откатывается**.
- **Логирование** в stderr: `connect`, `quit`, `disconnect`, `disconnect (unclean)`, `aborted uncommitted txn`, `error`.

**Новые крейты:**
- `treeql-protocol` — типы `Request` / `Response` / `Value` (serde). Сериализация в JSON.
- `treeql-server` — бинарь `treeqld` + библиотека `treeql_server` (`handle_client`, `dispatch`, `run_sql`).

**Интеграционные тесты `treeql-server`:**
- `two_clients_share_committed_data` — данные, закоммиченные одним клиентом, видны другому
- `snapshot_isolation_across_clients` — открытая транзакция не видит параллельных коммитов
- `write_write_conflict_across_clients` — параллельный UPDATE одной строки → `WriteConflict`
- `rollback_on_client_disconnect` — разрыв клиента откатывает незавершённую транзакцию
- `tables_and_schema_via_protocol` — `.tables` / `.schema` через TCP

### Fixed

- **`executor.rs`: `Update` и `Delete` использовали `scan_rows` вместо `scan_rows_at`.** При параллельных транзакциях `WHERE` не совпадал (видна чужая версия), конфликт не детектился — молча «0 rows». Теперь `Update`/`Delete` читают через snapshot.
- **`release.ps1`**: проверка версии в `Cargo.toml` перед релизом (защита от `v0.5.0`, собранного из `0.4.0`).
- **`treeqld`**: принятые сокеты явно переводятся в blocking (Windows наследует non-blocking от listener → `os error 10035`).

### Known Issues

- Нет TLS, нет аутентификации — любой, кто подключился, имеет полный доступ. Только для localhost / доверенной сети.
- `Arc<Mutex<Database>>` сериализует запросы — не параллельная СУБД, но snapshot isolation работает (разные клиенты в разных транзакциях).
- Нет idle-timeout, нет лимита на размер запроса.
- `UPDATE` без арифметики в `SET` (`id = id + 1` не поддерживается).
- `EXPLAIN` внутри явной транзакции запрещён.
- `EXPLAIN`: Sort/Filter/SeqScan на одном уровне (косметика).
- `DROP TABLE` не освобождает страницы (page-free-list — TODO).
- NULL хранится как `0`/`""`.
- `GROUP BY`, `JOIN` не поддерживаются.
- Нет репликации, backup/restore.


## [0.5.0] — 2026-11-10

Явные транзакции в REPL: `BEGIN;`, `COMMIT;`, `ROLLBACK;`.

### Added

- **`BEGIN;` / `COMMIT;` / `ROLLBACK;` в REPL.** Транзакция открывается явно, все последующие SQL-команды выполняются в её контексте, пока не встретится `COMMIT` или `ROLLBACK`. При выходе из REPL незавершённая транзакция автоматически откатывается с предупреждением.
- `execute_parsed(db, stmt, &mut Option<TxnId>)` — публичный API: выполняет statement в контексте явной транзакции или авто-коммитит.
- `SqlError::Execution` с понятными сообщениями: `already in a transaction`, `no active transaction (use BEGIN first)`.
- `EXPLAIN` внутри явной транзакции запрещён (защита от путаницы с snapshot).

### Changed

- `Database` теперь экспортирует `TxnId` через `lib.rs` (для CLI).
- `Wal::append` (напоминание из 0.4.0): обновляет `committed`/`aborted` — без этого MVCC-snapshot пуст.

### Known Issues

- **Два процесса `treeql.exe` на одном файле не видят изменений друг друга** — каждый держит свой `BufferPool`/`Wal`/`committed`. Snapshot isolation и durability работают **внутри** одного процесса. Сетевое решение — в `v0.6.0`.
- `EXPLAIN` не работает внутри явной транзакции.
- `UPDATE` без арифметики в `SET` (`id = id + 1` не поддерживается).
- `EXPLAIN`: Sort/Filter/SeqScan на одном уровне (косметика).
- `DROP TABLE` не освобождает страницы (page-free-list — TODO).
- NULL хранится как `0`/`""`.
- `GROUP BY`, `JOIN` не поддерживаются.
- Нет репликации, backup/restore.


## [0.4.0] — 2026-11-10

MVCC: параллельные транзакции, snapshot isolation, `VACUUM`, write-write conflict.

### Added

**MVCC (Multi-Version Concurrency Control):**
- **Формат версий.** Строка хранится как цепочка версий `(created_txn, deleted_txn, data)` с magic-заголовком. `INSERT` создаёт версию, `UPDATE`/`DELETE` помечают старую как удалённую. Обратная совместимость: старые данные (без magic) читаются как одна версия.
- **Snapshot isolation.** Каждая транзакция получает снимок закоммиченных транзакций на момент `BEGIN`. `get_row_at`/`scan_rows_at` возвращают только версии, видимые этому снимку. Открытая транзакция видит свои изменения до `commit`, но не видит изменений других транзакций, даже если они уже закоммичены.
- **`VACUUM`** — удаление мёртвых версий, невидимых ни одному активному snapshot'у.
  Удаляются версии с `deleted_txn < oldest_active_txn`. Если цепочка пуста — `row_id` удаляется из B-tree.
- **Write-write conflict detection.** `update_row`/`delete_row` возвращают `WriteConflict`, если версия, видимая транзакции, уже была изменена другой транзакцией, закоммиченной после её `BEGIN`. Защита от «потерянного обновления» (lost update).
- Публичные методы `Database`: `get_row_at`, `scan_rows_at`, `vacuum`.

### Fixed

- **WAL: `append` обновляет `committed`/`aborted`.** Без этого snapshot isolation не видел транзакций, закоммиченных в текущей сессии — все чтения после первой записи возвращали пустые результаты.

### Known Issues

- REPL не поддерживает `BEGIN;`/`COMMIT;` — каждая команда = одна автозакрытая транзакция. Snapshot isolation и write-write conflict проверяются только тестами.
- `UPDATE` не поддерживает арифметику в `SET` (`id = id + 1` не работает; `id = 5` работает)
- `EXPLAIN`: Sort/Filter/SeqScan печатаются на одном уровне вместо вложенных (косметика)
- `DROP TABLE` не освобождает страницы (page-free-list — TODO)
- NULL хранится как `0`/`""` (нет полной NULL-семантики)
- `GROUP BY`, `JOIN` не поддерживаются
- Нет сетевого протокола (только локальный файл)
- Нет репликации, backup/restore


## [0.3.0] — 2026-11-06

_Планируется в v0.3.0: диапазонный `IndexScan` (`>`, `<`, `BETWEEN`), `UNIQUE`-индексы, индексы по `TEXT`, `EXPLAIN ANALYZE`, исправление форматирования плана._

## [0.2.0] — 2026-11-06

Индексы: `WHERE col = value` использует B-tree, `EXPLAIN` показывает `IndexScan`.

### Added

**Индексы:**
- `CREATE INDEX <name> ON <table> (<column>)` — B-tree по INTEGER-колонке (v1: равенство, без UNIQUE)
- `DROP INDEX <name>`
- `IndexMeta` в каталоге таблицы: `name`, `column`, `root` (корень B-tree)
- `.schema <name>` показывает список индексов таблицы
- **`WHERE column = literal` использует индекс (`IndexScan`), если он есть:**
  - чтение `row_id` из B-tree индекса, затем строк из таблицы
  - семантика сохраняется: WHERE-фильтр применяется и после IndexScan (защита от неполного индекса)
  - fallback на `SeqScan`, если WHERE не `col = literal`, индекса нет, или колонка не INTEGER
- `INSERT` / `UPDATE` / `DELETE` обновляют **все** индексы таблицы
- `EXPLAIN` показывает `IndexScan(index="name", condition="col = value")` вместо `Filter + SeqScan`

**API `Database` (для SQL-слоя):**
- `insert_into_btree`, `bulk_insert_btree`, `get_from_btree`, `delete_from_btree`
- `create_index_btree`, `add_index_meta`, `replace_table_meta`

**Обратная совместимость:**
- Старые `treeql.db` (без индексов) читаются корректно

### Changed
- `Database::insert_into_btree` возвращает **актуальный** root (может отличаться после split)
- `Database::insert_row` и `update_row` сохраняют новый root B-tree в каталог при split
- SQL-слой больше не обращается к приватному `pool` — только через публичные методы `Database`

### Fixed

- **B-tree: тихая потеря данных при split корня** (два места):
  - `Database::insert_row` / `update_row` не сохраняли новый root — после ~195-й вставки половина строк становилась недоступна для `scan`/`get` **без ошибки**. Регрессионные тесты: `many_rows_survive_root_split` (1000 строк), `many_updates_survive_root_split` (300 строк).
  - `CREATE INDEX` терял правую половину индекса при split корня — теперь строится через `bulk_insert_btree` за одно открытие B-tree.
- `.gitignore`: паттерн `*.wal` — файлы WAL любой базы больше не коммитятся
- CLI: мета-команды принимают хвостовую `;` (`.schema users;`)
- CLI: пустые statements после `;` игнорируются (`INSERT ...;;` не падает)

### Known Issues
- `EXPLAIN`: `Sort` / `Filter` / `SeqScan` печатаются на одном уровне вместо вложенных (косметика; исправление — в v0.3.0)
- Индексы только для `INTEGER` (U64) и только для `=`
- Нет MVCC (одна транзакция за раз)
- WAL не сжимается (нет checkpointing)
- Формат `IndexMeta` изменился (поле `unique`) — старые `verify.db` от 0.2.0 несовместимы

## [0.1.0] — 2026-11-01

Первый рабочий релиз: учебная реляционная СУБД на Rust.

### Added

- `CREATE UNIQUE INDEX <name> ON <table> (<column>)` — защита от дубликатов на уровне БД
- `EXPLAIN ANALYZE <stmt>` — реальный прогон + время выполнения
- `IndexScan` для диапазонов: `>`, `>=`, `<`, `<=`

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
- `EXPLAIN <stmt>` — печать плана выполнения без выполнения
- Типы: INTEGER (U64), TEXT

**CLI:**
- REPL с многострочным SQL (накопление до `;` вне строковых литералов)
- Мета-команды: `.help`, `.tables`, `.schema <name>`, `.quit`
- Неинтерактивный режим: `treeql -e "SELECT * FROM users"`
- Печать результатов ASCII-таблицей

**Инфраструктура:**
- `commit.ps1` — коммит с проверкой тестов и пушем
- `release.ps1` — сборка и тегирование релиза
- GitHub Actions CI (`cargo build` + `cargo test`)

### Известные ограничения

- Нет индексов по колонкам (WHERE — всегда полный scan) — **закрыто в 0.2.0**
- Нет MVCC (одна транзакция за раз)
- WAL не сжимается (нет checkpointing)
- `DROP TABLE` не освобождает страницы (page-free-list — TODO)
- NULL хранится как `0`/`""` (нет полной NULL-семантики)
- Нет GROUP BY, JOIN
- Нет сетевого протокола (только локальный файл)
- Нет репликации, backup/restore

[Unreleased]: https://github.com/camezalex/treeql/compare/v0.9.1...HEAD
[0.9.1]: https://github.com/camezalex/treeql/releases/tag/v0.9.1
[0.9.0]: https://github.com/camezalex/treeql/releases/tag/v0.9.0
[0.6.0]: https://github.com/camezalex/treeql/releases/tag/v0.6.0
[0.5.0]: https://github.com/camezalex/treeql/releases/tag/v0.5.0
[0.4.0]: https://github.com/camezalex/treeql/releases/tag/v0.4.0
[0.3.0]: https://github.com/camezalex/treeql/releases/tag/v0.3.0
[0.2.0]: https://github.com/camezalex/treeql/releases/tag/v0.2.0
[0.1.0]: https://github.com/camezalex/treeql/releases/tag/v0.1.0