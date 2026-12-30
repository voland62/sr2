# SR2 Clone — CLI & Task Runner Reference

Справочник по флагам запуска нативного клиента (`crates/app-desktop`), параметрам Web-клиента и основным рецептам `justfile`.

---

## 1. Нативный Linux-клиент (`just desktop <флаги>`)

Точка входа: [crates/app-desktop/src/main.rs](../crates/app-desktop/src/main.rs).

### Графика и бэкенд
- `-vk` / `--vk` / `--vulkan` *(по умолчанию)* — Vulkan (`NVK` / аппаратный Vulkan).
- `-gl` / `--gl` / `--opengl` — OpenGL / EGL (через `GlManualRenderPlugin`).
- `--auto` — автовыбор бэкенда со стороны `wgpu`.
- `--no-shadows` — отключает 4-каскадные shadow maps у направленного света.
- `--no-msaa` — отключает сглаживание `Msaa::Sample4` → `Msaa::Off` на 3D-камере.
- `--no-vsync` — запрашивает `PresentMode::AutoNoVsync` вместо `AutoVsync` *(снимает лимит 60 Гц на Vulkan; на Wayland OpenGL `wgpu-hal::gles` поддерживает только `Fifo`/60 Гц)*.

### Арена и сетевой режим P2P
- `--room <ID>` — автоматический вход в WebRTC P2P-комнату при старте (динамический состав `1 → 2…6`). Без флага клиент запускается в автономном Solo-режиме без сигналинг-сервера.
- `--signaling <URL>` — адрес Matchbox-совместимого сигналинга *(по умолчанию `ws://127.0.0.1:3536`)*.
- `--provider <reference|lightyear>` — выбор сетевого провайдера (по умолчанию `lightyear`, исходный режим доступен через `--provider reference --sync state-sync`).
- `--sync <state-sync|lockstep|rollback>` — режим синхронизации. При `--provider lightyear` без явного переопределения применяются утверждённые в КП-5 параметры: `rollback`, `30 Гц`, `d=1`, `W=8`, `H=32`. Несовместимые сочетания (например, `--provider lightyear --sync state-sync` или провайдер без скомпилированной фичи) завершаются с ошибкой без скрытого отката.
- `--input-delay <T>` — задержка ввода в тиках для `lightyear` *(по умолчанию `1`)*.
- `--prediction-window <W>` — окно прогноза в тиках *(для `rollback` по умолчанию `8`, для `lockstep` `0`)*.
- `--history-window <H>` — глубина истории отката (по умолчанию `32` тика). Для позднего входа отдельно хранится ограниченный журнал подтверждённых команд.
- `--room-seed <SEED>` — явный seed арены для воспроизводимых сессий.
- `--telemetry-jsonl <PATH>` — опциональная запись телеметрии клиента (тики с повторными расчётами, коррекции, смены эпох, события приказов и задержка до обновления сцены) в JSONL.
- `--control-jsonl <PATH>` — опциональный неблокирующий поток `UiCommand` в JSONL для автоматизированных сценариев проверки.

### Сцена и физика
- `--bench-cubes` — запуск legacy-сцены Phase 0 с 300 падающими кубами.
- `--cubes <N>` *(по умолчанию `300`)* — количество динамических кубов в режиме `--bench-cubes`.
- `--tick-rate <HZ>` *(по умолчанию `15` для `reference`, `30` для `lightyear`)* — частота фиксированного тика симуляции.
- `--no-physics` — отключает шаги Rapier3D в `--bench-cubes` (кубы статичны; удобно изолировать чистую стоимость рендера).

### Бенчмарки и проверки
- `--bench-frames <N>` — прогоняет `warmup + N` кадров, выводит JSON-строку `BENCH_REPORT_JSON:{...}` (`TTFF`, `avg FPS`, `1% Low FPS`, `p50/p95/p99/max ms`, `sim_tick_ms`) и завершает работу.
- `--warmup-frames <N>` *(по умолчанию `30`)* — сколько первых кадров прогрева отбросить до замера `--bench-frames`.
- `--smoke-check` — headless-прогон симуляции без окна (печатает JSON со временем тика и `SHA-256` хэшем). Работает в паре с:
  - `--ticks <N>` *(по умолчанию `120`)* — число фиксированных тиков;
  - `--cubes <N>` — число кубов;
  - `--tick-rate <HZ>` — частота тика.
