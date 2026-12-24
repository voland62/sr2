# Project Manifest: SR2 Clone (Rust/Bevy + React + Midnight)

**Goal:** Браузерный 3D RTS/Action-гибрид (клон *Space Rangers 2: Planetary Battles*) с P2P-мультиплеером и приватной крипто-экономикой.

**Stack:**
- **Core & Render:** Rust + Bevy (`wgpu`: WebGPU / WebGL2 напрямую в `<canvas>`, Zero-Copy).
- **Physics:** Rapier3D (`enhanced-determinism`), фиксированный шаг симуляции (`FixedUpdate` 15/60 Гц) + визуальная интерполяция `Lerp(prev, curr, alpha)` на `requestAnimationFrame`.
- **Navigation:** `oxidized_navigation` + `bevy_landmass` (тайловый NavMesh и локальный обход агентов).
- **Networking & AI:** `bevy_matchbox` (WebRTC DataChannels P2P) + Lockstep + Host-Authoritative AI (Behavior Trees в отдельном WASM Web Worker).
- **UI Overlay:** React + TypeScript + Vite + Zustand (оверлей поверх `<canvas>`, `pointer-events: none/auto`).
- **Blockchain:** Midnight (`Compact` + Midnight TS SDK + Lace Wallet). *Дымовой тест на простом счётчике в Фазе 0, полная интеграция — в Фазе 6.*

**Infrastructure:** Cargo Workspace (Rust) + pnpm Workspace (TS/Contracts), Nix Flakes + `nix-direnv`.
**VCS:** Единый Git-репозиторий, атомарные коммиты (Conventional Commits).

---

## 1. Environment Strategy (`nix-direnv`)

Среда разработки полностью изолирована в корневом [flake.nix](../flake.nix) и автоматически подхватывается терминалом и редакторами через [.envrc](../.envrc) (`use flake`).

В dev-shell входят:
- **VCS & Build:** `git`, `gnumake`, `pkg-config`, `clang`, `lld`.
- **Rust / WASM:** стабильный Rust toolchain (`rust-overlay`) с таргетом `wasm32-unknown-unknown`, `rust-analyzer`, `clippy`, `rustfmt`, `wasm-pack`, `wasm-bindgen-cli`, `binaryen` (`wasm-opt`), `brotli`.
- **Native Bevy deps:** `udev`, `alsa-lib`, `vulkan-loader`, `libX11`/`libXcursor`/`libXi`/`libXrandr`, `libxkbcommon`, `wayland` (с настроенным `LD_LIBRARY_PATH` для локального запуска и тестов на Linux).
- **Frontend & Midnight SDK:** `nodejs_22`, `pnpm`, `bashInteractive`.

> **Примечание:** компилятор Compact (`compactc`) и локальный Midnight Proof Server (через `docker-compose.yml`) подключаются в `contracts/` для Фазы 0.4 и Фазы 6.

---

## 2. Project Architecture (Cargo + pnpm Workspaces)

```text
/ (git root)
├── .envrc                     # use flake
├── flake.nix                  # Единая среда разработки
├── Cargo.toml                 # Корневой Cargo Workspace
├── pnpm-workspace.yaml        # Корневой pnpm Workspace
├── docker-compose.yml         # Локальный Midnight Proof Server (для Фазы 0.4 и 6)
├── docs/
│   └── PROJECT_MANIFEST.md    # Этот документ
│
├── crates/                    # === RUST / WASM (Игровое ядро) ===
│   ├── simulation/            # Чистая логика: ECS, Rapier3D (deterministic), хэш состояния.
│   │                          # ПРАВИЛО: Ноль зависимостей от рендера, winit и web-sys.
│   ├── ai-worker/             # Отдельный WASM-модуль для Web Worker: Behavior Trees + NavMesh.
│   ├── networking/            # bevy_matchbox (WebRTC DataChannels), Host Election, буфер тиков.
│   └── client-bevy/           # Bevy (рендер в <canvas>), камеры, интерполяция, мост WASM <-> JS.
│
├── contracts/                 # === MIDNIGHT (Compact) ===
│   └── counter-smoke/         # Фаза 0.4: минимальный счетчик (+1) для дымового теста.
│                              # В Фазе 6 заменяется/расширяется боевым контрактом sr2-arena.
│
└── apps/                      # === TYPESCRIPT / REACT (Оболочка) ===
    ├── game-client/           # Vite + React: HUD, Конструктор роботов, Zustand, Midnight Connector.
    └── asset-viewer/          # Стенд просмотра моделей роботов и карт (client-bevy в viewer-режиме).
```

