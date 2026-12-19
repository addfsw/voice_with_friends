# Дизайн-спецификация: редизайн 1-на-1 чатов со встроенными звонками и исправление находок аудита

**Дата:** 2026-12-19  
**Проект:** «Поигрулькины» (`voice_with_friends`, `io.github.addfsw.poigrulkiny`)

---

## 1. Контекст и цель

Проект прошёл полный аудит по всем подсистемам (Rust `proto`/`nat`/`server`/`client`/`app`, ванильный JS/HTML/CSS UI, Android Kotlin/Gradle). Все текущие проверки зелёные (`cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings`, 132 Rust-теста, 12 JS-тестов), однако выявлены 5 критических и 34 высоких бага, а также значительные резервы оптимизации CPU/RAM/батареи и размера сборок.

Одновременно нужно упростить и улучшить UX раздела **«Чаты»**:
- Сейчас чаты поддерживают и личный, и групповой режимы («Семейная группа»), а запуск звонка из чата выкидывает пользователя в экран игровой комнаты (`#room-view`) со вторым отдельным чатом комнаты, плитками/списком, кодом сервера и скачком через `#connect-view` при завершении звонка.
- Пользователь хочет **личные чаты строго 1-на-1** и **звонок прямо внутри этого же экрана чата** (как в Telegram: на первом плане видео или аватар собеседника, поверх миниатюра своей камеры PiP, с возможностью свернуть звонок в плашку и переписываться в том же E2EE-чате без разрыва связи).
- Раздел **«Комнаты»** (голосовые/видеокомнаты для компаний друзей на 2–16 человек, LAN-поиск, пароли, модерация, показ экрана) остаётся без концептуальных изменений.

Перестройка чатов и звонков напрямую снимает целый пласт проблем аудита на стыке `channels.js` ↔ `app.js`/`#room-view` и в групповой сигнализации, поэтому оба направления проектируются и выполняются согласованно.

---

## 2. Цели, не-цели и анти-цели

### Цели
1. Перевести приватные чаты строго в формат **1-на-1** (`max_peers = 2`, без создания и интерфейса групповых чатов), сохранив обратную совместимость чтения старых `channels.json`, `poich-...` и `poidev-...`.
2. Реализовать **встроенный экран звонка внутри `#channel-view`** в стиле Telegram:
   - на первом плане — видео собеседника во весь экран (или крупный аватар + статус/таймер при аудиозвонке / выключенной камере);
   - поверх в углу — миниатюра своей камеры (PiP);
   - сворачивание звонка в компактную верхнюю плашку внутри `#channel-view`, чтобы переписываться в том же E2EE-чате прямо во время звонка;
   - завершение звонка просто закрывает сцену звонка и оставляет пользователя в этом же чате.
3. Исправить все ошибки аудита, перечисленные в §5–§6 ниже (**список в §5–§7 является полным и исчерпывающим объёмом работ** — внешние документы для планирования не требуются).
4. Реализовать оптимизации видео-пайплайна, аудио реального времени, бэкенда Tauri, NAT/криптографии, UI, Android-батареи и размера релизных сборок (§7).

### Не-цели
- Не переделывать концепцию игровых комнат (`#rooms-panel`, `#room-view`, модерация хоста, LAN-обнаружение, показ экрана в комнатах).
- Не добавлять показ экрана внутрь 1-на-1 звонков (в личных звонках только голос и камера).
- Не ломать сетевой протокол QUIC (`PROTOCOL_VERSION` остаётся `9`; все серверные и клиентские правки обратно совместимы по проводу).
- Не добавлять JS-бандлеры или фреймворки (`app/ui/` остаётся ванильным HTML/CSS/JS).
- Не перегенерировать `app/gen/android/` с нуля и не переименовывать `.github/workflows/android.yml`.

### Анти-цели (что считается провалом, даже если код собирается)
- Потеря существующих чатов/ключей пользователей при обновлении (в т.ч. если в `channels.json` ранее был чат с `group: true`).
- Появление блокировок, мьютексов или аллокаций в real-time аудиоколлбеках (`audio.rs`, `aaudio.rs`).
- Регрессия в игровых комнатах (групповые звонки, плитки камер, демонстрация экрана, чат комнаты, реконнект).
- Регрессия компиляции под Android (Rust `aarch64-linux-android` + Kotlin/Gradle) или Windows.
- Чтение, изменение или попадание в git локальных секретов (`*.jks`, `*KEYSTORE*`, `*SIGNING_PRIVATE_KEY*`, `*.der`).

---

## 3. Ограничения

- Язык всех пользовательских строк, ошибок и уведомлений — естественный **русский**.
- Кроссплатформенные гейты (`#[cfg(desktop)]`, `#[cfg(windows)]`, `#[cfg(target_os = "android")]`), ожидание `audio_ready()?` перед аудио, `std::panic::catch_unwind` на JNI-границах, `vwf_nat::http_client()` для всех HTTP-клиентов.
- Протокол `vwf-proto` (`PROTOCOL_VERSION = 9`) сохраняет полную совместимость; формат конвертов E2EE каналов (`v1.`) и кодов `poich-`/`poidev-` обратно совместим со старыми записями.
- Не добавлять теги `[android]`, `[windows]`, `[release]` в сообщения коммитов.

