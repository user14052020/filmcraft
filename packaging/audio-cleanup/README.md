# Локальная очистка звука FilmCraft

Эти дополнительные инструменты обрабатывают звук исходного ролика целиком. После
применения в FilmCraft результат используется при монтаже, экспорте и новом
распознавании Whisper. Оригинальные файлы не перезаписываются.

## Подготовка на Apple silicon

Нужен нативный **Python 3.11 или 3.10 (arm64)**, Git и интернет для установки.
Можно использовать [Python с python.org](https://www.python.org/downloads/macos/)
или Homebrew (`brew install python@3.11`). Виртуальные окружения создаются отдельно
от Python других проектов; системный Python не изменяется.

Из папки исходников выполните:

```bash
cd "$HOME/Documents/FilmCraft-STT" &&
bash packaging/audio-cleanup/prepare.sh
```

Если нужный Python не находится в PATH, передайте путь явно, например для Homebrew:

```bash
FILMCRAFT_CLEANUP_PYTHON="/opt/homebrew/opt/python@3.11/bin/python3.11" \
bash packaging/audio-cleanup/prepare.sh
```

Скрипт скачивает зависимости и модели обоих инструментов. Модели занимают около
730 МБ, окружения Python требуют дополнительного места. Скрипт не собирает и не
запускает FilmCraft и не обрабатывает ваши ролики.

Папка по умолчанию:

```text
~/Library/Application Support/FilmCraft/audio-cleanup/
  run-cleanup
  cleanup.py
  venvs/deepfilternet/
  venvs/resemble/
  models/DeepFilterNet3/
  models/resemble/
  models/manifest.json
```

Учитывается `FILMCRAFT_DATA_DIR`. Для отдельного места задайте абсолютный
`FILMCRAFT_CLEANUP_TOOLS_DIR` при подготовке и укажите тот же путь в FilmCraft:
**Settings → Media Analysis → Cleanup tools folder**. Whisper остаётся в своей
папке `models/whisper-small` и не заменяется этими моделями.

## Использование

1. Выделите нужные аудиоклипы или связанные с ними видеоклипы на таймлайне.
2. Откройте **Essential Sound → Edit → Local Speech Cleanup**.
3. Выберите **DeepFilterNet — noise removal**, **Resemble Enhance — noise removal**
   или **Resemble Enhance — restore speech**.
4. Нажмите **Clean Speech**. Обработка идёт в фоне; **Cancel** отменяет её.
5. Когда задача завершится, нажмите **Apply Cleaned Audio**.

Очистка действует на все использования выбранного исходника в проекте.
**Restore Original Audio** возвращает исходный звук. Применение и восстановление
поддерживают Undo/Redo. При смене инструмента новая обработка начинается с оригинала.
Заблокированные аудиодорожки, использующие этот исходник, требуется разблокировать.

WAV с результатом хранится рядом с проектом в `FilmCraft Cleaned Audio` либо в
настроенной папке Scratch Disks. Для несохранённого проекта используется каталог
данных FilmCraft. Файлы результата сохраняются для Undo: не удаляйте их, пока они
нужны проекту. Для переноса используйте **Project Manager → Collect Files**.

## Обработка и ограничения

- Обработка локальная, на CPU, отдельным процессом. Resemble может быть медленным.
- Один исходный аудиопоток, 1–8 каналов. До 6 часов и 2 ГиБ распакованного звука
  на источник; до 32 источников и 4 ГиБ на задачу.
- Вход и результат — 48 кГц, 32-bit float WAV с одинаковым количеством кадров и
  каналов. Исходные таймкоды и монтажные границы сохраняются.
- DeepFilterNet использует компенсацию задержки. Resemble обрабатывает речь
  внутренне на 44,1 кГц с возвратом к 48 кГц. Каналы обрабатываются отдельно
  в одинаковых временных блоках без адаптивного сдвига между каналами.
- Нейросети изменяют сам сигнал: неизменная фаза, тембр и сохранение музыки не
  гарантируются. Это инструменты для речи. Сравнивайте с оригиналом.
- При запуске обработки веса проверяются по манифесту и SHA-256; недостающие
  файлы вызывают ошибку с инструкцией подготовки. Автоскачивания при обработке нет.
- Отсутствующий или повреждённый WAV результата вызывает ошибку; бесшумной
  подмены очищенного звука исходным нет.
- Старые транскрипции и субтитры не переписываются: при необходимости запустите
  распознавание снова после применения очистки.

На Mac владельца установлены нативный Python 3.11, оба окружения и модели;
FilmCraft успешно собран и установлен. Проверены SHA-256 весов, загрузка
DeepFilterNet3, Resemble Enhance и denoiser, а также готовность инструментов
через `audioCleanup.inspect`. Пользовательские записи не обрабатывались;
оценка качества очистки на реальном звуке отдельно не выполнялась.

## Закреплённые версии и источники

- [DeepFilterNet](https://github.com/Rikorose/DeepFilterNet): Python-пакеты
  `deepfilternet==0.5.6`, `deepfilterlib==0.5.6`; модель DeepFilterNet3 из ревизии
  `978576aa8400552a4ce9730838c635aa30db5e61`. Лицензия MIT OR Apache-2.0,
  Hendrik Schroeter и участники проекта.
- [Resemble Enhance](https://github.com/resemble-ai/resemble-enhance): исходники
  `8e978149bfe8abab3eb77d965d579a111afdb0ff`; официальные
  [веса Resemble AI](https://huggingface.co/ResembleAI/resemble-enhance) закреплены
  на `4e3510ce4a8391159f665903544c5150bee7b2cb`. Лицензия MIT, Resemble AI.
- PyTorch/torchaudio `2.5.1`; списки зависимостей — `requirements-*.txt`.
- Resemble импортирует DeepSpeed через внутренние модули. Используется настоящий
  `deepspeed==0.16.9`, `DS_ACCELERATOR=cpu`, `DS_BUILD_OPS=0`; поддельные модули и
  правки исходников библиотеки не используются. Это осознанное отклонение от
  старого upstream-закрепления DeepSpeed 0.12.4 ради его более нового CPU-пути.

Полные SHA-256 и размеры скачиваний указаны в `prepare_models.py`. Происхождение
и лицензии весов записываются в установленный `models/manifest.json`.
Модели не добавлены в репозиторий и не встраиваются в FilmCraft.
Собственный адаптер и сценарии распространяются под лицензией FilmCraft
(MIT OR Apache-2.0). Лицензии внешних пакетов сохраняются в их окружениях.

Контракт внешнего процесса:

```text
run-cleanup --backend deepfilternet|resemble-denoise|resemble-enhance
            --input /absolute/input.wav --output /absolute/new-output.wav
```
