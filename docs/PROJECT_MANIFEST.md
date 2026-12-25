# Project Manifest: SR2 Clone (Rust/Bevy + React + Midnight)

**Goal:** Кроссплатформенный 3D RTS/Action-гибрид (клон *Space Rangers 2: Planetary Battles*) с P2P-мультиплеером и приватной крипто-экономикой.

**Target Platforms:**
- **Tier 1 (с Фазы 0):** **Web** (`wasm32-unknown-unknown`, WebGPU / WebGL2) + **Native Linux** (`x86_64-unknown-linux-gnu`, Vulkan / Wayland / X11).
- **Tier 2 (после стабилизации геймплея):** **Android** (`aarch64-linux-android`, Vulkan / GLES 3.0+, `cargo-ndk` + `GameActivity`).

**Stack:**
- **Core & Render:** Rust + Bevy (`wgpu`: WebGPU/WebGL2 в браузере, Vulkan на Linux/Android; базовый рендер в пределах общего знаменателя WebGL2/GLES 3.0 + пресеты качества).
- **Physics:** Rapier3D (`enhanced-determinism`, `libm`), фиксированный шаг симуляции (`FixedUpdate` 15/60 Гц) + визуальная интерполяция `Lerp(prev, curr, alpha)` на частоте рендера.
- **Navigation:** `oxidized_navigation` + `bevy_landmass` (тайловый NavMesh и локальный обход агентов).
- **Networking & AI:** `matchbox_socket` (WebRTC DataChannels P2P: браузерный WebRTC + нативный `webrtc-rs` с `rustls` и STUN/TURN) + Lockstep + Host-Authoritative AI (`crates/ai-core` + платформенный `AiBridge`: Web Worker в Web, `std::thread` на Linux/Android).
- **UI Strategy:** Единый кроссплатформенный игровой UI на **`bevy_ui` + `bevy_ui_widgets` + `bevy_feathers`** (встроенные в Bevy 0.20: `text_input`, `button`, `scrollarea`, `tabs`, `dialog`, `virtual_keyboard`), работающий одинаково в **Web**, **Native Linux** и будущем **Android** поверх контракта `crates/protocol` (`UiCommand` / `HudSnapshot`). В **Web (`apps/game-client`)** React/Vite сохраняется только как тонкая оболочка: потоковый прелоадер **`SR2 Loading...`** + хост `<canvas>` + будущий мост к Midnight TS SDK / Lace.
- **Blockchain:** Midnight (`Compact` + Midnight TS SDK + Lace Wallet), изолированный за `ChainAdapter`. *Task 0.4 (дымовой тест на счётчике) временно отложен до отдельной команды; `MockChainAdapter` для нативных сборок; полная интеграция — в Фазе 6.*

**Infrastructure:** Cargo Workspace (Rust) + pnpm Workspace (TS/Contracts), Nix Flakes + `nix-direnv`.
**VCS:** Единый Git-репозиторий, атомарные коммиты (Conventional Commits).

---

## 1. Environment Strategy (`nix-direnv`)

Среда разработки полностью изолирована в корневом [flake.nix](../flake.nix) и автоматически подхватывается терминалом и редакторами через [.envrc](../.envrc) (`use flake`).

В `devShells.default` (Web + Native Linux) входят:
- **VCS & Build:** `git`, `just`, `gnumake`, `pkg-config`, `clang`, `lld`.
- **Rust / WASM:** стабильный Rust toolchain (`rust-overlay`) с таргетом `wasm32-unknown-unknown`, `rust-analyzer`, `clippy`, `rustfmt`, `wasm-pack`, `wasm-bindgen-cli`, `binaryen` (`wasm-opt`), `brotli`.
- **Native Bevy deps:** `udev`, `alsa-lib`, `vulkan-loader`, `libx11`/`libxcursor`/`libxi`/`libxrandr`, `libxkbcommon`, `wayland` (с настроенным `LD_LIBRARY_PATH` для локального запуска и тестов на Linux).
- **Frontend & Midnight SDK:** `nodejs_22`, `pnpm`, `bashInteractive`.

