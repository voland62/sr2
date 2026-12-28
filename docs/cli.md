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

### Сцена и физика
- `--cubes <N>` *(по умолчанию `300`)* — количество динамических кубов в сцене.
- `--tick-rate <HZ>` *(по умолчанию `15`)* — частота фиксированного тика симуляции (например `15` или `60`).
- `--no-physics` — отключает шаги Rapier3D (кубы статичны; удобно изолировать чистую стоимость рендера).

### Бенчмарки и проверки
- `--bench-frames <N>` — прогоняет `warmup + N` кадров, выводит JSON-строку `BENCH_REPORT_JSON:{...}` (`TTFF`, `avg FPS`, `1% Low FPS`, `p50/p95/p99/max ms`, `sim_tick_ms`) и завершает работу.
- `--warmup-frames <N>` *(по умолчанию `30`)* — сколько первых кадров прогрева отбросить до замера `--bench-frames`.
- `--smoke-check` — headless-прогон симуляции без окна (печатает JSON со временем тика и `SHA-256` хэшем). Работает в паре с:
  - `--ticks <N>` *(по умолчанию `120`)* — число фиксированных тиков;
  - `--cubes <N>` — число кубов;
  - `--tick-rate <HZ>` — частота тика.
- `-h` / `--help` — показать встроенную справку.

### Управление в нативном окне
- `WASD` / стрелки / зажатая ЛКМ или ПКМ — вращение орбитальной камеры.
- Колесо мыши — приближение/отдаление.
- `Space` — пауза / продолжение симуляции.
- `R` — респавн кубов со следующим seed.

### Примеры запуска
```bash
just desktop                                            # Vulkan (по умолчанию)
just desktop -gl                                        # OpenGL / EGL
just desktop -gl --no-shadows --no-msaa                 # Плавные 60 FPS на OpenGL
just desktop -vk --no-shadows --no-msaa --no-vsync      # Потолок FPS на Vulkan
just desktop -gl --cubes 1 --no-physics --bench-frames 120
just desktop --smoke-check --ticks 1000 --cubes 300 --tick-rate 60
```

---

## 2. Web-клиент (`just web-dev` / `just web-preview`)

Поддерживаются URL query-параметры для автоматизированных замеров детерминизма (используются в [scripts/bench-cross-browser.mjs](../scripts/bench-cross-browser.mjs)):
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
just wasm                   # Сборка Web WASM (dev)
just wasm-release           # Сборка Web WASM (wasm-release + wasm-opt -Oz)
just web-dev                # Vite dev-сервер (Web-клиент)
just web-build              # TypeScript typecheck + Vite production build
just build-web              # Полная релизная сборка Web (wasm-release + web-build)
```

[Тесты контракта сессии](../tools/session-contract/README.md) входят в `just check` и выполняются без сети и графики. Для проверки реальных WebRTC-пиров используется отдельный стенд `just test-p2p --mode process`.