- `-h` / `--help` — показать встроенную справку.

### Управление в окне арены (Linux и Web)
- `WASD` / стрелки — прямое движение локального куба (при активном RTS-приказе `MoveTo` немедленно отменяет приказ).
- `ЛКМ` по полу арены в стратегическом виде (`Cam: RTS`) — отдать разовый RTS-приказ `MoveTo` к точке клика (не перехватывается при наведении на HUD и не конфликтует с орбитой камеры).
- `Space` — локальное переключение камеры `Strategic (RTS)` ↔ `First-Person` (не влияет на симуляцию и не передаётся по сети).
- `ПКМ` / `СКМ` + перетаскивание — вращение орбитальной камеры; колесо мыши — зум.
- Панель `SR2 ARENA | P2P`: ввод имени комнаты, `Join`, `Solo` (выход в автономный режим), кнопка камеры и отображение режима, эпохи, рассчитанного и подтверждённого тиков (`Calc` и `Conf`), локального хэша, числа откатов и применённых приказов.

*(В legacy-сцене `--bench-cubes`: `WASD`/мышь — орбита камеры, `Space` — пауза, `R` — респавн кубов.)*

### Примеры запуска
```bash
just desktop                                            # Vulkan, автономная арена Avian
just desktop --room arena-1                             # Lightyear+Avian Rollback (30 Гц, d=1, W=8, H=32)
just desktop --room arena-1 --provider reference --sync state-sync
just desktop -gl                                        # OpenGL / EGL
just desktop -gl --no-shadows --no-msaa                 # OpenGL без теней и MSAA
just desktop -vk --no-shadows --no-msaa --no-vsync      # Потолок FPS на Vulkan
just desktop -gl --cubes 1 --no-physics --bench-frames 120
just desktop --smoke-check --ticks 1000 --cubes 300 --tick-rate 60
```

При штатном закрытии окна Linux клиент выходит из комнаты. В режиме Lightyear он отправляет остальным игрокам `Leaving`, как при нажатии Solo. Если сообщение получено, даже последний игрок может продолжить матч в той же комнате. При аварийном завершении процесса или обрыве связи в комнате из двух игроков оставшийся клиент останавливает матч, чтобы не возникли две независимые версии игры. В браузере для штатного выхода нажмите Solo перед закрытием вкладки.

---

## 2. Web-клиент (`just web-dev` / `just web-preview`)

Для совместной игры на одной машине запустите `just signaling 127.0.0.1:3536` и `just desktop --room arena-1` в отдельных терминалах. Соберите Web через `just wasm`, запустите `just web-dev` и добавьте `?room=arena-1` к адресу Vite. После изменения Rust-кода пересоберите WASM. На обоих пирах выберите одинаковые параметры комнаты.

Параметры игровой арены в URL query:
- `?room=<ID>` — автоподключение к комнате при загрузке.
- `&signaling=<URL>` — адрес сигналинг-сервера *(по умолчанию `ws://127.0.0.1:3536`)*.
- `&provider=reference|lightyear` — выбор сетевого провайдера (по умолчанию `lightyear`, для исходного режима добавьте `&provider=reference&sync=state-sync`).
- `&sync=state-sync|lockstep|rollback` — режим синхронизации *(для `lightyear` по умолчанию `rollback`, `30 Гц`, `d=1`, `W=8`, `H=32`)*.
- `&hz=<HZ>&delay=<T>&window=<W>&history=<H>&seed=<SEED>` — явные параметры симуляции.
- `&shadows=0&msaa=0` — опционально отключают тени/MSAA в WebGL (аналог `--no-shadows --no-msaa` на Linux, удобно для программного SwiftShader).
- `&telemetry=1` — включает буфер структурированной телеметрии, доступный через `window.__SR2_DEBUG__.drainTelemetry()`.

Параметры для автоматизированных замеров детерминизма Phase 0 (используются в [scripts/bench-cross-browser.mjs](../scripts/bench-cross-browser.mjs)):
- `?bench=1` — запускает headless WASM-бенчмарк без старта 3D-рендера и записывает JSON-отчёт в `#bench-result`.
- `&ticks=1000` — число фиксированных тиков *(по умолчанию `1000`)*.
- `&cubes=300` — число кубов *(по умолчанию `300`)*.
- `&hz=15` — частота тика (`15` или `60`) *(по умолчанию `15`)*.
- `&reportUrl=/bench-report` — опциональный HTTP POST endpoint для возврата JSON-отчёта.