---

## 4. Рассмотренные подходы (и выбор пользователя)

1. **Вариант 1 (выбран):** Встроенная сцена звонка прямо внутри `#channel-view` поверх общего движка звонков в `app.js` (`call.mode = "room" | "direct"`).
   - *Плюсы:* истинно единый экран чата и звонка, единая E2EE-переписка во время разговора, видео собеседника сразу в максимальном слое `layer: 2`, полное переиспользование аудио/видео/реконнект-ядра без дублирования, автоматическое устранение гонок между `#channel-view` и `#room-view`.
   - *Компромисс:* нужно чисто отделить в `app.js` логику звонка от DOM-манипуляций `#room-view`.
2. **Вариант 2 (отклонён):** Стилизовать `#room-view` под 1-на-1 через CSS-класс.
   - *Почему не подходит:* звонок остаётся отдельным экраном, чат комнаты всё ещё оторван от E2EE-чата, сохраняются прыжки `leaveRoom → connect-view → openChannel`.
3. **Вариант 3 (отклонён):** Постоянный split-screen (видео сверху, сообщения снизу).
   - *Почему не подходит:* на телефоне видео сжимается в полоску и перестаёт быть на первом плане (не соответствует ориентиру «как в Telegram»).

---

## 5. Детальный дизайн: Часть A — Личные 1-на-1 чаты и встроенные звонки

### 5.1. Упрощение модели данных и обратной совместимости (1-на-1)
- **`nat/src/channel.rs`:**
  - Поле `group: bool` в `ChannelInvite` и `SyncedChannel` сохраняется при десериализации (`#[serde(default)]`) ради совместимости со старыми кодами, но при сериализации пропускается если `false` (`skip_serializing_if = "std::ops::Not::not"`), и новые коды всегда создают `group: false`.
  - `ChannelInvite::display_name_for_joiner()` всегда возвращает `self.inviter` (если непустое), иначе `self.name`.
- **`app/src/channels.rs`:**
  - `StoredChannel` сохраняет `#[serde(default)]` на `group` (или игнорирует неизвестное поле — т.к. `deny_unknown_fields` нет, можно удалить `group` из `StoredChannel`, `ChannelSummary` и команды `create_channel` — старые `channels.json` с `"group": true` десериализуются без ошибок!).
  - `HostedServer::start_ephemeral` устанавливает `max_peers = 2` вместо `8`.
  - В 1-на-1 модели:
    - `CallDecline` **всегда** завершает активный оффер звонка и останавливает рингтон (и в `channels.rs`, и в `android.rs:inspect_envelope`).
    - `end_channel_call` **всегда** публикует `CallEnd` (в 1-на-1 оба участника равноправны: если один положил трубку, звонок завершён).
    - `CallOffer` с `env.sender_id == profile.user_id` не вызывает звонок на втором своём устройстве (`channels.rs` и `android.rs` согласованы).
    - `CallHostSwitch` игнорируется на инициировавшем устройстве (`env.device_id == profile.device_id`) — полностью устраняет критический баг `C1`.
- **`app/ui/index.html` и `channels.js`:**
  - Убираем чекбокс `#qr-ch-group` («Семейная группа»), все ветки `ch.group` (подписи «Группа · E2EE», имена отправителя над входящими пузырями в 1-на-1, тексты «семейные чаты»). Везде — «Личный чат · E2EE».

