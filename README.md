# Volna
 
<img src="docs/volna-mark.svg" width="72" alt="Volna">

**Музыкальный плеер для Linux, который живёт в терминале.** Дай ему папку с музыкой: Volna соберёт библиотеку, разложит её по альбомам и исполнителям и запустит выбранный трек через mpv. Аккаунт, подписка и сервер не нужны.

[Скачать для Linux x86_64](https://github.com/wiseakk/Volna/releases/tag/v0.2.0) · [Первый запуск](#первый-запуск) · [English quick start](#english-quick-start)

![Библиотека Volna в терминале](docs/volna-library.png)

## Первый запуск

**Готовая сборка 0.2.0 Preview:** Linux x86_64 с glibc **2.43 или новее**. Для воспроизведения нужен `mpv` в PATH. На Arch/CachyOS его можно установить командой `sudo pacman -S --needed mpv`. Если у тебя другая архитектура или более старая glibc, выбери [сборку из исходников](#сборка-из-исходников) вместо этого архива.

1. Со [страницы релиза](https://github.com/wiseakk/Volna/releases/tag/v0.2.0) скачай **Volna-0.2.0-linux-x86_64.tar.gz** и **SHA256SUMS.txt** в одну папку.
2. Открой терминал в этой папке. Проверь контрольную сумму и распакуй архив:

   ```sh
   sha256sum -c SHA256SUMS.txt &&
     tar -xzf Volna-0.2.0-linux-x86_64.tar.gz &&
     cd Volna-0.2.0-linux-x86_64
   ```

3. Запусти плеер. Без аргументов он ищет музыку в `~/Music`; для другого каталога подставь его путь:

   ```sh
   ./volna "$HOME/Music"
   ```

   Для ярлыка в меню приложений запусти из распакованной папки `./install.sh` **без sudo**.

Выбери трек стрелками и нажми **Enter**. Клавиша **Space** ставит на паузу, **/** ищет по библиотеке. Папка из командной строки действует только на этот запуск. Чтобы сохранить её, нажми **5 → Add music folder…**. Сканируются MP3, FLAC, WAV, OGG/OGA и Opus. Volna читает теги, но не переписывает музыку.

## От библиотеки к одному треку

Нажми **f**, не останавливая музыку: вместо списка появятся обложка, текст и управление воспроизведением. Если у текста есть таймкоды, щёлкни по строке, чтобы перейти к ней. В режиме **From cover (Focus)** цвета берутся из обложки только для этого экрана; при выходе библиотека возвращается к обычной теме.

![Режим Focus в Volna](docs/volna-focus.png)

- **Хочешь видеть бас?** В Focus нажимай **v**: столбцы, цельная волна, движущиеся символы или выключено. Для этого нужны `pactl`, `parec`, GNU `timeout` и локальный PipeWire-Pulse с монитором выхода. Визуализатор видит звук всего выхода, не только плеера.
- **Собираешь очередь на вечер?** Нажми **a** на треке, альбоме или исполнителе, затем **4**. В очереди **J / K** перемещают выбранный трек. Volna сохраняет очередь и позицию между запусками.
- **Не любишь резкий стык?** В **5 → Crossfade** выбери **1–3 с**: при автоматическом переходе конец текущего трека перекроется с началом следующего. По умолчанию выключено. Ручной переход и короткие треки переключаются без наложения.
- **Управляешь музыкой с панели рабочего стола?** Volna отдаёт название, исполнителя и доступную обложку через MPRIS и принимает команды плеера. Нужны пользовательская сессия D-Bus и Python 3 с Gio/PyGObject. Если их нет, сам плеер продолжает работать.

### Управление под рукой

| Клавиша | Действие |
| --- | --- |
| **1 / 2 / 3 / 4 / 5** | Треки / альбомы / исполнители / очередь / настройки |
| **Enter**, **Space** | Открыть или воспроизвести выбранное; пауза / продолжение |
| **← / →**, **, / .** | Перемотка на 5 с или на 1 с в списке треков |
| **n / p** | Следующий / предыдущий; после первых 3 секунд **p** начинает трек заново |
| **o / O** | Сменить критерий сортировки треков / развернуть порядок |
| **V** | В альбомах: авто, плитки или список |
| **f**, **Esc** | Войти в Focus / вернуться |
| **?**, **q** | Справка / выход |

Кнопки работают и мышью: тяни полосу трека для перемотки, ползунок громкости для регулировки или скроллбар списка для прокрутки. Горячие клавиши распознаются и на русской раскладке; в строке поиска кириллица остаётся обычным текстом.

### Обложки, тексты и офлайн

Чтобы оформить альбом без сети, положи рядом с треками **cover.jpg** или **cover.png**. Volna также читает встроенные в теги обложки. Для текста положи **Имя трека.lrc** (с таймкодами) или **Имя трека.txt** (без них) рядом с одноимённым аудиофайлом. Для картинок нужен терминал с поддержкой Kitty Graphics Protocol, например Kitty; в остальных терминалах плеер работает с заполнителем.

Онлайн-поиск обложек и текстов **включён по умолчанию**. Если локально ничего не нашлось, плеер через `curl` может передать метаданные трека внешним сервисам: MusicBrainz, Cover Art Archive, iTunes Search или LRCLIB. Аудиофайл не отправляется. Покрытие зависит от каталога: текст или обложка есть не у каждого релиза. Отключение: **5 → Online covers & lyrics → Off**. Для офлайна **с первого запуска** заранее задай `online = false` на верхнем уровне `~/.config/volna/config.toml` (создай каталог и файл, если их ещё нет; существующий конфиг не заменяй).

Настройки и состояние очереди хранятся в `~/.config/volna/`, индекс библиотеки и кэш в `~/.cache/volna/`. Volna учитывает `XDG_CONFIG_HOME` и `XDG_CACHE_HOME`. Проблемы с библиотекой после переноса файлов? Запусти `volna --rescan`, чтобы перечитать теги.

## Сборка из исходников

Linux, Rust **1.89+** и `mpv` в PATH. В Git-репозитории или распакованных исходниках:

```sh
cargo build --release --locked
./target/release/volna "$HOME/Music"
```

Для разработки:

```sh
cargo fmt --all -- --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

После сборки релизного бинаря доступны два теста терминального интерфейса: `python3 tests/terminal_smoke.py` и `python3 -B tests/kitty_smoke.py`. Второй использует `ffmpeg` для временных тестовых файлов.

## English quick start

Volna is a Linux terminal player for **your own local music**. Browse albums, search tracks, build a queue, or switch to Focus with synchronized lyrics and a live spectrum. It uses mpv for playback; no account or server is required.

1. Install **mpv**, then download the [Linux x86_64 preview and SHA256SUMS.txt](https://github.com/wiseakk/Volna/releases/tag/v0.2.0). The binary needs glibc **2.43+**; on older systems build from source with Rust 1.89+ and `cargo build --release --locked`.
2. Run `sha256sum -c SHA256SUMS.txt` next to the archive. If it passes, extract the archive and run `./volna "$HOME/Music"` inside the extracted folder. Run `./install.sh` there for a user-local app launcher.
3. **Enter** plays the selection, **/** searches, **f** opens Focus, **v** changes the visualizer, and **?** shows all controls. The visualizer needs a local PipeWire-Pulse output monitor, `pactl`, `parec` and GNU `timeout`; inline art needs a Kitty-graphics-compatible terminal.
4. Artwork and lyrics are checked locally first. Online metadata lookups are on by default; turn them off at **Settings → Online covers & lyrics**, or set `online = false` in the config before first launch for offline use.
