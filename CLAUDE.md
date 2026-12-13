# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

RustCloud — self-hosted облако для файлов: сервер на Rust (axum, SeaORM), веб на Svelte 5, встроенный
в бинарник, и плагины на WebAssembly. Альфа. Документация — в [docs/](docs/README.md), начинать с
[docs/dev/architecture.md](docs/dev/architecture.md).

## Команды

```sh
cargo run -p rustcloud-server              # сервер на :8080, данные в ./data
(cd web && npm run dev)                    # интерфейс на :5173, API проксируется на :8080
(cd web && npm run build)                  # web/dist; debug-сервер читает его с диска, без пересборки

# Проверки, как в CI
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
(cd web && npm run check && npm test)

# Один тест
cargo test -p rustcloud-server --test api <имя_теста>
cargo test -p rustcloud-files --test service <имя_теста>
(cd web && npx vitest run src/lib/upload.test.ts)
```

- Тесты `wasm-host` и `server` собирают WASM-приложения: нужен `rustup target add wasm32-wasip2`.
- С `RUSTCLOUD_TEST_POSTGRES=postgres://…` те же тесты идут на PostgreSQL. CI проверяет обе СУБД, поэтому
  запросы и миграции должны работать на обеих.
- `apps/*` и `examples/plugin-template` не входят в workspace: команды с `--workspace` их не проверяют.
  Для изменённого приложения, из его папки:
  `cargo fmt -- --check && cargo clippy --release --target wasm32-wasip2 -- -D warnings && cargo test`.
- При запуске из исходников приложений из `apps/` нет. Сервер берёт их из `RUSTCLOUD_BUILTIN_APPS_DIR`
  и `data/apps`: `<id>/manifest.toml` и `<id>/app.wasm` (как их собрать — стадия `apps` в [Dockerfile](Dockerfile)).
- Браузерный смоук-тест — [web/e2e/smoke.mjs](web/e2e/smoke.mjs), команда запуска в начале файла.

## Архитектура

`core` (ошибка, `BlobStore`, `Settings`, `audit!`) и `db` — основа; `auth` и `files` — модули поверх них;
`server` собирает всё в одно приложение: состояние в `AppState::new`, маршруты и слои в `app()`
([crates/server/src/lib.rs](crates/server/src/lib.rs)). Логика живёт в сервисах (`Auth`, `Files`) без HTTP,
обработчики — тонкие.

**Доступ к файлам** решается только в `crates/files`: `Files::accessible` — своё, `Files::reach` — своё или
открытое другими ([sharing.rs](crates/files/src/sharing.rs)), у бота — открытое
владельцем ([bots.rs](crates/files/src/bots.rs)). Недоступный файл отвечает `FILE_NOT_FOUND`, как
несуществующий. Администратор к чужим файлам доступа не имеет.

**Плагины.** Контракт — [app.wit](crates/plugin-api/wit/app.wit) и `Manifest` в `plugin-api`. `wasm-host`
исполняет компонент: новый экземпляр на каждый запрос, без файлов и сети, кроме разрешённого манифестом.
Связь с остальным сервером — в `crates/server/src`: `plugins.rs` (загрузка и установка), `app_routes.rs`
(запросы к приложениям), `plugin_jobs.rs` (фоновые задачи), `service_proxy.rs` (внешние сервисы).

**Тяжёлые инструменты плагинов** — ffmpeg (`media`) и ONNX (`ml`) — работают отдельными процессами,
которые ограничивает `sandbox` (seccomp, landlock, rlimits).

## Что меняется вместе

- **Контракт плагинов**: `app.wit` → его копия в `examples/plugin-template/wit/`, `API_VERSION` в
  [plugin-api](crates/plugin-api/src/lib.rs) и версия пакета в самом WIT (совпадение проверяет тест),
  [docs/dev/plugins.md](docs/dev/plugins.md). Уже собранные плагины должны загружаться: новое поле в
  существующем `record` их ломает, вместо него добавляйте функцию.
- **Схема БД**: только новая миграция в конце [migrations.rs](crates/db/src/migrations.rs) (и в списке в его начале), старые не менять;
  вместе с ней `entities.rs` и `crates/db/tests/schema.rs`.
- **HTTP API**: `docs/api/`, клиент `web/src/lib/api.ts`. Новый код ошибки — ещё и в
  [docs/api/errors.md](docs/api/errors.md) и в тексты `web/src/lib/i18n.ts`.
- **Тексты интерфейса**: `i18n.ts`, сразу `en` и `ru`.
- **Настройка**: [rustcloud.example.toml](rustcloud.example.toml) и [docs/configuration.md](docs/configuration.md);
  как добавить раздел — [docs/dev/settings.md](docs/dev/settings.md).

## Правила проекта

- [ROADMAP.md](ROADMAP.md) — живой план. Перед новой возможностью найдите в нём решения и открытые вопросы
  по ней; после — обновите пункт, а сделанное опишите в `docs/`.
- Ничего не загружать с CDN во время работы: библиотеки — в бинарник, образ или zip плагина.
- Код простой и читаемый, поведение покрыто тестами. Комментарии в Rust и TypeScript и сообщения коммитов — на
  английском, документация — на русском.
- Репозиторий публичный: без внутренних адресов и имён хостов.