**Принцип моста WASM ↔ JS (Zero-Copy Canvas Overlay):**
- `client-bevy` (`wgpu`) рендерит сцену напрямую в `<canvas id="game-canvas">` на GPU.
- React монтируется поверх `<canvas>` (`position: absolute; inset: 0; pointer-events: none;`, а на интерактивных панелях — `pointer-events: auto;`).
- Через границу WASM ↔ JS ходят только редкие UI-команды (React → Bevy) и компактные снэпшоты HUD на 5–10 Гц (Bevy → Zustand).
- Для 3D-превью в конструкторе роботов используется вторая камера Bevy с ограниченным `Camera.viewport`, выровненным под прозрачное окно внутри React-модалки.

---

## 3. Implementation Phases

### Phase 0: Технический стенд и замеры ("Falling Cubes + On-Chain Counter")
**Goal:** Подтвердить жизнеспособность стека Bevy (Canvas) + React + Rapier + Midnight реальными замерами до начала разработки игровой логики.
**Deliverable:** Сцена с 300 падающими физическими кубами в браузере, React-оверлей с телеметрией и кнопкой инкремента on-chain счётчика Midnight, протокол замеров.

- **Task 0.1: Инициализация каркаса**
  - **Subtask 0.1.1:** Создать `flake.nix`, `.envrc`, активировать `direnv allow`, сделать первый коммит.
  - **Subtask 0.1.2:** Настроить корневые `Cargo.toml` (`crates/simulation`, `crates/client-bevy`) и `pnpm-workspace.yaml` (`apps/game-client`, `contracts/counter-smoke`).
  - **Subtask 0.1.3:** Настроить сборку `crates/client-bevy` через `wasm-pack` в пакет, импортируемый из Vite (`apps/game-client`).
- **Task 0.2: Мост Bevy Canvas + React Overlay**
  - **Subtask 0.2.1:** Запустить Bevy (`wgpu`) с привязкой к `<canvas id="game-canvas">`, заспавнить плоскость и 300 физических кубов (`rapier3d`).
  - **Subtask 0.2.2:** Наложить поверх `<canvas>` React-слой (`pointer-events: none` на контейнере, `pointer-events: auto` на виджетах).
  - **Subtask 0.2.3:** Реализовать обмен данными: редкие команды React → Bevy (пауза, респавн кубов) и снэпшот телеметрии Bevy → Zustand на 10 Гц (FPS, время тика, число тел).
  - **Subtask 0.2.4:** Решить перехват ввода: текстовый `input` и скроллируемый список в React не должны дёргать камеру/управление в Bevy.
- **Task 0.3: Бенчмарк производительности и детерминизма**
  - **Subtask 0.3.1:** Реализовать фиксированный шаг симуляции (15 Гц и 60 Гц) с визуальной интерполяцией и расчётом SHA-256 хэша позиций/скоростей всех 300 тел.
  - **Subtask 0.3.2:** Прогнать 1000 фиксированных тиков с одним seed в Chromium и Firefox — убедиться в бит-в-бит совпадении итогового хэша.
  - **Subtask 0.3.3:** Замерить время 1 тика (цель: `< 8 мс`), 1% Low FPS, вес релизного WASM после `wasm-opt -Oz + Brotli` и время инкрементальной пересборки.
- **Task 0.4: Дымовой тест Midnight (On-Chain Counter)**
  - **Subtask 0.4.1:** Написать минимальный Compact-контракт `counter-smoke` с одним публичным полем `count: Counter` и действием `increment()`.
  - **Subtask 0.4.2:** Скомпилировать контракт, поднять локальный Proof Server (`docker-compose.yml`), подключить сгенерированные TS-биндинги и Midnight SDK в `apps/game-client`.
  - **Subtask 0.4.3:** Добавить в React-панель кнопку «Connect Wallet» и кнопку «Increment On-Chain Counter» с отображением текущего значения из блокчейна.
  - **Subtask 0.4.4:** Зафиксировать рабочую конфигурацию Vite для двух WASM (Bevy + Midnight) и заморозить крипто-слой до Фазы 6.

