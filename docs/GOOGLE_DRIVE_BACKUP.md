# Desktop backup to Google Drive

Connect Google Drive in the desktop app's backup settings. Use **Save now** for a manual backup or enable automatic backup. Check **Progress** and the time of the last verified backup before relying on it.

The backup includes audio, track metadata, note images, transcripts, speaker names, summaries, comments, and library organization. Drive stores one ordinary file per library path, in folders such as `live/`, `imports/`, and `images/`. Existing files are updated in place; old duplicates and files from renamed or removed paths are not automatically deleted.

The app temporarily saves a consistent SQLite copy and a file manifest, then streams media from the original files. Files matching the expected SHA-256 and size are skipped. Files larger than 8 MiB are sent in chunks and resume at the byte confirmed by Drive; an expired session restarts that file. Smaller interrupted uploads restart from the beginning.

Use **Restore everything** to prepare and verify a local copy. Confirm the switch only when ready to replace the active library; the old local library is kept for rollback. Drive updates one file at a time, so an interrupted backup may fail restore verification until the next successful save. This is a one-way backup, not two-way synchronization.

## Русский

Подключите Google Drive в настройках бэкапа настольного приложения. Нажмите **«Сохранить сейчас»** или включите автобэкап. Во вкладке **«Прогресс»** можно следить за отправкой; завершение подтверждает время последней проверенной копии.

В бэкап входят звук, метаданные дорожек, изображения в заметках, расшифровки, имена спикеров, саммари, комментарии и структура библиотеки. На Диске файлы остаются обычными файлами в папках `live/`, `imports/` и `images/`. Изменённые файлы по прежнему пути заменяются на месте. Старые дубли и файлы, переименованные или удалённые локально, автоматически не удаляются.

Временно сохраняются согласованная копия SQLite и список файлов; медиа читаются из оригиналов. Файлы с совпадающими SHA-256 и размером пропускаются. Для файлов больше 8 МиБ отправка продолжается с подтверждённого Диском байта. Если сессия истекла, с начала отправляется только этот файл. Незавершённая отправка небольшого файла также начинается заново.

**«Восстановить всё»** сначала готовит и проверяет отдельную локальную копию. Переключение библиотеки требует подтверждения; прежние локальные данные сохраняются для отката. Drive обновляет файлы по одному, поэтому прерванный бэкап может не пройти проверку восстановления до следующего успешного сохранения. Это односторонний бэкап библиотеки.
