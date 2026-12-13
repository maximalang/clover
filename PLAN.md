# Clover — один Rust-движок: сайты как API

Название: **Clover** (клевер). Четыре листа = четыре сайта: **Claude, Grok, Gemini, ChatGPT**.
Основа: форк `clewdr` v0.13.8 (Rust, AGPL-3.0) — самый сложный лист (Claude) уже готов и боевой.

Репозиторий/каталог: `C:/Users/max/Desktop/all/tools/clover`
Бинарь: `clover.exe` · конфиг: `clover.toml` · порт по умолчанию: `8484` (совместимость с clewdr)
Цель по памяти: **10–25 МБ RSS**, без браузеров, без Docker, без Node/Python.

## Что уже проверено (не перепроверять с нуля)

- Rust на хосте рабочий: `cargo 1.98.0`, `rustc 1.98.0` (x86_64-pc-windows-msvc), тестовая сборка `.exe` проходит. Доступно обновление до `1.100.1`.
- `wreq` 0.16.5 (Apache-2.0/MIT, MSRV 1.98) + `wreq-util` 0.2.1 — браузерный отпечаток: JA3/JA4, HTTP/2 parity, регистр заголовков, cookie store, прокси, tower-middleware.
- Структура `clewdr`: `src/{api, providers, middleware, config, types, utils, services, router.rs}` + воркспейс-крейты `anthropic-wire`, `clewdr-frontend`, `clewdr-types`, `xtask`. Провайдер-шов уже есть: `src/providers/mod.rs` + `src/providers/claude/`.
- `tools`/`tool_choice` у Claude: `src/types/oai.rs` → `src/types/claude_web/request.rs` (поле `Tool`) — сайт принимает инструменты нативно.
- Grok (референс `chenyme/grok2api`, MIT, 7.9k★, v3.2.0, Go): `/rest/app-chat/conversations/new` (SSE), `/rest/rate-limits`, `/rest/app-chat/upload-file`, `/rest/media/imagine/quota_info`, `/rest/auth/set-tos-accepted`, `/rest/auth/set-birth-date`; cookie `sso` / `sso-rw`.
- Gemini (референс `ikhsan3adi/gemini-web2api`, MIT, 74★, v1.4.0, Go, Windows zip): полный function calling, TLS-имперсонация.
- ChatGPT: готового Rust-моста нет. Go-вариант `5yu4n/gptweb2api` без инструментов; рабочие с инструментами — Python (`pythc/chatgpt-web-gateway`, `RayBytes/ChatMock`).
- Скилл переноса установлен: `skills/migrate-to-rust` (google, v1.0.1). Поддерживает C, C++, Python, Java, Fortran, Shell — **Go не профильный**, для Go-мостов применять как методику с обязательной A/B-сверкой.

## Фазы

### Фаза 0 — Каркас (0,5 дня)
1. Форк `clewdr` → `clover`, ветка `main`, `git init`, `NOTICE` с происхождением (AGPL-3.0, upstream `Xerxes-2/clewdr` v0.13.8).
2. Переименование: crate/bin `clover`, конфиг `clover.toml`, дефолтный порт 8484.
3. Сборка `cargo build --release`, прогон штатных тестов clewdr.
**Приёмка:** бинарь собирается, `cargo test` зелёный, `/v1/models` и `/healthz` отвечают.

### Фаза 1 — Лист Grok (1–2 дня, первый рабочий лист)
1. `src/providers/grok/` по образцу `providers/claude/`: клиент, состояние беседы, стрим, маппинг ошибок.
2. Перенос поведения `grok2api` по методике `migrate-to-rust`: baseline Go → blueprint → Rust → тесты → A/B.
3. Tool bridge: `tools`/`tool_choice` → формат Grok, ответ → OpenAI `tool_calls`; `parallel_tool_calls`.
4. Статус-модель для `finish_reason` и `usage`.
**Приёмка:** `curl` с инструментом возвращает `tool_calls`; результат инструмента принимается в той же беседе; 429 → корректный `rate_limit` и backoff; фикстуры SSE воспроизводятся офлайн.

### Фаза 2 — Лист Gemini (3–5 дней)
1. `src/providers/gemini/` по `gemini-web2api`: `batchexecute`, cookie `__Secure-1PSID`+`1PSIDTS`, function calling.
**Приёмка:** как в фазе 1, плюс стабильный отпечаток на аккаунт.

### Фаза 3 — Лист ChatGPT (срок не обещать)
1. `src/providers/chatgpt/`: PoW SHA3-512, bootstrap/sentinel, conduit, SSE.
2. Референс — `pythc/chatgpt-web-gateway` (MIT). Самый дорогой лист, делать последним.

### Фаза 4 — Слой сети, сессии, качество
1. Крейт `net`: закреплённый `Emulation`-профиль на аккаунт, sticky egress, in-flight=1 (настраиваемо до 2), backoff с `Retry-After`, circuit breaker, карантин.
2. Сессии: шифрованное хранилище cookie (не plaintext, не в репозитории), свежесть и пробы.
3. Тесты: SSE-фикстуры, golden-тест круга инструментов, стабильность отпечатка на локальном echo-сервере, E2E `curl`.
**Приёмка:** два листа (Claude + Grok) работают как штатный провайдер Hermes с инструментами; RAM всего движка ≤ 60 МБ; ни одного браузерного процесса.

## Интеграция с Hermes

- Провайдер `clover-local`: `base_url = http://127.0.0.1:8484/v1`, ключ из `clover.toml`.
- **В основной роутинг флота не включать** — только ручные тесты одного агента.
- Конфиг Hermes менять только штатным CLI.

## Антиблок (обязательные правила движка)

1. Один аккаунт = один профиль отпечатка навсегда (TLS/JA3/JA4/HTTP2/порядок заголовков).
2. Cookie только из живого запроса браузера.
3. Sticky egress: аккаунт привязан к одному выходу; смена = инвалидация сессии.
4. Один in-flight на аккаунт по умолчанию; token-bucket с джиттером.
5. Backoff на 429/403/5xx, уважение `Retry-After`, breaker и карантин.
6. Локаль/таймзона/UA согласованы с профилем.
7. Секреты не попадают в логи, чат, аргументы команд и репозиторий.

## Риски

- Форк AGPL: внутреннее использование — нормально; для продукта понадобится отдельный процесс или переписывание.
- Сайты меняют внутренние API — лечится модульностью, но правки неизбежны.
- Go не профильный язык скилла → A/B-сверка обязательна.
- ChatGPT/PoW — самый дорогой и хрупкий лист.

## Открытые вопросы к владельцу

- Порт по умолчанию: оставить 8484 или свой (например 8485)?
- Куда ставить репозиторий: `Desktop/all/tools/clover` (предлагается) или в ventures как продукт?
- Лицензия форка: остаёмся AGPL (просто) или планируем продукт (тогда Claude отдельным процессом)?