> **Примечания:**
> - Для Android-сборки позже добавляется отдельный опциональный shell **`devShells.android`** (`nix develop .#android`) с `androidenv.composeAndroidPackages`, `cargo-ndk`, `aarch64-linux-android`, `jdk17`, `adb`, чтобы не раздувать `default` shell гигабайтами SDK/NDK.
> - Компилятор Compact (`compactc`) и локальный Midnight Proof Server (через `docker-compose.yml`) подключаются в `contracts/` для Фазы 0.4 и Фазы 6.

---

## 2. Project Architecture (Cargo + pnpm Workspaces)

```text
/ (git root)
├── .envrc                     # use flake
├── flake.nix                  # Единая среда разработки (default: Web+Linux; позже android)
├── justfile                   # Единый раннер задач (Rust / Web / Linux / позже Android)
├── Cargo.toml                 # Корневой Cargo Workspace
├── pnpm-workspace.yaml        # Корневой pnpm Workspace
├── docker-compose.yml         # Локальный Midnight Proof Server (для Фазы 0.4 и 6)
├── docs/
│   └── PROJECT_MANIFEST.md    # Этот документ
│
├── crates/                    # === RUST (Общее ядро и платформенные входы) ===
│   ├── protocol/              # (rlib) Контракты: UiCommand, HudSnapshot, PlayerCommand, NetMessage, Blueprint.
│   ├── simulation/            # (rlib) Чистая логика: ECS, Rapier3D (deterministic), libm, SHA-256 хэш.
│   │                          # ПРАВИЛО: Ноль зависимостей от рендера, winit, web-sys и std-тригонометрии.
│   ├── ai-core/               # (rlib) Чистая логика ИИ: Behavior Trees + NavMesh-агент (без web-sys и потоков).
│   ├── networking/            # (rlib) Обёртка над matchbox_socket (Web + Native), Lockstep, Host Election.
│   ├── client-bevy/           # (rlib) Общая 3D-сцена Bevy, камеры, интерполяция, PlatformConfig (БЕЗ wasm-bindgen).
│   ├── ui-bevy/               # (rlib) Единый кроссплатформенный игровой HUD/меню на bevy_ui + bevy_ui_widgets + bevy_feathers.
│   ├── app-web/               # (cdylib) Тонкий WASM-вход: wasm-bindgen, <canvas>, мост UI/bench <-> JS, WebWorkerAiBridge.
│   ├── ai-worker-wasm/        # (cdylib, Фаза 5) Тонкая WASM-обёртка над ai-core для Web Worker.
│   ├── app-desktop/           # (bin) Нативный Linux-вход (Vulkan/OpenGL, NativeThreadAiBridge, CLI-флаги).
│   └── app-android/           # (cdylib, Tier 2) Тонкий #[bevy_main] вход под cargo-ndk.
│
├── contracts/                 # === MIDNIGHT (Compact) ===
│   └── counter-smoke/         # Фаза 0.4 (отложена): минимальный счетчик (+1) для дымового теста.
│                              # В Фазе 6 заменяется/расширяется боевым контрактом sr2-arena.
│
├── tools/                     # === ВЫДЕЛЕННЫЕ HEADLESS-ХАРНЕССЫ ПОДСИСТЕМ (zero-Bevy) ===
│   └── p2p-harness/           # E2E-харнесс P2P WebRTC networking & state sharing + интерактивный бот (`just test-p2p`, `just p2p-bot`).
│
└── apps/                      # === ОБОЛОЧКИ И УТИЛИТЫ ===
    ├── game-client/           # Vite + React: тонкая Web-оболочка (прелоадер SR2 Loading... + <canvas> + будущий Midnight Connector).
    ├── asset-viewer/          # Стенд просмотра моделей роботов и карт (Web и/или нативно через app-desktop).
    └── android/               # (Tier 2) Минимальный Gradle-проект (GameActivity + jniLibs/).
```

