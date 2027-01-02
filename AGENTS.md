# TAI — Terminal Agent Interface

> Rust-бинарник: LLM-агент в цикле тиков. Видит вывод команд, решает, действует.

## Как работает

### Запуск

```bash
tai                          # обычный запуск
tai --tui                   # с выводом логов и стриминга в консоль
tai --debug                 # один тик и выход (debug-режим)
tai --max-ticks 10          # ограничить число тиков
tai --no-delegate           # отключить delegate-блоки
tai --task "описание"       # задать начальную задачу
tai ./some-dir              # открыть/создать сессию для указанной директории
```

В проекте уже настроен `.env` с моделью и API-ключом — можно запускать смело, не перепроверяя конфигурацию.

CLI (`src/main.rs`) через clap парсит аргументы и вызывает `run_server()` из `lib.rs`. Чтение `tai.md` как начального ответа (или `src/session/default_tai.md`) выполняется в `SessionDir::init_session`, результат парсится через `parse_response()`.

### Цикл тиков

`Server` (`src/core/mod.rs`) крутит `loop`:

1. **`tick_tack`** — вызывает `apply_response` для предыдущего ответа агента, затем `agent.step(&state)`
2. **`apply_response`** — обрабатывает сегменты ответа (в порядке: Close, Ask, Write, Edit, Exec, Delegate, File, Watch):
   - `Close` — удаляет окно из `state.segments` и `state.outputs`
   - `Ask` — задаёт вопрос пользователю в терминале, сохраняет ответ как output
   - `Write` — записывает файл через heredoc, затем показывает его через `file`
   - `Edit` — читает файл **свежим с диска** (`tokio::fs::read_to_string`, не из кэша окон `outputs` и без требования предварительно открытого `file`-окна), валидирует уникальность `search` и отсутствие пересечений, пишет результат через `tokio::fs::write` и возвращает в `outputs` компактный diff-отчёт (`format_edit_diff_report`, до ~120 строк) вместо полного `cat` файла. Ошибки записываются в `outputs` с `exit_code: 1` и `edit error: ...`. Предпроверка в `llm.rs` (`check_edit_violations`) проверяет только распарсенность `EditCommand`.
   - `Exec` — выполняет команду один раз, результат кешируется в `outputs`
   - `Delegate` — запускает подпроцесс `tai` для вложенной задачи
   - `File` — показывает файл с нумерацией строк (через `backend.file()`); выполняется каждый тик, как Watch
   - `Watch` — выполняется каждый тик (просмотр файлов, статусы)
   - `Task` — обрабатывается на этапе парсинга: устанавливает `state.task` и флаг `complete`
3. **`build state`** — `State` собирает: системный промпт + инструкции + сегменты (`Vec<ParsedBlock>`) + outputs (`HashMap<String, CmdOutput>`) + `tick_n` + `task` + `is_completed`
4. **`agent.step(&state)`** — вызов LLM (Anthropic Messages API, streaming через официальный крейт `anthropic`)
5. **Persistence** — `SessionDir` сохраняет `index.md`, `tick`, `responses/{tick}.toml`, `out/{window}.out`, `steps/{tick}.md`

**Выход:** когда `response.complete == true` (или `state.is_completed`), или достигнут `max_ticks`, или включён `debug`, или получен Ctrl-C.

### Формат взаимодействия с моделью

Модель получает user-сообщения с содержимым окон вида:

```
## [window-title]
L1:line one
L2:line two
exit 0
```

И отвечает текстом с code blocks:

```
Some reasoning prose

```watch:build
cargo build
```

```exec:install
cargo add serde
```

```file:src/main.rs
```

```write:readme.md
<<'TAIDELIM'
# Hello
TAIDELIM
```

```edit:src/main.rs
<<'SEARCH'
old line
SEARCH
<<'REPLACE'
fn new() {}
REPLACE
```

```ask:user
What should I do next?
```

```close:old-window
```

```task
1. Check build
2. Fix errors
```
```