### 5.2. Встроенная сцена звонка внутри `#channel-view`
Внутри `<main id="channel-view">` (поверх или рядом со стандартными шапкой/лентой/композером):
1. **Полноэкранная сцена звонка (`#ch-call-stage`, `position: absolute; inset: 0; z-index: 20` внутри `#channel-view`):**
   - **Фон / передний план собеседника (`#ch-call-remote`):**
     - `<canvas id="ch-call-remote-canvas">` (`object-fit: cover` на телефоне или `contain` с тёмным фоном — точнее: `object-fit: cover` для портретной/телефонной картинки или `contain` при сильном расхождении сторон, чтобы не обрезать лица; по умолчанию `object-fit: cover` с тапом для переключения `cover`/`contain` или `contain` с размытым тёмным фоном — решение за строителем, главное: собеседник занимает всю сцену).
     - Когда у собеседника камера выключена (или идёт дозвон / аудиозвонок): по центру сцены крупный аватар собеседника с мягкой анимацией пульса при дозвоне/речи, имя и статус (`«Вызов…»`, `«Подключение…»`, таймер `«02:14»`, `«Связь восстанавливается…»`).
   - **Своя камера PiP (`#ch-call-self-pip`):**
     - Отображается, только когда локальная камера включена (`call.camera === true`).
     - `<canvas id="ch-call-self-canvas">` (подписка `createScreenView` на `call.me.id`, `layer: 0` — локальное превью без сети; зеркальное отражение `scaleX(-1)` для фронтальной камеры на Android и по умолчанию на ПК).
     - Расположение в правом нижнем углу над панелью кнопок (свободный тап/клик циклически переставляет миниатюру по углам, чтобы не перекрывать лицо собеседника).
   - **Верхняя полупрозрачная панель (`#ch-call-top`):**
     - Слева: кнопка «К чату» (`← Чат` + бейдж непрочитанных сообщений этого чата, если пришли новые пока открыто видео) — сворачивает сцену в верхнюю плашку.
     - Центр: имя собеседника и таймер/статус звонка (плюс иконка E2EE).
     - Справа: на Android — кнопка переворота камеры (фронт ↔ тыл, видна когда камера включена); на ПК — кнопка меню звонка (выбор камеры/микрофона/динамиков и ползунок громкости собеседника 0–200%, *решение инженера*).
   - **Режим рации (PTT) на ПК во время 1-на-1 звонка (*решение инженера*):**
     - Если у пользователя на ПК для игровых комнат выбран режим `PushToTalk`, на время 1-на-1 звонка автоматически включается `Voice` (активация голосом), а после завершения звонка возвращается прежний режим `PushToTalk` (чтобы в личном разговоре не приходилось держать игровую клавишу).
   - **Нижняя панель управления (`#ch-call-controls`):**
     - 5 круглых кнопок в стиле Telegram:
       1. **Звук / маршрут:** на Android — переключение `Громкая связь / Ухо / Гарнитура`; на ПК — выкл/вкл звук собеседника (`deafened`).
       2. **Камера:** вкл/выкл локальной камеры.
       3. **Микрофон:** вкл/выкл микрофона (с подсветкой состояния).
       4. **Чат:** свернуть видео в плашку сверху и перейти к сообщениям (с бейджем непрочитанных).
       5. **Положить трубку:** красная кнопка завершения звонка.
   - На видеозвонке при активном видео элементы верхней/нижней панели остаются легкодоступными (тап по пустому видео может мягко скрывать/показывать chrome панели, при выключенной камере панели всегда видны).
2. **Свёрнутая плашка активного звонка (`#ch-call-bar` внутри `#channel-view`, сразу под `.channel-header`):**
   - Видна, когда звонок активен в текущем чате и сцена `#ch-call-stage` свёрнута (`minimized = true`).
   - Показывает зелёный/акцентный индикатор, имя + таймер (`Мама · 02:14`), мини-кнопки **Микрофон** и **Положить трубку**; клик по самой плашке разворачивает `#ch-call-stage`.
   - Если пользователь нажал «Назад» из `#channel-view` на главный экран `#connect-view` во время активного звонка — на карточке чата (и/или тонкой плашке вверху `#connect-view`) видно «Идёт звонок · Вернуться», тап возвращает в `#channel-view` и открывает сцену звонка.
3. **Поведение при завершении звонка и коллизиях (*решения инженера*):**
   - Если пользователь находился в этом чате (`#channel-view`), сцена звонка и плашка просто скрываются — пользователь остаётся в переписке этого чата без скачка на `#connect-view`.
   - **Одновременный встречный вызов в одном чате (glare):** если оба собеседника одновременно нажали «Позвонить» в одном чате, применяется детерминированное правило по `user_id` — сторона с лексикографически меньшим `user_id` остаётся хостом своего звонка, а сторона с большим `user_id` автоматически сворачивает свой эфемерный сервер и присоединяется к входящему офферу (чтобы оба не зависли на «Вызов…»).
   - **Входящий звонок во время другого звонка/комнаты:** если входящий 1-на-1 звонок пришёл пока пользователь в игровой комнате (`#room-view`) или в другом 1-на-1 звонке (`#channel-view` / `#ch-call-stage`), показывается компактный баннер ожидания («Входящий звонок от … · Ответить / Отклонить»); при ответе текущий звонок/комната аккуратно завершается с `await`, затем открывается новый чат и запускается сцена звонка.
   - **Коллизия в фоне на Android:** если уже запущен `CallService` (пользователь в активном звонке, но свернул приложение в фон), `PresenceService` не поднимает полноэкранный `IncomingCallActivity` и не включает громкий рингтон поверх живого разговора — вместо этого показывает тихое уведомление с кнопками «Отклонить» / «Ответить».
   - Пока идёт 1-на-1 звонок (`call.mode === "direct"`), попытка открыть другую комнату предупреждает или корректно завершает текущий звонок с `await` перед новым подключением.