**Принцип разделения UI и платформ:**
- `crates/client-bevy` (`rlib`) не содержит платформенных зависимостей (`wasm-bindgen`, `winit`-специфики DOM) и принимает `PlatformConfig` + абстрактный канал `UiCommand` / `HudSnapshot` из `crates/protocol`.
- `crates/ui-bevy` (`rlib`) реализует единый кроссплатформенный игровой UI (`bevy_ui` + `bevy_ui_widgets` + `bevy_feathers`) поверх тех же контрактов `crates/protocol`, одинаково работая в Web, Native Linux и будущем Android.
- В **Web (`app-web` + `apps/game-client`)**: `wgpu` рендерит сцену и `bevy_ui` напрямую в `<canvas id="game-canvas">` (Zero-Copy); React-слой отвечает только за потоковый прелоадер **`SR2 Loading...`** (и в Фазе 6 — за мост к Midnight TS SDK / Lace).
- В **Native Linux (`app-desktop`)** и **Android (`app-android`)**: прямой нативный рендер (Vulkan/GLES) без WebView-прослоек; взаимодействие с UI и блокчейном идёт через те же доменные контракты (`protocol`, `ChainAdapter`).

---

## 3. Implementation Phases

### Phase 0: Технический стенд и замеры ("Falling Cubes + On-Chain Counter")
**Goal:** Подтвердить жизнеспособность мультитаргетного стека Bevy (Web WASM + Native Linux) + React + Rapier + Midnight реальными замерами до начала разработки игровой логики.
**Deliverable:** Сцена с 300 падающими физическими кубами в браузере (с React-оверлеем и кнопкой инкремента on-chain счётчика Midnight) и на нативном Linux, плюс протокол замеров производительности и кросс-платформенного детерминизма.

- **Task 0.1: Инициализация каркаса**
  - **Subtask 0.1.1:** Создать `flake.nix`, `.envrc`, активировать `direnv allow`, сделать первый коммит.
  - **Subtask 0.1.2:** Настроить корневые `Cargo.toml` (`crates/protocol`, `crates/simulation`, `crates/client-bevy`, `crates/app-web`, `crates/app-desktop`) и `pnpm-workspace.yaml` (`apps/game-client`, `contracts/counter-smoke`).
  - **Subtask 0.1.3:** Настроить сборку `crates/app-web` через `wasm-pack` в пакет, импортируемый из Vite (`apps/game-client`), и проверить сборку/запуск нативного `crates/app-desktop` на Linux.
- **Task 0.2: Мост Bevy Canvas + React Overlay (и нативный запуск Linux)**
  - **Subtask 0.2.1:** Запустить общую сцену `client-bevy` с плоскостью и 300 физическими кубами (`rapier3d`) как в `<canvas id="game-canvas">` (`app-web`), так и в нативном окне Linux (`app-desktop`).
  - **Subtask 0.2.2:** Наложить поверх `<canvas>` React-слой (`pointer-events: none` на контейнере, `pointer-events: auto` на виджетах).
  - **Subtask 0.2.3:** Реализовать обмен данными через `crates/protocol`: редкие `UiCommand` (пауза, респавн кубов) и `HudSnapshot` в Zustand на 10 Гц (FPS, время тика, число тел).
  - **Subtask 0.2.4:** Решить перехват ввода в Web: текстовый `input` и скроллируемый список в React не должны дёргать камеру/управление в Bevy.
- **Task 0.3: Бенчмарк производительности и детерминизма**
  - **Subtask 0.3.1:** Реализовать фиксированный шаг симуляции (15 Гц и 60 Гц) с визуальной интерполяцией и расчётом SHA-256 хэша позиций/скоростей всех 300 тел.
  - **Subtask 0.3.2:** Прогнать 1000 фиксированных тиков с одним seed в **Chromium**, **Firefox** и **Native Linux (`x86_64`)** — убедиться в бит-в-бит совпадении итогового SHA-256 хэша между всеми тремя средами.
  - **Subtask 0.3.3:** Замерить время 1 тика (цель: `< 8 мс`), 1% Low FPS, вес релизного WASM после `wasm-opt -Oz + Brotli` и время инкрементальной пересборки (WASM и Linux).