Парсер (`src/response/mod.rs`) понимает heredoc-и внутри блоков — `<<'TAIDELIM'` защищает содержимое от ложных срабатываний на ` ``` `. `Write` и `Edit` блоки обязаны использовать heredoc. Есть `dashboard`-модификатор (например, `watch.dashboard:tree`).

### Tool bridge и CLM-цикл с фазовым навигатором (`src/agent/llm.rs`)

Драйвер `LlmAgent` вызывает модель с нативными Anthropic-инструментами (`exec`, `watch`, `file`, `close`, `ask`, `write`, `edit`, `report_issue`, `prepare_handoff`, `task_complete`) и превращает их `tool_use`-вызовы напрямую в `ParsedBlock`/`AgentResponse` (минуя heredoc для `write`/`edit`), потому что Kimi K3.x на coding-эндпоинте обрезает текстовый ответ на спец-токене нативного tool call, если `tools` не объявлены.

Драйвер работает в **непрерывном агентском цикле**: `driver_history` (обычные assistant/user сообщения) хранится внутри `LlmAgent` между тиками и не собирается заново из окон. Исходная задача (`original_goal`) фиксируется на первом шаге и не затирается.

**Стейтфул фоновый навигатор** (модель задаётся `TAI_NAVIGATOR_MODEL`, по умолчанию модель драйвера; рекомендуется `k3.1-pro`):
- Обычные ходы НЕ блокируются навигатором: `ensure_nav_worker` лениво (`OnceLock`) поднимает один фоновый `tokio::spawn` воркер с клонированным `anthropic::Client` и своей историей `nav_inner` (`'static`). Воркер общается с `step()` через `NavMailbox`: драйвер шлёт наблюдения в коалесцирующий слот `pending` (новое перезаписывает непрочитанное, `Notify` без busy-loop), готовые `NavDecision` складываются в FIFO-очередь `decisions`, которую `step()` дрейнит неблокирующе на границе хода. Все мутации `driver_history` делаются только в `step()` — воркер физически не имеет ссылки на `DriverInner`.
- Синхронные точки (с ограниченным ожиданием) идут через **приоритетный слот `finish_pending`** и выделенный `oneshot` ответ (`submit_priority` / `request_priority_nav`): финиш-ревью, блокирующий `report_issue` и сверка пустого хэндоффа.
- Навигатор ведёт непрерывную историю наблюдений (на вход идёт дельта: проза/рассуждения драйвера, вызовы инструментов, превью результатов, снапшот бэклога, реальные метрики контекста драйвера и свои `nav_context_tokens`/`nav_context_pct`, `state_note`, `ask_streak`). Три инструмента навигатора (статический список):
- `continue_work` — «просто продолжай» (дефолт, когда драйвер идёт верно): драйверу **не отправляется ничего**, он получает только свежие результаты своих инструментов. Опционально несёт `fold_summary` и `state_note`.
- `ask_driver` — сократический вопрос критика (`question` + опционально 2–3 идеи-альтернативы в `options` без shell-команд и готового вердикта). Предпочтителен при сомнении/подозрении на дрейф: драйвер проверяет код/тесты, кратко отвечает и решает сам (может выбрать свой вариант). В наблюдение навигатору передаётся `Consecutive ask_driver streak` — не более 3 подряд по одному вопросу, дальше `reset_next_goal` или один узкий `direct`.
- `direct` — редкая корректирующая/фазовая директива (`phase` + `directive`): смена подтверждённого этапа, отказ финиша по критериям или принудительный критерий после застоя.

В этих инструментах есть `fold_summary`, а также поля `state_note`, `reset_next_goal`, `phase_chain_summary`, `backlog_updates` и `task_order`: структурированный итог завершённого эпизода (`Summary, Evidence, Artifacts, Side effects, Open issues, Lessons`) — система склеивает (`apply_fold`) спан текущей фазы в `driver_history` в один узел, оставляя последние результаты сырыми (CLM-подход).