### 5.3. Разделение «движка звонка» и UI комнаты в `app.js`
- В `app.js` поле `call.mode` принимает `null | "room" | "direct"`.
- Вводятся чистые хуки между `app.js` и `channels.js` (через единый объект `window.DirectCallHost` или набор коллбеков):
  - `startDirectCallSession(joined, opts)` (вместо `enterRoom` для канальных звонков): запускает общий движок (`applyJoined` без касания `#room-view`, `androidBridge.callStarted(title, false /* hostingLan */)`, `statusTimer` только при видимом окне, `activate_call`, `applySavedVolume`, при `opts.video` запускает камеру), выставляет `call.mode = "direct"`, оставляет активным `#channel-view` и уведомляет `channels.js`.
  - В обработчиках событий `peer-joined`, `peer-updated`, `peer-left`, `peer-avatar`, `local-status`, `call-reconnecting`, `call-reconnected`, `call-ended`: если `call.mode === "direct"`, UI-обновление идёт в `channels.js` (`updateDirectCallUi()`), а DOM `#room-view` и `cameraTiles` комнаты не трогаются.
  - `endDirectCallSession(reason)` сериализует завершение: ставит флаг занятости, останавливает локальную камеру, `disconnect`, `end_channel_call` (с `await`, без гонки `C2`!), очищает `avatars` и `call`-состояние, возвращает `#channel-view` в обычный режим чата.
  - Видео в `#ch-call-remote-canvas` и `#ch-call-self-canvas` использует `createScreenView` напрямую: собеседник подписывается на `layer: 2` (максимальное качество 720p, сразу при появлении `peer.camera === true`), своё превью — на `layer: 0` при `call.camera === true`; при `document.hidden` подписка на чужую камеру снимается, при возврате — восстанавливается.
  - Кнопка `onAndroidBack`: в полноэкранной сцене звонка Back сворачивает звонок в плашку чата (как в Telegram, не сбрасывая разговор!); в чате возвращает на список чатов; закрывает все модальные окна (`#settings`, `#appearance-page`, `#help`, `#room-sheet`, `#invite-sheet`, `#qr-sheet`, `#wizard-sheet`, `#manual-form`, открытые `.menu`) вместо сворачивания приложения.

---

## 6. Детальный дизайн: Часть B — Исправления ошибок аудита

### 6.1. `server/`, `nat/`, `proto/` и корневые `Cargo.toml`
- **Таймаут отказов и защита рукопожатия (`H1`):** вынести отправку `Rejected` в единую `reject()`, обернув `write_msg` + `send.finish()` + `conn.closed()` в один `timeout(2s)` с `conn.close(...)` на таймауте; ограничить всё рукопожатие до `drop(permit)` общим таймаутом.
- **Rate-limit на `Watch`/`WatchCamera` и защита `ClientMsg` (`H2`, M):**
  - Включить `Watch` и `WatchCamera` в `RateWindow` в `Room::handle_command`.
  - Читать клиентские команды через `read_msg_limited(&mut recv, MAX_AVATAR_BYTES + 1024)` (~65 КиБ вместо 1 МиБ).
  - В `Room::chat` проверять rate-limit **до** `sanitize_chat`, засчитывать пустые/пробельные всплески в общий лимит команд, убрать `warn!` под `room.lock()`.
- **Видео-пересылка на сервере (`H6`, M):**
  - Вынести `stream.read_exact(&mut head)` из цикла `accept_uni()` (чтобы один подвисший поток не морозил все дорожки), а внутри задачи читать тело `read_video_packet` **до** ожидания `preceding.await` (сохраняя строгий порядок пересылки `forward_video`/`forward_camera`).
  - В `Room::watch` **сохранить** возможность самопросмотра (кнопка «Посмотреть, что видят остальные» в `app/ui/app.js:2162–2181`, *решение инженера*), а защиту от усиления памяти обеспечить через rate-limit `Watch` (`H2`), меньший потолок кадров `VideoKind::Camera` (1 МиБ) и ограничение видеоочередей по суммарным байтам (напр. 16 МиБ на пира).
  - В `forward_camera` выставлять `sub.waiting_keyframe = true` только при `sub.current == Some(layer)` (не ломать текущий слой при неудачном повышении).
- **Мелочи сервера:** `recently_left` перевести на `HashMap<(String, IpAddr), Instant>`; в `Room::join` проверять размер `Welcome` и ёмкость `control` до закрытия старого `active` соединения.
- **NAT и почтовый ящик (`H4`, `H5`, M):**
  - В `nat/src/mailbox.rs:ntfy_subscription` сбрасывать `backoff` только после получения `"open"`/`"message"` (и минимального времени жизни потока) и спать `backoff` после разрыва чанк-цикла.
  - В `nat/src/channel.rs:subscribe_channel` добавить `() = tx.closed() => break` в `tokio::select!`.
  - В `nat/src/channel.rs:pack_sync_batches` считать размер детерминированно по длине JSON (`<= 2819` байт при максимальном 16-значном `id`), убирая баг переполнения `MAX_WIRE_BYTES` и O(k²) шифрование.
  - В `nat/src/channel.rs:extract_token` перебирать все `match_indices(prefix)` и пробовать декодировать каждый кандидат.
  - В `nat/src/rendezvous.rs` отделить публикацию `Host` от 4-секундного `punch` (окно дедупликации `answered` ~2 с < 3 с повтора гостя) и в `find_host` использовать UPnP `mapped`, если STUN не ответил.
- **Сборка:** удалить опечатку `nnoiseless` из `Cargo.toml:26`; в `app/Cargo.toml:7` выставить `rust-version.workspace = true`.