- **Task 0.4: Дымовой тест Midnight (On-Chain Counter) — *[ОТЛОЖЕНО до отдельной команды]***
  - **Subtask 0.4.1:** Написать минимальный Compact-контракт `counter-smoke` с одним публичным полем `count: Counter` и действием `increment()`.
  - **Subtask 0.4.2:** Скомпилировать контракт, поднять локальный Proof Server (`docker-compose.yml`), подключить сгенерированные TS-биндинги и Midnight SDK в `apps/game-client`.
  - **Subtask 0.4.3:** Добавить в React-панель кнопку «Connect Wallet» и кнопку «Increment On-Chain Counter» с отображением текущего значения из блокчейна.
  - **Subtask 0.4.4:** Зафиксировать рабочую конфигурацию Vite для двух WASM (Bevy + Midnight) и заморозить крипто-слой до Фазы 6 (на нативных таргетах использовать `MockChainAdapter`).

### Phase 1: Фундамент ("Walking Cube + P2P WebRTC + `bevy_ui`")
**Goal:** Отделённая от рендера арена с «ходячими кубами» (фиксированный тик **15 Гц** + интерполяция), ранний P2P-мультиплеер WebRTC (`matchbox_socket`) без жёсткого лимита пиров (целевой ориентир матча — до 6 участников включая ботов), единый игровой HUD на `bevy_ui`/`bevy_feathers` и задел для переключения камер (`Space`: RTS ↔ First-Person).
**Deliverable:** Несколько окон браузера (и нативный Linux) подключаются в одну P2P-комнату по `Room ID` (ввод через `bevy_ui` `text_input`); каждому игроку выдаётся цветной куб в случайной точке квадратного поля; игрок управляет своим кубом (`WASD`), переключает камеру (`Space`) и в реальном времени видит движения остальных участников. В Web остаётся потоковый прелоадер `SR2 Loading...` + `<canvas>`.

- **Task 1.1: Чистое ядро арены (`crates/protocol` + `crates/simulation`)**
  - **Subtask 1.1.1:** Реализовать в `crates/simulation` квадратное тестовое поле (`ArenaSim`) на фиксированном тике **15 Гц**, игроков в `BTreeMap<PlayerId, ...>`, детерминированный спавн цветного куба (`ChaCha8Rng`), движение `WASD` через `libm` (без `std`-тригонометрии) и столкновения/границы поля.
  - **Subtask 1.1.2:** Добавить сериализуемый `ArenaSnapshot` для позднего подключения в комнату (`join-in-progress`), канонический SHA-256 хэш и headless unit-тесты (`just test-rust`).
- **Task 1.2: WebRTC P2P-комната (`crates/networking` + `matchbox_server`)**
  - **Subtask 1.2.1:** Подключить `matchbox_socket` (WebRTC DataChannels для Web и Native Linux с `rustls`) без жёсткого лимита пиров (рабочий ориентир — 6 игроков) + детерминированный Host Election и локальный сигналинг (`just signaling`).
  - **Subtask 1.2.2:** Реализовать синхронизацию входа/выхода игроков (выдача цвета и позиции спавна, передача `ArenaSnapshot` новым пирам) и рассылку команд/вводов движения по WebRTC с периодической сверкой SHA-256.
- **Task 1.3: 3D-сцена, камеры и единый `bevy_ui` HUD (`crates/client-bevy` + `crates/ui-bevy`)**
  - **Subtask 1.3.1:** Отобразить квадратное поле и цветные кубы всех подключённых игроков с визуальной интерполяцией `Lerp(prev, curr, alpha)` между 15 Гц тиками.
  - **Subtask 1.3.2:** Реализовать переключение камеры по `Space` (стратегический RTS-вид сверху ↔ вид от первого лица из своего куба — задел для Фазы 2).
  - **Subtask 1.3.3:** Реализовать единый HUD на `bevy_ui` / `bevy_feathers` (поле ввода `Room ID` через официальный `text_input`, кнопки `Join`/`Leave`/`Solo`, список игроков с цветами, режим камеры, FPS/тик/хэш) для Web и Linux; в `apps/game-client` оставить только прелоадер `SR2 Loading...` и `<canvas>`.
- **Task 1.4: RTS выделение и клик-приказы поверх P2P**
  - **Subtask 1.4.1:** Реализовать рейкаст клика по земле, выделение юнита кликом/рамкой и приказ перемещения в точку в RTS-режиме с синхронизацией по P2P.