Завершение сессии (`task_complete`) — синхронный гейт (`request_finish_review` -> `finish_mode` в `run_job` с `finish_approved`):
- запрещено вместе с другими командами (`defer_bundled_complete` сбрасывает `complete`, если есть сегменты — команды сначала исполняются);
- `step()` ждёт вердикт воркера с `tokio::time::timeout` (`FINISH_REVIEW_TIMEOUT`, 90 с); если навигатор не одобрил (`finish_approved=false` или таймаут по политике), `complete` сбрасывается и блокеры уходят драйверу как `[Navigator review — finish not approved]`;
- политика таймаута финиша fail-closed-once (`finish_timeout_decision`): первый таймаут подряд — отказ с просьбой перепроверить, второй подряд — одобрение (чтобы мёртвый воркер не заблокировал выход навсегда; любой ответ сбрасывает счётчик). В победном Run 3 этот гейт отклонил 3 преждевременных финиша перед одобрением.

**Дополнительные механизмы (T1–T5 догфуда):**
- **Бэклог (`BacklogItem { id, title, detail, status }`, `BacklogStatus { Queued, Active, Done }`)** в `LlmAgent.backlog` (`Arc<Mutex<...>>`); навигаторские `backlog_updates` (`{id, status}`) и `task_order` применяются в `step()` к бэклогу и `DriverInner.current_task_order`. Снапшот бэклога и `current_task_order` идут и в наблюдения навигатора, и в ресет-хэндофф (`Ordered execution plan (from code recon): ...`). Политика `task_order` в `NAVIGATOR_SYSTEM_PROMPT` требует сначала разведку в `explore` без правок, потом порядок по зависимостям.
- **Реальные токены контекста (`LlmUsage`)**: `call_llm` возвращает usage из `MessageStart`/`MessageDelta` и логирует `llm usage: ...` для каждого вызова (включая воркер). `DriverInner.last_prompt_tokens = input_tokens + cache_read_input_tokens` последнего вызова драйвера; лимит `TAI_DRIVER_MAX_TOKENS` (дефолт 262 144), в наблюдении навигатора — `driver_context_tokens`, `driver_max_context_tokens`, `context_pct` (`compute_context_pct` безопасен при max=0). Хард-гард контекста при 75% (`HARD_CONTEXT_GUARD_PCT`) инициирует ресет без ожидания навигатора.
- **Контекст самого навигатора**: в наблюдение передаются его реальные `nav_context_tokens` (usage последнего вызова воркера), `nav_max_context_tokens` (`TAI_NAV_MAX_TOKENS`, дефолт 262 144) и `nav_context_pct` с подсказкой делать `phase_chain_summary`.

Команды в `LocalBackend` ограничены таймаутом `TAI_CMD_TIMEOUT_SEC` (по умолчанию 240 с): `tokio::process::Command` с `kill_on_drop(true)` + `tokio::time::timeout`, при истечении команда убивается и возвращает `exit 124` вместо бесконечного зависания агента.

**Статичный список инструментов и ресет с пересевом (`reset_next_goal` + `prepare_handoff`):**
- Список инструментов драйвера (`tools_schema()`, включая `prepare_handoff`) и системный промпт НЕ меняются между тиками — `tools` и `system` идут в начале запроса, их изменение сбрасывало бы prefix-кэш с начала. Навигаторские инструменты (`continue_work`, `direct`, `ask_driver`) тоже фиксированы.
- Если навигатор передаёт непустой `reset_next_goal`, `LlmAgent` делает ресет с пересевом (`prepare_driver_reset`): драйвер **принудительно** (`ToolChoice::any()` — обязан вызвать инструмент, но совместим с включённым thinking на Kimi) вызывает `prepare_handoff` с `files`, `commands` и `notes` -> ядро перечитывает их **свежими** через `LocalBackend` в `state.workspace` -> полностью заменяет `driver_history` на `[system, исходное первое user-сообщение (неизменно, для prefix-кэша), новый handoff с заметками и свежими carry-окнами]`. Старая история сохранена в `.session/` на диске. Решение о ресете принимает только навигатор (в промпте драйвера явно запрещено самостоятельно «начинать с чистого листа»). Если драйвер вернул пустой/битый хэндофф, делается **блокирующая сверка с навигатором** через приоритетный `oneshot` слот воркера (`request_priority_nav`) и повторный `prepare_handoff`; если и после этого carry пуст (`0` файлов и `0` команд) — добавляются свежие `cd work && git status --short` и `cd work && git diff --stat`.
- Единый инструмент драйвера `report_issue(title, detail, severity?, blocking?)` (НИКОГДА не становится `ParsedBlock`/шелл-командой):
  - `blocking: false` (по умолчанию) — побочная проблема записывается в общий бэклог `LlmAgent` (`BacklogItem` со статусом `Queued` и `id` с 1) и возвращается ack в `user`-сообщении следующего тика, драйвер продолжает работу без остановки;
  - `blocking: true` — **блокирующий** репорт навигатору при настоящем застое/путанице (драйвер зовёт его в одиночку, команды из этого ответа не исполняются): `step()` синхронно зовёт воркер через приоритетный `oneshot` слот (`report_mode` в `NavJobRequest`, ответ в истории навигатора с заголовком `## Driver BLOCKING report_issue`) и возвращает решение драйверу **внутри того же `step`** (навигатор может дать `direct`, `ask_driver` или подтвердить `reset_next_goal` — тогда сразу делается ресет). Максимум 2 блокирующих раунда за один `step`, дальше лимит-сообщение.