### Phase 1: Фундамент ("The Walking Cube")
**Goal:** Отделённая от рендера симуляция и базовое управление юнитом на плоскости в RTS-режиме.
**Deliverable:** Выделяемый куб-юнит, едущий по клику на плоской карте; симуляция проходит headless-тесты через `cargo test`.

- **Task 1.1: Чистое ядро (`crates/simulation`)**
  - **Subtask 1.1.1:** Вынести ECS-компоненты (`UnitId`, `SimTransform`, `Velocity`, `Health`, `MoveTarget`) и шаг `rapier3d` в `crates/simulation` без зависимостей от графики.
  - **Subtask 1.1.2:** Настроить целочисленную / fixed-point арифметику для игровых статов (HP, ресурсы, кулдауны) и детерминированный PRNG (`rand_chacha`).
- **Task 1.2: Рендер-клиент (`crates/client-bevy`)**
  - **Subtask 1.2.1:** Реализовать синхронизацию сущностей `simulation -> Bevy-меши` с интерполяцией `Lerp(prev, curr, alpha)` между тиками.
  - **Subtask 1.2.2:** Реализовать стратегическую RTS-камеру (панорамирование, зум, вращение) и рейкаст клика по земле.
- **Task 1.3: Выделение и базовые приказы**
  - **Subtask 1.3.1:** Реализовать выделение юнита кликом / рамкой и приказ перемещения в точку.
  - **Subtask 1.3.2:** Передавать данные о выделенном юните в React HUD.

### Phase 2: Прямое управление ("The Pilot")
**Goal:** Переключение между стратегическим режимом и прямым управлением выбранным роботом (`WASD` + стрельба).
**Deliverable:** Можно вселиться в любого своего робота, кататься на физике Rapier, вращать башней и стрелять снарядами.

- **Task 2.1: Абстракция ввода и режимов камеры**
  - **Subtask 2.1.1:** Подключить `leafwing-input-manager` для маппинга действий RTS и Direct Control.
  - **Subtask 2.1.2:** Реализовать плавное переключение камеры: RTS (сверху) ↔ Direct Control (от третьего/первого лица).
- **Task 2.2: Физика управления и стрельба**
  - **Subtask 2.2.1:** Реализовать движение в Direct Control через силы и крутящий момент (`ExternalForce` / `ExternalImpulse`) в Rapier.
  - **Subtask 2.2.2:** Добавить независимое наведение башни по лучу мыши и спавн физических снарядов с детерминированным расчётом попадания и урона.

### Phase 3: База, экономика и конструктор ("The Engineer")
**Goal:** Полный цикл «добыча ресурсов → пауза на базе → сборка чертежа модульного робота → производство».
**Deliverable:** В React-оверлее открывается конструктор роботов с живым 3D-превью из Bevy; собранный чертёж сходит с конвейера базы.

- **Task 3.1: Схема модульного робота**
  - **Subtask 3.1.1:** Описать JSON/Rust-схему чертежа (шасси + корпус + слоты оружия + модули) и пересчёт массы, скорости, HP и стоимости.
  - **Subtask 3.1.2:** Реализовать сборку составной иерархии мешей и физических коллайдеров в `client-bevy` / `simulation`.
- **Task 3.2: Режим базы и React-конструктор**
  - **Subtask 3.2.1:** Реализовать суб-режим выбора базы: постановка симуляции на паузу (в сингле), открытие экрана конфигурации роботов и турелей.
  - **Subtask 3.2.2:** Реализовать 3D-превью собираемого робота через вторую камеру Bevy с ограниченным `Camera.viewport`, выровненным под прозрачное окно в React-модалке.
  - **Subtask 3.2.3:** Выделить `apps/asset-viewer` для автономного тестирования чертежей и моделей.
- **Task 3.3: Игровая экономика КР2**
  - **Subtask 3.3.1:** Добавить ресурсные точки (заводы/шахты), захват контроля и начисление ресурсов по тикам.
  - **Subtask 3.3.2:** Добавить очередь производства на базе и установку/апгрейд турелей вокруг баз.

### Phase 4: Ландшафт и навигация ("The Explorer")
**Goal:** Пересечённая местность с высотами, препятствиями и автоматическим обходом по NavMesh.
**Deliverable:** Роботы уверенно обходят скалы и постройки в RTS-режиме и физически взаимодействуют с рельефом в Direct Control.