### Phase 2: Прямое управление ("The Pilot")
**Goal:** Переключение между стратегическим режимом и прямым управлением выбранным роботом (`WASD` + стрельба).
**Deliverable:** Можно вселиться в любого своего робота, кататься на физике Rapier, вращать башней и стрелять снарядами.

- **Task 2.1: Абстракция ввода и режимов камеры**
  - **Subtask 2.1.1:** Подключить `leafwing-input-manager` с привязкой строго к семантическим действиям (`CameraPan`, `CameraZoom`, `PrimarySelect`, `IssueOrder`, `PilotMove`, `PilotAim`, `Fire`) для будущей поддержки тача и геймпадов (Android/Linux).
  - **Subtask 2.1.2:** Реализовать плавное переключение камеры: RTS (сверху) ↔ Direct Control (от третьего/первого лица).
- **Task 2.2: Физика управления и стрельба**
  - **Subtask 2.2.1:** Реализовать движение в Direct Control через силы и крутящий момент (`ExternalForce` / `ExternalImpulse`) в Rapier.
  - **Subtask 2.2.2:** Добавить независимое наведение башни по лучу мыши/прицела и спавн физических снарядов с детерминированным расчётом попадания и урона.

### Phase 3: База, экономика и конструктор ("The Engineer")
**Goal:** Полный цикл «добыча ресурсов → пауза на базе → сборка чертежа модульного робота → производство».
**Deliverable:** Открывается конструктор роботов на `bevy_ui` с живым 3D-превью из Bevy (`RenderTarget::Image`); собранный чертёж сходит с конвейера базы.

- **Task 3.1: Схема модульного робота**
  - **Subtask 3.1.1:** Описать JSON/Rust-схему чертежа в `crates/protocol` (шасси + корпус + слоты оружия + модули) и пересчёт массы, скорости, HP и стоимости.
  - **Subtask 3.1.2:** Реализовать сборку составной иерархии мешей и физических коллайдеров в `client-bevy` / `simulation`.
- **Task 3.2: Режим базы и конструктор**
  - **Subtask 3.2.1:** Реализовать суб-режим выбора базы: постановка симуляции на паузу (в сингле), открытие экрана конфигурации роботов и турелей.
  - **Subtask 3.2.2:** Реализовать 3D-превью собираемого робота через вторую камеру Bevy (`Camera.viewport` под прозрачное окно в React либо `RenderTarget::Image` в Bevy UI).
  - **Subtask 3.2.3:** Выделить `apps/asset-viewer` (Web и/или нативный режим `app-desktop`) для автономного тестирования чертежей и моделей.
- **Task 3.3: Игровая экономика КР2**
  - **Subtask 3.3.1:** Добавить ресурсные точки (заводы/шахты), захват контроля и начисление ресурсов по тикам.
  - **Subtask 3.3.2:** Добавить очередь производства на базе и установку/апгрейд турелей вокруг баз.

### Phase 4: Ландшафт и навигация ("The Explorer")
**Goal:** Пересечённая местность с высотами, препятствиями и автоматическим обходом по NavMesh.
**Deliverable:** Роботы уверенно обходят скалы и постройки в RTS-режиме и физически взаимодействуют с рельефом в Direct Control.

- **Task 4.1: Рельеф (Heightmap)**
  - **Subtask 4.1.1:** Загрузка карт высот (heightmap) для генерации меша ландшафта и статического `HeightField`-коллайдера в `rapier3d` (текстуры с прицелом на KTX2 / Basis Universal для Web/Linux/Android).
  - **Subtask 4.1.2:** Добавить влияние уклона местности на скорость роботов (в зависимости от типа шасси).
- **Task 4.2: Навигация (`oxidized_navigation` + `bevy_landmass`)**
  - **Subtask 4.2.1:** Генерация тайлового NavMesh по геометрии ландшафта и зданий (с проверкой кросс-платформенного детерминизма).
  - **Subtask 4.2.2:** Реализовать систему следования по пути (RTS-режим) с физическим разрешением столкновений юнитов друг с другом и локальным обходом агентов.