### 6.2. `client/` (аудио, сеть, видео)
- **Сеть и TOFU (`H3`, `H6`, `H7`, M):**
  - В `connect_invite_as`: проверять отпечаток `invite.fingerprint` **внутри каждого `attempt`** (до `break` и `attempts.abort_all()`); ограничить число punch-попыток (`tried.len() < 16`) и валидировать `from` (`port != 0`, не unspecified/multicast).
  - В `net/video.rs`: запускать `read_to_end` параллельно до ожидания `preceding.done`; для `keyframe` не ждать старый `preceding`.
  - В `known_servers.rs`: инициализировать пустую карту только при `ErrorKind::NotFound` (при иных ошибках возвращать ошибку / запрещать перезапись), снимать UTF-8 BOM `'\u{feff}'`, отклонять пробелы/переводы строк/`#` в `remember()`.
  - В `net.rs`: `resolve()` возвращает все адреса (Happy Eyeballs / fallback IPv4+IPv6); обернуть весь `handshake()` в один `timeout(10s)` и показывать сообщение о несовпадении версии только при `postcard::Error`; в `Control` и `VideoSender` выходить по `conn.closed()`; пустая причина `ApplicationClosed` → `None`, транспортные ошибки — по-русски.
  - В `discovery.rs`: различать таймаут и постоянную ошибку сокета (короткая пауза/выход, без 100% CPU-спина), игнорировать `port == 0`.
  - В `main.rs`: ограничить `db` в `print_meter` диапазоном `-60.0..=0.0` (с проверкой `is_finite()`).
- **Аудио и DSP (`H8`, `H9`, `H10`, M):**
  - В `aaudio.rs`: никогда не выставлять `handled = epoch` при `*slot == None`; повторять переоткрытие с ограниченным backoff (до 3 с) до успеха или `Reopen::Closed`; при `AudioError::Disconnected` на `request_start()` запускать `reopen`.
  - В `pipeline.rs`: санитизировать `!s.is_finite()` сразу после `capture.pop_slice` (до AEC3, RNNoise, `level_db`) и после DSP; в `Speaker::next_frame` обнулять `out[decoded..]` по возвращённому Opus числу сэмплов; клампить `out` в `[-1.0, 1.0]` **до** `push_echo_ref(out)`; в `Agc` быстро снижать усиление при лимитировании (`to < from`); убрать блокирующие `eprintln!` с аудиопотоков (или ограничить частоту без блокировки под мьютексом); хранить `NoiseSuppressor` как `Option` (сбрасывать при выключении, как AEC3).
  - В `jitter.rs`: хранить `(Instant, f64)` в `transit`, вытесняя записи старше 12 с (или сбрасывая после паузы > 5 с).
  - В `resample.rs`: добавить лёгкий ФНЧ (biquad / boxcar) при понижении частоты (`from_rate > to_rate`) и защиту от `from_rate == 0 || to_rate == 0`.
  - В `call.rs`: создавать `opus::Encoder` до остановки старого `tx` в `set_input`; не держать `Publication::slot` mutex на время открытия камеры/DXGI; ограничивать начальный `room.chat` по `CHAT_KEEP` и использовать `while len >= CHAT_KEEP`; поддержать `deafened` в `AudioSettings`; исправить `Ordering::Acquire` для `hanging_up`.
- **Видео — экран и камера (`H11`, `H12`, `H13`, `H14`, M):**
  - В `camera/windows.rs`: дожидаться сигнала `Condvar` из `SampleCallback::OnFlush` (таймаут 2 с) до освобождения `reader` и `MfSession`; сортировать режимы камеры с приоритетом `NV12 > YUY2/I420 > MJPG > RGB` и перебирать кандидаты при ошибке `SetCurrentMediaType`; корректно обрабатывать или отклонять отрицательный stride в `Format::current`.
  - В `camera/frame.rs` и `screen/codec.rs`: вернуть `Option<I420>` из `from_nv12`/`from_planes`/`from_rgba` (отбрасывая битые кадры вместо `2×2`); поднять минимум в `codec::fit` до `16` (или пропускать кадры `< 16 px` перед OpenH264); выставить `.vui(VuiConfig::bt601())` для экранного/RGBA кодера; проверять `w, h` (`1..=4096`) в `H264Decoder::decode`; трактовать `FrameType::Invalid` как ошибку; в `I420::new` заливать Y значением `16`.
  - В `screen/view.rs`: всегда ставить `self.retry = Some(due)` при троттлинге запроса keyframe; сбрасывать `waiting_keyframe` только на `Ok(Some(_))`; вести очередь `Viewer::push` на каждого `PeerId` отдельно (2–4 кадра) и при приходе `keyframe` сбрасывать старые кадры этого пира.
  - В `screen/dxgi.rs` и `capture.rs`: обрабатывать `DXGI_ERROR_ACCESS_LOST` / `DEVICE_REMOVED` / `DEVICE_RESET` пересозданием `Duplicator` (с возвратом `Ok(None)` при UAC / откатом на GDI); в `WindowGdi::frame` перепроверять `is_minimized()` при ошибке захвата.
  - В `screen/share.rs`: передавать будущий `deadline` в `source.frame(...)` (до `(now + frame_time).min(now + 50ms)`); очищать `last` при `pause()`; передавать ограниченное `fps` в `bitrate()`.
  - В `camera/sharer.rs`: добавить сигнал пробуждения источника в `CameraSharer::drop` (убирает 200-мс задержку на `stop_camera`); использовать `Ordering::Release` на `stop.store`.