- **Task 4.1: Рельеф (Heightmap)**
  - **Subtask 4.1.1:** Загрузка карт высот (heightmap) для генерации меша ландшафта и статического `HeightField`-коллайдера в `rapier3d`.
  - **Subtask 4.1.2:** Добавить влияние уклона местности на скорость роботов (в зависимости от типа шасси).
- **Task 4.2: Навигация (`oxidized_navigation` + `bevy_landmass`)**
  - **Subtask 4.2.1:** Генерация тайлового NavMesh по геометрии ландшафта и зданий.
  - **Subtask 4.2.2:** Реализовать систему следования по пути (RTS-режим) с физическим разрешением столкновений юнитов друг с другом и локальным обходом агентов.

### Phase 5: P2P-мультиплеер и ИИ ("The Commander")
**Goal:** Децентрализованный бой нескольких живых игроков + ИИ-фракции без центрального игрового сервера.
**Deliverable:** Два браузера играют полный матч по WebRTC с общим ИИ и автоматическим контролем рассинхрона.

- **Task 5.1: WebRTC и выборы хоста (`crates/networking`)**
  - **Subtask 5.1.1:** Интегрировать `bevy_matchbox` с надёжными DataChannels и обменом командами.
  - **Subtask 5.1.2:** Реализовать Host Election (детерминированный выбор хоста для ИИ) и Host Migration при обрыве связи.
- **Task 5.2: ИИ в отдельном потоке (`crates/ai-worker`)**
  - **Subtask 5.2.1:** Реализовать Behavior Trees (патруль, захват ресурсов, атака, отступление, заказ юнитов на базе) в крейте `ai-worker`.
  - **Subtask 5.2.2:** Скомпилировать `ai-worker` как отдельный WASM-модуль, запускаемый в Web Worker на машине выбранного хоста, и рассылать его приказы по сети как обычные команды игрока.
- **Task 5.3: Lockstep и детектор десинка**
  - **Subtask 5.3.1:** Интегрировать буфер входящих команд по номерам тиков (Lockstep) в цикл `FixedUpdate`.
  - **Subtask 5.3.2:** Включить периодический обмен SHA-256 хэшами состояния (раз в N тиков) с немедленной фиксацией рассинхрона.

### Phase 6: Экономика и прогрессия Midnight ("The Tycoon")
**Goal:** Полноценная интеграция игровых активов, дропов и таблицы лидеров на Midnight после стабилизации геймплея.
**Deliverable:** Приватный ангар чертежей/модулей, публичный Scoreboard и выдача игровых дропов по итогам матча.

- **Task 6.1: Смарт-контракты (`contracts/sr2-arena`)**
  - **Subtask 6.1.1:** Заменить тестовый `counter-smoke` на боевые Compact-контракты: публичный `ledger` (Scoreboard, параметры дропов) и `private state` (инвентарь модулей/чертежей, NFT-ассеты).
  - **Subtask 6.1.2:** Реализовать механизм Commit-Reveal для скрытой фиксации стартовой сборки перед матчем.
- **Task 6.2: Античит и финализация матча**
  - **Subtask 6.2.1:** Реализовать взаимную подпись итога матча (`Co-Signed Match Result`: ID матча, победитель, финальный `state hash` из `crates/simulation`).
  - **Subtask 6.2.2:** Подключить отправку подписанного итога в контракт для обновления Scoreboard и минта/выдачи дропов в кошелёк игрока.

---

## 4. Development Principles

1. **Strict Separation:** `crates/simulation` никогда не зависит от `bevy_render`, `winit`, `web-sys` или DOM. Вся симуляция обязана запускаться в `cargo test` на Linux.
2. **Determinism First:** Фиксированный тик (`FixedUpdate`), `rapier3d` с `enhanced-determinism`, `rand_chacha` с общим seed, целочисленная логика статов и сортировка сущностей по `UnitId`.
3. **Thin WASM ↔ JS Bridge:** Никаких покадровых пересылок трансформов в JS. Через границу идут только UI-команды и снэпшоты состояния HUD на 5–10 Гц.
4. **Crypto Isolation:** В Фазе 0 проверяется только связка сборки/кошелька на простом счётчике (+1). До завершения Фаз 1–5 крипто-логика не мешает итерациям по геймплею.
5. **Atomic Commits:** Каждая выполненная задача/подзадача фиксируется отдельным коммитом в формате Conventional Commits (`feat(sim): ...`, `bench(phase0): ...`, `chore(nix): ...`).