### Phase 5: P2P-мультиплеер и ИИ ("The Commander")
**Goal:** Децентрализованный кроссплатформенный бой нескольких живых игроков (Web ↔ Linux ↔ Android) + ИИ-фракции без центрального игрового сервера.
**Deliverable:** Два клиента (в том числе браузер + нативный Linux) играют полный матч по WebRTC с общим ИИ и автоматическим контролем рассинхрона.

- **Task 5.1: WebRTC и выборы хоста (`crates/networking`)**
  - **Subtask 5.1.1:** Обернуть `matchbox_socket` (с `rustls` и поддержкой конфигурируемых STUN/TURN-серверов) с надёжными DataChannels и обменом командами.
  - **Subtask 5.1.2:** Реализовать Host Election (детерминированный выбор хоста для ИИ) и Host Migration при обрыве связи.
- **Task 5.2: ИИ в отдельном потоке (`crates/ai-core` + `AiBridge`)**
  - **Subtask 5.2.1:** Реализовать платформонезависимые Behavior Trees (патруль, захват ресурсов, атака, отступление, заказ юнитов на базе) в `crates/ai-core`.
  - **Subtask 5.2.2:** Подключить `AiBridge`: `WebWorkerAiBridge` (`crates/ai-worker-wasm`) для Web и `NativeThreadAiBridge` (`std::thread`) для Linux/Android; рассылать приказы ИИ по сети как обычные команды игрока.
- **Task 5.3: Lockstep и детектор десинка**
  - **Subtask 5.3.1:** Интегрировать буфер входящих команд по номерам тиков (Lockstep) в цикл `FixedUpdate`.
  - **Subtask 5.3.2:** Включить периодический обмен SHA-256 хэшами состояния (раз в N тиков) с немедленной фиксацией рассинхрона.

### Phase 6: Экономика и прогрессия Midnight ("The Tycoon")
**Goal:** Полноценная интеграция игровых активов, дропов и таблицы лидеров на Midnight после стабилизации геймплея.
**Deliverable:** Приватный ангар чертежей/модулей, публичный Scoreboard и выдача игровых дропов по итогам матча.

- **Task 6.1: Смарт-контракты (`contracts/sr2-arena`)**
  - **Subtask 6.1.1:** Заменить тестовый `counter-smoke` на боевые Compact-контракты: публичный `ledger` (Scoreboard, параметры дропов) и `private state` (инвентарь модулей/чертежей, NFT-ассеты).
  - **Subtask 6.1.2:** Реализовать механизм Commit-Reveal для скрытой фиксации стартовой сборки перед матчем.
- **Task 6.2: Античит, финализация матча и кроссплатформенный `ChainAdapter`**
  - **Subtask 6.2.1:** Реализовать взаимную подпись итога матча (`Co-Signed Match Result`: ID матча, победитель, финальный `state hash` из `crates/simulation`).
  - **Subtask 6.2.2:** Подключить отправку подписанного итога в контракт через `ChainAdapter` (в Web — Lace/Midnight TS SDK; в Linux — External Browser Signing или Rust SDK; в Android — deep-link/WalletConnect + удалённый/self-hosted Proof Server).

### Tier 2 Milestone: Порт на Android (`aarch64-linux-android`)
- Добавить `devShells.android` в `flake.nix` (`androidenv.composeAndroidPackages`, `cargo-ndk`, `aarch64-linux-android`, `jdk17`, `adb`).
- Подключить `crates/app-android` (`#[bevy_main]`) + минимальный `apps/android` (Gradle `GameActivity`, `INTERNET`/`ACCESS_NETWORK_STATE`, `wss://` сигналинг).
- Добавить тач-раскладки в `leafwing-input-manager` (pinch-to-zoom, 2-finger pan/rotate, twin-stick для Direct Control), мобильный пресет графики (`Mobile`) и проверку детерминизма `aarch64 ↔ x86_64 ↔ wasm32`.

---

## 4. Development Principles

