# power-outage-api

**Українська** | [English](README.en.md)

Самостійний **Rust** HTTP, WebSocket та MCP API-сервер для графіків відключень електроенергії в Україні, перевірки відключень за конкретною адресою, клієнтських підписок та віддалених headless-Chromium воркерів.

## Архітектура

Для сповіщень Миколаївщини використовуйте дані оператора. `eos-mykolaiv` і `eos-kirovohrad` залишено для звірки. Агрегатор може пропустити можливі відключення або підставити «є світло» за відсутності даних. Такий запис сам по собі не підтверджує скасування обмежень.

Для ручної перевірки Кіровоградщини передайте JSON-відповідь `actual-gpv-graphs` зі [сторінки оператора](https://kiroe.com.ua/electricity-blackout) на стандартний ввід `cargo run --manifest-path crates/oe-outage-rs/Cargo.toml --features port-only --example kiroe_check`. Перевірка очікує 12 черг по 48 півгодин, зберігає можливі відключення (`10`) і відхиляє невідомі стани. Відповідь без дати не потрапляє в розсилку. Повна таблиця нулів дає `unconfirmed_clear`, неповна таблиця дає `no_data` з ненульовим кодом виходу. Це окрема перевірка без фонового опитування.

Репозиторій організовано як єдиний Cargo workspace із двома бінарними сервісами та модульними бібліотечними крейтами:

- **`apps/dtek-data-api`** — pure-Rust HTTP/MCP/WebSocket API-сервер (режим `core` за замовчуванням):
  - **Мультипровайдерний збір даних**: ДТЕК (Київ, Київська область, Дніпро, Одеса, Донецька область), Миколаївобленерго, OE Outage Data (12 обленерго) та [eos_ua](https://github.com/oldevnet/eos_ua) (6 джерел графіків), а також опціональні push/API інтеграції Київ Цифровий (KD) і YASNO.
    Для графіків eos_ua використовуйте `?source=eos-vinnytsia` або інші ID з префіксом eos- у [каталозі](sources.example.json). Черги Чернівецької області мають ключі GPV1–GPV12. Джерело eos-mykolaiv працює окремо від прямого mykolaiv.
  - **Адресний рушій і графіки**: довідник вулиць/будинків, регіональний пошук адрес, актуальний стан відключень, ручні перевизначення черг та резервні графіки.
  - **Публічне, клієнтське, бот- та інтеграційне API**: REST-ендпоінти з OpenAPI/Swagger UI та ReDoc, автентифікація клієнтів Telegram WebApp, стрічки змін для сервісних інтеграцій та опціональні MQTT-сповіщення.
  - **Read-only MCP-сервер**: Streamable HTTP Model Context Protocol (`/mcp`) на окремому хості (`POWER_MCP_HOST`) із відкличними SHA-256 bearer-токенами.
  - **Координатор віддалених воркерів**: WebSocket-координатор (`/api/workers/v1/ws`) для виносу headless-Chromium запитів на легкі віддалені воркери з автоматичним локальним fallback.
  - **Вебінтерфейс (`web/`)**: публічний перегляд графіків, клієнтський кабінет Telegram, панель адміністратора, керування MCP та документація Swagger/ReDoc.
- **`apps/dtek-remote-worker`** — віддалений headless-Chromium воркер з урахуванням лімітів пам’яті для компактних Linux-хостів (наприклад, VM з 1 ГБ RAM), що підключається до `dtek-data-api` через WebSocket із контролем RAM/swap та опціональним проксуванням через ProxyHub або домашній проксі.
- **`crates/*`** — модульні крейти доменної логіки, сховища (SQLite через `rusqlite`), HTTP/TLS, CDP-автоматизації браузера, пулу проксі та MCP.

## Вимоги

- **Rust**: версія зафіксована у [`rust-toolchain.toml`](rust-toolchain.toml) (`1.100.0`, edition `2024`).
- **Chromium / Chrome** (опціонально): потрібен лише коли `DTEK_FETCHER=browser` або `DTEK_FETCHER=auto`, або для запуску `dtek-remote-worker`.
- SQLite вбудовано через `rusqlite` (зовнішня бібліотека `libsqlite3` не потрібна).

## Швидкий старт

### 1. Збірка та тестування

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bins
```

Зібрані бінарники:
- `target/release/dtek-data-api`
- `target/release/dtek-remote-worker`

### 2. Налаштування та запуск `dtek-data-api`

`dtek-data-api` за замовчуванням працює в pure-Rust `core`-режимі та перевіряє явний контур безпеки: кожен шлях до даних має бути абсолютним і поза директорією `data/` репозиторію, а кожен перемикач фонових воркерів має бути заданий явно.

Скопіюйте `.env.example`, вкажіть абсолютні шляхи (наприклад, у `/var/lib/power-outage-api`), експортуйте змінні та запустіть сервер:

```bash
mkdir -p /var/lib/power-outage-api/{backups,browser,logs}
cp .env.example .env
# Відредагуйте .env під ваші шляхи та налаштування, після чого:
set -a && source .env && set +a
./target/release/dtek-data-api
```

Перегляд CLI-параметрів:

```bash
./target/release/dtek-data-api --help
./target/release/dtek-remote-worker --help
```

### 3. Налаштування та запуск `dtek-remote-worker` (опціонально)

Увімкніть координатор воркерів на `dtek-data-api` (`POWER_WORKERS_ENABLED=1`, `POWER_WORKER_TOKEN=<secret>`), після чого запустіть воркер на віддаленому хості:

```bash
DTEK_WORKER_ID=worker-eu-1 \
DTEK_WORKER_SERVER_WS_URL=wss://power-api.example.invalid/api/workers/v1/ws \
DTEK_WORKER_TOKEN=<secret> \
./target/release/dtek-remote-worker
```

## Основні змінні середовища (`dtek-data-api`)

| Змінна | Опис |
| --- | --- |
| `POWER_API_HOST` | IP-адреса прослуховування (за замовчуванням `127.0.0.1`) |
| `PORT` / `HTTP_PLATFORM_PORT` | Порт прослуховування (за замовчуванням `8080`) |
| `POWER_WEB_ROOT` | Шлях до каталогу з асетами `web/` (`POWER_ORIGINAL_ROOT` збережено як резервний аліас) |
| `POWER_OUTBOUND` | Контроль вихідного трафіку: `any` (продакшен) або `loopback` (ізольовані тести) |
| `DTEK_DB_PATH`, `KD_DB_PATH`, `YASNO_DB_PATH` | Абсолютні шляхи до SQLite-баз даних |
| `POWER_ADMIN_PASSWORD_FILE` | Абсолютний шлях до файлу з паролем адміністратора |
| `POWER_BACKUP_DIR`, `POWER_BROWSER_STATE_DIR` | Абсолютні шляхи для резервних копій БД і стану браузера |
| `POWER_SOURCES_FILE` | Абсолютний шлях до JSON джерел (див. [`sources.example.json`](sources.example.json)) або порожнє значення для вбудованого каталогу |
| `POWER_MCP_HOST` | Домен для виділеного read-only `/mcp` Streamable HTTP ендпоінта (за замовчуванням `mcp.example.invalid`, порожнє — вимкнути) |
| `POWER_WORKERS_ENABLED`, `POWER_WORKER_TOKEN` | Увімкнення WebSocket-координатора віддалених воркерів та спільний bearer-секрет |
| `DTEK_FETCHER` | Режим отримання даних: `http`, `browser` або `auto` |

Повний перелік обов’язкових перемикачів воркерів та опціональних інтеграцій дивіться у [`.env.example`](.env.example).

### Темп перевірок адрес

Кожне джерело з активними вулицями окремо оцінює останню годину запитів. Якщо HTTP 403 або 429 повторюються в трьох із чотирьох чвертей години, включно з останньою, і складають щонайменше 5% з 40 або більше відповідей, сервіс збільшує паузу на один рівень. При частці до 1% включно пауза зменшується. Надбавка змінюється щонайчастіше раз на годину, обмежена п’ятьма секундами та кількістю вулиць у плані. Після перезапуску збір статистики починається з нуля.

### Резервне з’єднання

На Unix можна вказати абсолютний шлях до окремого довіреного реле через `POWER_MOBILE_SOCKET`. Без нього функція вимкнена. Міст може спробувати резервне з’єднання з дозволеними хостами на порту 443 до надсилання HTTP-запиту. Відповіді 403 і 429 не повторюються через телефон. Денна статистика реле доступна адміністраторам у розділі воркерів.

У розділі «Воркери й телефони» адміністратор може підтвердити заявку або ввести код пристрою, змінити його назву та відкликати доступ. Для підключених телефонів показано мережу для з’єднань з постачальником і денні підсумки трафіку. Керування потребує сумісної версії реле з підтримкою команди `MANAGE` на приватному сокеті.

## Шаблони розгортання

Приклади продакшен-конфігурацій доступні у директорії `deploy/`:
- [`deploy/systemd/dtek-data-api.service.example`](deploy/systemd/dtek-data-api.service.example)
- [`deploy/systemd/dtek-remote-worker.service.example`](deploy/systemd/dtek-remote-worker.service.example)
- [`deploy/nginx/power-api.conf.example`](deploy/nginx/power-api.conf.example)

## Безпека

Перед розгортанням у продакшені або для повідомлення про вразливість ознайомтеся з [`SECURITY.md`](SECURITY.md).

## Ліцензія

Проєкт розповсюджується за ліцензією **GNU General Public License v3.0** (`GPL-3.0-only`). Повний текст дивіться у [`LICENSE`](LICENSE).