### 6.3. `app/` (Rust-бэкенд и UI)
- **`app/src/host.rs` & `app/src/channels.rs` (`C1`, `C3`, `H15`, `H16`, `H17`, M):**
  - `Drop for HostedServer` + корректная остановка предыдущего сервера перед заменой и при ошибках `answer_channel_call`.
  - В `run_channel_subscription`: сначала `subscribe_channel`, ждать `ChannelEvent::Open`, затем `recent_envelopes` + `SyncReq` (и повторять при переподключениях); в `answer_channel_call` при холодном старте на Android дождаться первичного `recent_envelopes`, если `active_call` ещё не загружен.
  - Общий хелпер атомарной приватной записи (`0o600`, временный файл в той же папке + `sync_all` + `persist`) для `channels.json`, `<id>.jsonl`, `profile.json`, `rooms.json`; изменять память только после успешного сохранения.
  - В `send_message`: публиковать в `ntfy.sh` до коммита `"sent"` и обновления `last_sync_ms`.
  - TTL для `active_calls` (~2 мин для неотвеченных, чистка устаревших); выносить ответ на `SyncReq` в отдельную фоновую задачу; `needs_sync` для новых устройств (`since_ms = 0`); `EcLevel::L` + опциональный `qr_svg` при большом числе каналов.
- **`app/src/lib.rs`, `screen.rs`, `camera.rs`, `selfupdate.rs`, `update.rs`, `shortcut.rs`, `android.rs` (`H18–H21`, M):**
  - Удалять мёртвые `Channel` sinks при ошибке `send`; при скрытии окна (`main` в трей или сворачивании на Android) приостанавливать **только доставку кадров Rust → WebView и подписки на чужие камеры для этого скрытого окна** (отслеживая видимость окон `main` и `screen-*` раздельно — исходящая веб-камера, демонстрация экрана и видимые окна `screen-*` на ПК продолжают работать, *решение инженера*).
  - В `on_desktop_window_event`: `api.prevent_close()`, скрыть окно, асинхронно отправить `CallEnd` (если идёт 1-на-1 звонок) + `mgr.stop_all()` + `shutdown(&app).await`, затем `app.exit(0)`.
  - В `selfupdate.rs` / `update.rs`: кастомная политика редиректов `https`-only (если не кастомный URL), `tempfile::NamedTempFile::new_in`, проверка `Content-Length`, возврат `Result` из `restart()`.
  - В `lib.rs`: на `CallEvent::Ended { lost: false }` очищать `state.call` на стороне Rust; единый порядок блокировок (`state.host` → `state.rooms`); сохранять `rooms.update` до `server.set_internet`; в `set_mode`/`set_ptt_key` менять состояние только после успешной регистрации горячей клавиши; парсить URL в `open_url` через `Url::parse`; на `!p.camera` звать `camera::forget`; в `screen.rs` завести по-пирный монотонный токен (как в `camera.rs`) и выгружать поток `Viewer`, когда нет JPEG-подписчиков; в `shortcut.rs` вызывать `CoUninitialize` только при успешном `CoInitializeEx` и снимать `,0` в `DisplayIcon`; в `android.rs` перенести `env.new_string` внутрь `catch_unwind`, очищать JNI-исключения и использовать checked-арифметику.
- **Фронтенд (`app/ui`, `H22–H27`, M):**
  - `screen-view.js`: сдвигать `firstPacket`/`lastPacket` только после `decoder.decode(...)`; для камер не выставлять вечный `tile.failed = true` на таймаут декодера (перезапуск декодера + keyframe); ограничивать `decoder.decodeQueueSize <= 3`; чистить `channel.onmessage = null` и `canvas.width = canvas.height = 0` в `stop()`; дочитывать `pending` в `onError()` JPEG.
  - `app.js` / `channels.js` / `viewer.js` / `style.css` / `channels.css` / `index.html`:
    - Очищать `avatars` в `leaveRoom()` / завершении `direct`-звонка.
    - Безопасные словари `Object.create(null)` / `Object.hasOwn` для `savedVolumes`, `savedPasswords`, `THEMES`, `AUDIO_ROUTES`.
    - Сбрасывать `.danger-item.armed` в `closeMenus()`; не перерисовывать `#my-rooms` из 5-секундного `refreshLan()`.
    - `.channel-view { height: 100% }` вместо `100dvh`; учёт `--zoom` в `#screen-view` и `peerMenu`.
    - Починить `renderPeers()` (убрать лишний вызов из `share-viewers`, патчить строки без срыва ползунка громкости); `openScreenView` / `openCameraMenu` / `openDeviceMenu` / `leave()` гонки; `formValues()` не затирает сохранённые устройства до `loadDevices()`; `CSS.escape` + валидация `localStorage` + перевыбор сохранённого фона «Своя»; `startRingtone()` проверять `ctx.state === "running"` + авто-таймаут 90 с; `!e.isComposing` и сохранение черновика в `#ch-input`; `viewer.js` очистка на `pagehide` и прямой `setFullscreen(false)` на `Escape`; исправить `z-index` у `.toast` (`>= 100`) и `terminal` scanlines, иконку аудиозвонка в `#incoming-call-overlay`, обратные кавычки в `index.html:826`.

