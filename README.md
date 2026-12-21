# PhoneCam

Бесплатная нативная Full HD / 4K веб-камера из **iPhone** или **Android** для **Windows** в одном файле `PhoneCam.exe` (~9 МБ, ~34 МБ RAM) — на **Rust**, без OBS, подписок, FFmpeg DLL и водяных знаков.

## Возможности
- **Лёгкий нативный Rust-бинарь** — ~9 МБ `.exe`, ~34 МБ RAM, без Python и внешних DLL.
- **Аппаратное декодирование Windows Media Foundation (H.264 MFT)** — встроенный в Windows декодер с поддержкой **High / Constrained High Profile Level 5.1 (до 4K60)**.
- **iPhone (Safari) и Android (Chrome)** — работает через PWA по QR-коду, без App Store, Xcode и APK.
- **Максимальное качество и минимальная задержка:**
  - **Автоповорот телефона** — работает и при обычном повороте экрана, и при включённом замке ориентации на iPhone/Android (по акселерометру).
  - **Единый выбор качества в 1 клик** (`720p` / `1080p` / `1080p 60` / `4K`) — автоматически синхронизирует телефон и виртуальную камеру 1:1.
  - **WebRTC (`webrtc-rs`)** с H.264 High Profile L5.1 и фиксированным 25 Мбит/с REMB на LAN.
  - **WebCodecs H.264 Ultra** (аппаратный кодек напрямую поверх WebSocket — без WebRTC jitter-буфера) + **1-клик Android по USB (ADB)** без предупреждения HTTPS.
  - **Прямая запись в shared memory `UnityCapture`** в один проход NV12 → RGBA (поворот, зеркало, зум, цвет) + отдельный фоновый поток превью.
- **Чистая панель управления + нативный системный трей Windows** — сворачиваемая карточка подключения, зум, объективы, пауза, стоп-кадр, OLED-затемнение, автозапуск с Windows и скрытые по умолчанию тонкие настройки.
- **Один переносной файл** — конфиг, локальный TLS CA, драйвер и логи сохраняются в `%LOCALAPPDATA%\PhoneCam`.

## Быстрый старт

1. Скачай `PhoneCam.exe` со страницы [Releases](https://github.com/malyi-m-dev/phonecam/releases).
2. Запусти `PhoneCam.exe` — откроется панель `http://127.0.0.1:8080` и появится иконка в системном трее.
3. **При первом запуске** нажми **«Установить драйвер (UAC)»** вверху панели (или через меню трея):
   - Драйвер `UnityCapture` распакуется в `%LOCALAPPDATA%\PhoneCam\driver`, выдаст права песочнице Chrome/Edge, зарегистрирует камеру **`PhoneCam`** и откроет порты в Windows Firewall.
   - Если Zoom, браузер, Telegram или Discord уже были открыты — перезапусти их после установки драйвера.
4. Подключи телефон:
   - **По Wi-Fi (iPhone и Android):** отсканируй QR-код с панели, при первом открытии подтверди локальный HTTPS (*«Подробнее → Перейти на сайт»*) и нажми **«Включить камеру»**.
   - **По USB / ADB (Android):** подключи телефон (или беспроводной ADB) и нажми **«Открыть»** в блоке Android по USB.
5. Выбери камеру **`PhoneCam`** в Zoom, Google Meet, МТС Линк, Telegram, Discord или Teams.

## CLI-флаги
- `--no-browser` — запуск сразу в трей без открытия браузера (используется для автозапуска).
- `--no-tray` — запуск в консольном режиме.
- `--no-vcam` — запуск без подключения к виртуальной камере (для тестов).
- `--install-driver` / `--uninstall-driver` — установка или удаление драйвера и правил Firewall.
- `--http-port 8080` / `--https-port 8443` — смена портов.

## Сборка из исходников

Требуется Rust (`stable-x86_64-pc-windows-gnu` + MinGW/w64devkit, либо `stable-x86_64-pc-windows-msvc`):

```powershell
.\build-rust.ps1
```

Готовый файл появится в `target\release\PhoneCam.exe`.

## Благодарности
- Виртуальная камера Windows основана на [UnityCapture](https://github.com/schellingb/UnityCapture).
- WebRTC реализован на [webrtc-rs](https://github.com/webrtc-rs/webrtc).