- Атрибуция вызовов инструментов: `assistant`-сообщения в `driver_history` хранят только реальную прозу ассистента (без JSON-шаблонов вызовов — модель имитировала такие шаблоны и писала псевдо-вызовы текстом), а фактический чек-лист своих прошлых вызовов (`Harness receipt — your previous turn native tool calls: ...` с `title`/`path`) добавляется в следующее `user`-сообщение с результатами. Запрос `prepare_handoff` использует `ToolChoice::any()` (конкретный `ToolChoice::tool` на Kimi эндпоинте с включённым thinking даёт HTTP 400 `incompatible with thinking enabled`).
- У самого навигатора поле `phase_chain_summary` схлопывает (`apply_nav_chain_fold`) его старые наблюдения между `history[0..2]` (неизменный префикс) и последними 8 сообщениями; автоматической отсечки по числу сообщений нет.
- **Inline recovery от thinking-only обрезов**: если стрим драйвера завершился с `0` текста и `0` tool_calls (обрезан по `max_tokens` внутри reasoning), ответ не попадает в `driver_history` — `call_driver_with_recovery` делает до 3 ретраев внутри того же `step()` с `ToolChoice::any()` и инструкцией вызвать один маленький инструмент сразу.
- В промптах драйвера и навигатора задан плотный «терсный» технический стиль (короткие фрагменты, пути/флаги/номера строк, стрелки `->`, лимиты слов на поля) без сокращения смысловой точности.

## Структура проекта

```
src/
├── main.rs              # CLI: tai [--debug] [--tui] [--max-ticks N] [--no-delegate] [path]
├── lib.rs               # create_server(), run_server()
├── types.rs             # BlockMode, ParsedBlock
├── agent/
│   ├── mod.rs           # Agent trait, AgentResponse, NopAgent, MockAgent, TestStep
│   ├── llm.rs           # LlmAgent — anthropic SDK streaming + tool bridge + retry с валидацией
│   └── test_agent.rs    # TestAgent — пошаговая проверка для E2E тестов
├── backend/
│   ├── mod.rs           # Backend trait, CmdOutput
│   └── local.rs         # LocalBackend — tokio::process::Command (bash -c с таймаутом)
├── core/
│   └── mod.rs           # Server — tick loop, apply_response, persistence
├── session/
│   ├── mod.rs           # SessionDir — управление сессией и файлами на диске
│   ├── system_prompt.txt
│   ├── instructions.txt
│   └── default_tai.md
├── state/
│   └── mod.rs           # State — сборка данных для промпта
├── response/
│   ├── mod.rs           # parse_response(), serialize_blocks()
│   └── edit_command.rs  # EditCommand, parse_edit_command(), валидация edit
 tests/
└── server_test.rs       # E2E тесты с TestAgent + LocalBackend
```

## Ключевые типы