---

## 3. Основные рецепты `justfile`

```bash
just                        # Показать список всех рецептов
just check                  # Обязательная проверка перед коммитом (test + desktop-check + web-typecheck)
just test-rust [pkg] [flt]  # Уровень 1: быстрые Rust unit-тесты (опционально крейт и фильтр)
just test-rust sr2-session-contract              # SESSION-01…04 с FakeSession и контроль зависимостей
just test-rust sr2-session-contract session_03   # Подтверждения тиков и отрицательные контроли
just test-determinism       # Уровень 2: simulation tests + wasm32 check + native 1000-tick (60/15 Hz)
just test-e2e [ticks] [n]   # Уровень 4: сверка SHA-256 Native Linux <-> Chrome <-> Firefox
just bench-native [frames]  # Авто-матрица GPU-замеров (-vk vs -gl)
just bench-wasm-size        # Релизный WASM (wasm-opt -Oz) + замер raw / gzip / brotli
just wasm                   # Сборка Web WASM (dev, Lightyear + Avian Rollback по умолчанию)
just wasm-release           # Сборка Web WASM (wasm-release + wasm-opt -Oz)
just web-dev                # Vite dev-сервер (Web-клиент, default pkg)
just test-game-web-linux    # Интеграционная проверка реальных графических клиентов Web (Chrome) <-> Linux (Xvfb)
just test-game-web-linux --window-close  # Chrome и два Linux-клиента, закрытие окон по очереди (3 → 2 → 1)
just web-build              # TypeScript typecheck + Vite production build
just build-web              # Полная релизная сборка Web (wasm-release + web-build)
```

Для `just test-game-web-linux` нужны Node.js 22+, Google Chrome, Xvfb и Vulkan. В Nix-окружении стенд использует Lavapipe через `SR2_TEST_VK_ICD`. Можно указать свой ICD через `VK_DRIVER_FILES`. Тест запускает отдельный дисплей и временный профиль браузера. Команды запуска, снимки, журналы и отчёт лежат в `target/test-artifacts/p2p/kp167-*/`. Для проверки анализатора без сборки запустите `node scripts/test-game-web-linux.mjs --self-test`.

В режиме `--window-close` стенд собирает утилиту для X11 (нужны Clang и libX11 из dev shell) и отправляет окнам `WM_DELETE_WINDOW`. Если хостом стал Linux-клиент, его окно закрывается первым. Тест проверяет код выхода каждого процесса, состав комнаты, смену хоста и совпадение хэшей подтверждённых тиков. Для снижения нагрузки на программный рендеринг используются уменьшенные окна.

[Тесты контракта сессии](../tools/session-contract/README.md) входят в `just check` и выполняются без сети и графики. Для проверки реальных WebRTC-пиров используется отдельный стенд `just test-p2p --mode process`.

---

## 4. Наблюдение за работой Antigravity через ACP

В отдельном терминале из корня SR2 запустите локальный ACP-клиент в режиме просмотра.

```bash
~/work/agy-acp-client/cli.mjs watch
```

Команда показывает сообщения и действия реализатора в текущем запуске через ACP. Если активного запуска нет, она выводит последний и завершается. `Ctrl+C` останавливает только просмотр. Сообщения из отдельного интерактивного терминала `agy` в этот журнал не попадают.

---

## Сравнение сетевых режимов (Task 1.6.6)

Методика, бюджеты и состав стадий зафиксированы в [PHASE1_6_BENCHMARK.md](PHASE1_6_BENCHMARK.md).

Перед первым запуском соберите сигналинг командой `cargo build --locked -p sr2-networking --bin sr2-signaling`. Команды запускаются из корня репозитория. Для скриптов требуется Node.js 22, для проверки WASM нужен Chrome. В Linux `netem` использует `unshare`, `ip` и `tc` внутри временного сетевого пространства.

### Целевые команды сравнения (`just test-p2p`)