### 6.4. Android-оболочка (`app/gen/android`)
- **`PresenceService.kt` (`C4`, `C5`, `H28–H31`):**
  - Монотонный `generation: AtomicLong` вместо общего `running` + безопасная очистка `activeConnection` (и `disconnect()` в фоновом потоке, никогда на UI-потоке).
  - Всегда звать `startForeground()` до проверки `!enabled || !hasChannels(config)` (иначе `stopForeground` + `stopSelf`).
  - `ConnectivityManager.registerDefaultNetworkCallback` (спать при офлайне, мгновенно переподключаться при смене сети), `stopSelf()` при невалидном URL, сохранение `lastId` (или короткий `since=60s` с дедупликацией).
  - Убрать прямой `startActivity(fullIntent)` из сервиса; добавить `.setContentIntent(fullPending)`, проверку `canUseFullScreenIntent()` (API 34+) в мастере разрешений, убрать двойной звук/вибрацию.
  - Обработку «Отклонить» на экране блокировки провести через неэкспортируемый `BroadcastReceiver` / действие в `PresenceService`, которое закрывает уведомление/экран и отправляет `CallDecline` через Rust JNI напрямую в фоне без запуска `MainActivity`.
- **`ChatNotifier.kt` (`H28`, M):** потокобезопасный синглтон на `applicationContext`, очистка через `activeNotifications`, тегированные уведомления `notify(channelId, CHANNEL_NOTIF_ID, ...)` вместо коллизий `and 0xFF`, однократное создание канала.
- **`IncomingCallActivity.kt` (`H30`, M):** реализовать `onNewIntent()`, 90-секундный авто-таймаут, `FLAG_KEEP_SCREEN_ON`, уважение Silent/DND + `VibrationAttributes.USAGE_RINGTONE`, не сбрасывать звонок при отмене разблокировки (`onDismissCancelled`), проверять `PresenceService.activeRingCallId` после регистрации `cancelReceiver`, перевести размеры в `dp` и добавить edge-to-edge `WindowInsets`.
- **`QrScannerActivity.kt` (`H32`, M):** `provider.unbind(preview, analysis)` вместо `unbindAll()`, очистка анализатора до `executor.shutdown()`, fallback на фронтальную камеру, `buffer.rewind()` + `try/catch`, `dp` + `WindowInsets`.
- **`CameraCapture.kt` & `CallAudio.kt` (`H33`, M):** `OrientationEventListener` для `analysis.targetRotation`, проверка `isDirect`/`position()` и `Throwable` в JNI-вызове; `AudioFocusRequest` в `CallAudio`, `ACTION_SCO_AUDIO_STATE_UPDATED`, проверка возврата `setCommunicationDevice`, `TYPE_USB_DEVICE` + `TYPE_HEARING_AID`, proximity-датчик только при реальном `TYPE_BUILTIN_EARPIECE`, `applicationContext`.
- **`MainActivity.kt`, `CallService.kt`, `AndroidManifest.xml`, `proguard-rules.pro` (`H34`, M):**
  - Внутренний случайный токен процесса для `EXTRA_CHANNEL_ACTION`/`EXTRA_LEAVE`/`EXTRA_OPEN_CHAT`.
  - `android:allowBackup="false"` и `dataExtractionRules`, удаление неиспользуемого `CHANGE_WIFI_STATE`.
  - Сохранять `pendingChannelAction` в `onNewIntent()` по аналогии с `pendingInvite`; fallback в настройки при «Больше не спрашивать» в мастере; защита от двойного клика в `shareApp()` и утечки Activity в `installUpdate()`; таймаут `PARTIAL_WAKE_LOCK` в `CallService`; явные правила R8 для `MainActivity$AndroidBridge` и `native` методов.

---

## 7. Детальный дизайн: Часть C — Оптимизации

1. **Видео-пайплайн (`client/src/screen`, `client/src/camera`, `client/src/net.rs`, `server/src/lib.rs`, `app/src/{screen,camera}.rs`):**
   - DXGI/X11 в BGRA напрямую в `YUVBuffer::read_bgra8` (минус `pixel.swap(0, 2)` и лишний 8–33 МБ буфер); перекодирование keyframe из `H264Encoder::yuv` вместо хранения `last: Option<Image>`.
   - `Scaler` с переиспользуемым выходным `Vec<u8>`, кэшем `columns`, без альфы (`0..3`) и без создания 4 OS-потоков на каждый кадр.
   - `H264Decoder::decode` → `jpeg_encoder::ImageBuffer` (`ColorType::Ycbcr`) напрямую из `DecodedYUV` с двумя 256-байтными LUT (удаляет `self.rgb` 6–25 МБ/пир и двойную цветоконвертацию).
   - Переиспользование `I420` и `columns` в `CameraSharer`, каскадное масштабирование `720p → 360p → 180p` через 2×2 box-average, специализация `uv_pixel_stride == 2` в `from_planes`, ранний выход в JNI при неактивном `SINK`, ленивый `Option<YUVBuffer>` в `H264Encoder`, отключение `background_detection` для `> 720p`, пропуск неизменившихся кадров GDI.
   - Zero-copy `write_all_chunks` для видеокадров в `client/src/net.rs` и `server/src/lib.rs` (`Arc<[Bytes]>`), резервирование 11 байт заголовка в буфере перед передачей в Tauri `Channel`.