| Тип | Где | Суть |
|-----|-----|------|
| `BlockMode` | `types.rs` | `Watch` (`view`) / `Close` / `Exec` / `Ask` / `File` / `Edit(Option<EditCommand>)` / `Write` / `Task` / `Delegate` |
| `ParsedBlock` | `types.rs` | `window`, `mode`, `content`, `prose`, `dashboard` — один блок ответа |
| `State` | `state/mod.rs` | `system` + `instructions` + `segments[]` + `outputs` + `tick_n` + `task` + `is_completed` |
| `AgentResponse` | `agent/mod.rs` | `reasoning` + `segments[]` + `task` + `complete` + `heredoc_violations` + `edit_parse_errors` |
| `CmdOutput` | `backend/mod.rs` | `exit_code` + `stdout` |
| `EditCommand` | `response/edit_command.rs` | `search`, `replace` — search/replace через два heredoc |
| `SessionDir` | `session/mod.rs` | Работа с `.session/`: `index.md`, `out/`, `responses/`, `tick`, `steps/` |

## Трейты

- **`Agent`** (`agent/mod.rs`) — `async fn step(&self, state: &State) -> Result<AgentResponse, AgentError>`
  - Реализации: `LlmAgent`, `NopAgent`, `MockAgent`, `TestAgent`
  - Ещё `fn as_any(&self) -> Option<&dyn Any>` (для `TestAgent` в тестах)
- **`Backend`** (`backend/mod.rs`) — `async fn run(&self, title: &str, command: &str) -> CmdOutput`
  - Дефолтный метод: `async fn file(&self, title: &str) -> CmdOutput` (через `awk` с нумерацией)
  - Реализация: `LocalBackend` (`tokio::process::Command` с `kill_on_drop` и таймаутом)

## Зависимости

Основные: `tokio` (async runtime, процессы, каналы), `anthropic` (официальный SDK 0.5, Messages API + streaming, rustls), `clap` (CLI), `tracing` + `tracing-subscriber`, `serde` + `serde_json`, `toml`, `uuid`, `async-trait`, `futures-util`, `thiserror`, `dotenv`.

Конфигурация LLM через `.env`: `ANTHROPIC_API_KEY`, `ANTHROPIC_BASE_URL` (например, `https://api.kimi.com/coding`), `OPENAI_MODEL` (имя модели), опционально `TAI_MAX_TOKENS` (дефолт 16384), `TAI_NAVIGATOR_MODEL`, `TAI_DRIVER_MAX_TOKENS`, `TAI_NAV_MAX_TOKENS`, `TAI_CMD_TIMEOUT_SEC`.

Clippy: pedantic, panic/indexing/unwrap/expect — deny. Конфиг в `Cargo.toml` (`[lints.clippy]`) и `clippy.toml` (разрешения для тестов). Просто `cargo clippy`, без флагов.

## Команды для проверки

```bash
cargo test                                   # все тесты (юнит + интеграционные)
cargo clippy --fix --allow-dirty --all-targets  # автофикс линтера (pedantic)
cargo clippy                                 # проверить без фикса
```

## Философия

- **Контекстное окно управляется явно.** Модель решает, что читать и выполнять.
- **Никаких спекуляций.** Результат команды — только на следующем тике.
- **Память один тик.** Только предыдущий ответ доступен агенту.

## Финальные фиксы харнесса (Run 3)

- `assistant` история драйвера хранит только прозу; receipts прошлых native tool calls передаются в следующем `user`-сообщении (защита от имитации текстовых вызовов).
- `prepare_handoff` вызывается с `ToolChoice::any()` (не `ToolChoice::tool` — на Kimi с thinking это HTTP 400), пустой carry (0 файлов и 0 команд) проходит блокирующий ревью навигатором через приоритетный `oneshot` слот и повторный запрос, фолбэк — `cd work && git status/diff`.
- `Edit` читает свежий диск и возвращает компактный diff-отчёт; `report_issue` имеет режим `blocking: true` (синхронная приоритетная консультация навигатора внутри `step`, команды из репорт-ответа не исполняются).
- Навигатор получает в каждом наблюдении свои реальные `nav_context_tokens`, `nav_max_context_tokens` (`TAI_NAV_MAX_TOKENS`, дефолт 262144), `nav_context_pct` и просит фолдить `phase_chain_summary` при росте процента.