```bash
# Reference State Sync (без Bevy/Lightyear)
just test-p2p --mode process --scenario STATE-05 --provider reference --sync state-sync --tick-rate 30 --seed 12345 --repeat 5

# Lightyear + Avian — строгий Lockstep (W=0)
just test-p2p --mode process --scenario STATE-05 --provider lightyear --sync lockstep --tick-rate 30 --input-delay 1 --prediction-window 0 --seed 12345 --repeat 5

# Lightyear + Avian — Rollback + Prediction (W=4)
just test-p2p --mode process --scenario STATE-05 --provider lightyear --sync rollback --tick-rate 30 --input-delay 1 --prediction-window 4 --seed 12345 --repeat 5
just test-p2p --mode process --scenario ROLLBACK-01 --provider lightyear --sync rollback --tick-rate 30 --input-delay 1 --prediction-window 4 --seed 12345

# Отрицательный контроль STATE-13 (инъекция расхождения позы в Lockstep и Rollback)
just test-p2p --mode process --scenario STATE-13 --provider lightyear --sync lockstep --tick-rate 30 --input-delay 1 --prediction-window 0 --seed 12345 --save-artifacts
just test-p2p --mode process --scenario STATE-13 --provider lightyear --sync rollback --tick-rate 30 --input-delay 1 --prediction-window 4 --seed 12345 --save-artifacts
```

### Замеры в отдельных процессах

```bash
# Сборка стенда с обоими провайдерами и отдельного процесса сигналинга
CARGO_INCREMENTAL=0 cargo build --locked -p sr2-networking --bin sr2-signaling
CARGO_INCREMENTAL=0 cargo build --locked -p sr2-p2p-harness --features net-reference,net-lightyear

# Проверка анализатора без сети
node scripts/bench-network.mjs --self-test

# Пилотный прогон (5 ячеек: парный Lockstep<->Rollback, normal/app, reference, 16 юнитов, UDP tc netem)
node scripts/run-kp5-matrix.mjs --pilot --artifacts-dir target/test-artifacts/p2p

# Отдельная комната, парный прогон и повторный анализ сохранённых данных
just test-p2p --suite bench --mode process --provider lightyear --sync rollback --peers 6 --tick-rate 30 --input-delay 1 --prediction-window 8 --profile normal --seed 12345 --repeat 3
node scripts/bench-network.mjs --provider lightyear --sync rollback --compare-pair --peers 2 --hz 30 --fps 60 --delay 1 --window 4 --profile local
node scripts/bench-network.mjs --provider lightyear --sync rollback --peers 2 --hz 30 --fps 60 --delay 1 --window 4 --profile normal --impairment netem
node scripts/bench-network.mjs --analyze "$RUN_DIR"
node scripts/run-kp5-matrix.mjs --reanalyze "$MATRIX_DIR"

# Полная матрица по стадиям (A..F или all)
node scripts/run-kp5-matrix.mjs --stage A --artifacts-dir target/test-artifacts/p2p
node scripts/run-kp5-matrix.mjs --stage all --artifacts-dir target/test-artifacts/p2p

# Дополнительные проверки Phase 1.6 (журнал Avian Native <-> WASM, UDP-only netem, размеры WASM)
just wasm-lightyear
CARGO_INCREMENTAL=0 cargo build --locked -p sr2-p2p-harness --features net-lightyear --example journal
node scripts/test-avian-journal.mjs "$LOCKSTEP_JSONL" "$EXPECTED_TICKS"
scripts/netem-p2p.sh normal 12345 target/test-artifacts/p2p/netem-check -- --provider lightyear --mode process --sync rollback --scenario SEAM-01
scripts/bench-network-wasm-size.sh
```

В `RUN_DIR` укажите каталог с `summary.json`, в `MATRIX_DIR` — каталог с `matrix-manifest.json`. Для повтора журнала задайте `LOCKSTEP_JSONL` как путь к `rollback01/lockstep_ref/peer_a_ticks.jsonl` из сохранённого прогона и `EXPECTED_TICKS` как число ожидаемых тиков (150 при 30 Гц).

В `matrix-summary.md` раздельно показаны целостность и прохождение сценария (`Corr`), выполнение бюджетов (`Budget`) и допуски исходной репликации (`Ref P1.5`). Для сравнения задержек используйте прогоны без фоновой компиляции. В профилях `poor` и `extreme` выход за бюджет регистрируется как стрессовая нагрузка. Сбой старта остаётся ошибкой.