1. **Strict Separation:** `crates/simulation` никогда не зависит от `bevy_render`, `winit`, `web-sys` или DOM. `crates/client-bevy` (`rlib`) не зависит от `wasm-bindgen` или платформенных entrypoint-деталей. Вся симуляция обязана запускаться в `cargo test` на Linux.
2. **Cross-Platform Determinism First:** Фиксированный тик (`FixedUpdate`), `rapier3d` с `enhanced-determinism` (без `simd*` и `parallel`), `rand_chacha` с общим seed, `libm` вместо `std`-тригонометрии, `BTreeMap`/детерминированный `IndexMap` вместо `HashMap`, запрет `-C target-cpu=native` для `simulation`, сортировка сущностей по `UnitId`.
3. **UI-Agnostic & Thin Bridge:** Весь обмен с UI идёт строго через `crates/protocol` (`UiCommand` / `HudSnapshot` на 5–10 Гц). Никаких покадровых пересылок трансформов через границу WASM ↔ JS.
4. **Crypto Isolation:** Все операции с блокчейном изолированы за `ChainAdapter`. В Фазе 0 проверяется только связка сборки/кошелька на простом счётчике (+1) в Web. До завершения Фаз 1–5 крипто-логика не мешает итерациям по геймплею и нативным сборкам.
5. **Atomic Commits:** Каждая выполненная задача/подзадача фиксируется отдельным коммитом в формате Conventional Commits (`feat(sim): ...`, `bench(phase0): ...`, `chore(nix): ...`).

---

## 5. Testing Policy

Тестирование строится по прагматичной 4-уровневой пирамиде с запуском по уровням через [justfile](../justfile) (без дробления `justfile` на десятки рецептов под каждую подсистему — точечный запуск делается через опциональный фильтр `[pkg] [filter]`):

| Уровень | Команда | Инструмент | Что проверяет | Когда запускается |
| :--- | :--- | :--- | :--- | :--- |
| **1. Rust Unit (Core)** | `just test-rust [pkg] [filter]` | `cargo test` | Чистые крейты (`sr2-simulation`, `sr2-protocol`, позже `ai-core`, `networking`): детерминизм, физика, экономика, JSON-контракты, Lockstep. | **Обязательно перед каждым коммитом** (входит в `just check`, выполняется `< 1–2 с`). |
| **2. Cross-Target Determinism** | `just test-determinism` | `cargo test` + `sr2-app-desktop --smoke-check` | Инвариант кросс-платформенного детерминизма: headless `simulation` + сборка `simulation` под `wasm32` (без `web-sys`) + сверка SHA-256 с эталоном. | Перед коммитами, затрагивающими `simulation` / `protocol` / `rapier3d`. |
| **2.5. Subsystem Harnesses (`tools/*`)** | `just test-p2p [filter]` | Выделенные headless-харнессы (`tools/p2p-harness`, zero-Bevy) | Реальные E2E-сценарии подсистем без запуска рендера: WebRTC full-mesh (2–6 пиров), консистентность цветов/состояния, `join-in-progress`, RTS-приказы, host migration. | При любых изменениях в подсистемах (`networking`, синхронизация состояния) и в `just test-all`. |
| **3. Frontend Unit** *(с Фазы 3)* | `just test-ui` | `Vitest` | Чистая TS-логика (Zustand store, валидация чертежей конструктора, парсеры). Без избыточных тестов ради вёрстки/CSS. | При наличии нетривиальной логики в `apps/game-client` (начиная с Фазы 3). |
| **4. Browser E2E** *(с Фазы 0.2–0.3)* | `just test-e2e` | `Playwright` (Chromium + Firefox) | Загрузка WASM без ошибок консоли, изоляция ввода React ↔ Bevy (Task 0.2.4), авто-сверка SHA-256 **Chromium ↔ Firefox ↔ Native Linux** (Task 0.3.2). | На чекпоинтах фаз и при изменениях моста WASM ↔ JS / рендера. |

**Обязательные правила:**
1. Каждая новая механика или контракт в `crates/simulation` и `crates/protocol` сопровождается минимум одним headless unit-тестом.
2. Нововведения в подсистемах сначала верифицируются на быстрых выделенных headless-харнессах (`tools/*`, например `just test-p2p`), затем интегрируются в игровые бинарники.
3. Перед каждым коммитом обязан проходить `just check` (`test` + `desktop-check` + `web-typecheck`).
4. Полный прогон всех уровней (включая харнессы и E2E) выполняется командой `just test-all`.