2. **Аудио реального времени (`client/src/{audio,aaudio,pipeline,jitter,cues}.rs`):**
   - Пакетные `push_slice`/`pop_slice` в аудиоколлбеках и `MixerOutput` (плюс прямой путь `PCM_Float` моно в `aaudio.rs` без `write_bytes(0)` и `scratch`).
   - Zero-alloc `JitterBuffer::quantile_range` (предаллоцированный отсортированный `Vec`/стековый массив + флаг `dirty`, пропуск для `Delay::Fixed`).
   - `volume: f32` на `Speaker` + inbox-очередь пакетов в `Mixer` (убирает 50 Гц `HashMap::clone()` и инверсию приоритетов), `Bytes` без `.to_vec()` на приёме голоса, пробуждение `vwf-encoder` только при `occupied_len() >= FRAME_SAMPLES`, `thread().unpark()` в `stop()`, ранний выход в `mix_monitor`, кэш 8 сигналов `Cue`.
3. **Бэкенд, сервер и NAT:**
   - Вынести блокирующие операции устройств, файловой записи и `Drop` с `thread::join()` в `spawn_blocking` (без удержания `state.call` на долгих операциях).
   - `watch::Receiver` из `HostRendezvous` вместо 100-мс цикла ожидания STUN в `start_channel_call`.
   - Кэшированный `reqwest::Client` (`OnceLock` в `vwf_nat::http_client()`) и `quinn::ClientConfig` (`OnceLock` в `client/src/net.rs`).
   - `O(n)` `pack_sync_batches`, `seal_in_place_separate_tag` без `split_off` + кэш ключа/темы канала, параллельный STUN с таймаутом DNS.
   - На сервере: вынести `targets: Vec` за цикл голосовых датаграмм и не кодировать при `targets.is_empty()`; `Arc<ServerMsg>` в `Peer.control`; вынести `Instant::now()` за цикл `forward_camera` и не слать лишние IDR для 1-слойных камер.
   - В `channels.rs`: убрать лишние `list.clone()`, ограничить `seen_ids`, убрать двойную сериализацию в `emit`, кэшировать распарсенный `PresenceConfigInput` в `android.rs`.
4. **Фронтенд и Android-батарея:**
   - Отключать `refreshLan`/`checkRecent` при скрытом `#rooms-panel` и `document.hidden`; отключать 10 Гц `status`/0.5 Гц `quality`/`diagnostics` при `document.hidden` или скрытых панелях (с защитой от наложения).
   - Убрать `backdrop-filter: blur(6px)` поверх живых `<canvas>` плиток камер.
   - Инкрементальный рендер сообщений чата и канала (кэш `Intl.DateTimeFormat`, точечное обновление галочек ACK), `canvas.getContext("2d", { alpha: false })`, кэш `webCodecsWorks()`, `scaleX` на индикаторах уровня, троттлинг `update-progress` и `mousemove` в `viewer.js`.
   - Вызывать `syncAndroidPresence()` только при изменении списка каналов/настроек (и пропускать запись в Kotlin при совпадении JSON); на Android не вызывать `list_devices`, пропускать `refreshWizard()` при скрытом окне мастера, ограничить FPS камеры до `15..30`, не держать `MulticastLock` вне хостинга LAN-комнаты, оптимизировать `QrScannerActivity` (720p, переиспользуемый `ByteArray`, кроп по рамке, 8–10 к/с).
5. **Размер сборок и зависимости:**
   - `[profile.release]`: добавить `lto = "thin"` и `codegen-units = 1`.
   - `app/Cargo.toml`: `crate-type = ["cdylib", "rlib"]` (убрать неиспользуемый `staticlib`).
   - `client/Cargo.toml`: вынести `clap` и `tracing-subscriber` за feature `cli` (с `default = ["cli"]` или `required-features = ["cli"]` для `poigrulkiny-cli`, а в `app/Cargo.toml` подключать `vwf-client` с `default-features = false`); убрать зависимость `cpal` на Android (заменив `StreamConfig` собственной маленькой структурой).
   - `app/gen/android/app/build.gradle.kts`: заменить тему на `Theme.AppCompat.DayNight.NoActionBar` и удалить `com.google.android.material:material` + дубль `lifecycle-process`, добавить `localeFilters += listOf("ru", "en")`, поднять JVM target с 1.8 до 11/17.

---

## 8. Что оставляется на усмотрение исполнителя (Builder Discretion)

- Точные CSS-токены, размеры отступов, анимации, переключение `cover`/`contain` на видео сцены звонка и детали перестановки PiP по углам в `#channel-view`.
- Внутренняя структура модулей/хелперов (например, вынесение атомарной записи в `app/src/storage.rs` или `Scaler` в `client/src/screen/scale.rs`).
- Точные числовые пороги вспомогательных констант (таймаут `OnFlush` 1–2 с, окно `JitterBuffer` 10–15 с, лимит байт очереди камеры на сервере 8–16 МиБ, порог `decodeQueueSize` 3–5).
- Порядок разбиения реализации на фазы и тесты (при условии прохождения `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, всех Rust/JS-тестов и добавления новых unit/integration-тестов для исправленных критических багов и 1-на-1 звонков).
