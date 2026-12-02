---
name: release
description: >-
  Use this skill when the user asks to create, bump, tag, or publish a release of bitbybeat,
  or asks to promote a specific commit from master/main into the release branch and trigger GitHub Actions.
---

# Релизный цикл `bitbybeat`

Этот процесс переносит выбранный коммит из `master`/`main` в ветку `release`, синхронизирует версию в `Cargo.toml`, ставит тег `v<version>` и запускает GitHub Actions (`.github/workflows/release.yml`), который собирает и прикрепляет к релизу **3 архива** (`linux-x64`, `windows-x64` MSVC, `windows-gnu-x64`) + `SHA256SUMS.txt`.

## Шаги выполнения

1. **Определить целевой коммит**:
   - Если пользователь не указал конкретный SHA, покажи последние 5–10 коммитов (`git log --oneline -n 10 master`) или используй `HEAD` (уточнив у пользователя, если есть сомнения).
   - Убедись, что рабочее дерево чистое (`git status -s`).

2. **Оценить версию (SemVer) в `Cargo.toml`**:
   - Посмотри последний тег: `git describe --tags --abbrev=0 --match 'v*'`.
   - Посмотри изменения: `git log --oneline <last_tag>..HEAD`.
   - Проверь текущую версию в `Cargo.toml`.
   - Если версия в `Cargo.toml` ещё равна последнему тегу (не бампалась) — реши уровень (`patch` / `minor` / `major`) по правилам из `AGENTS.md` и согласуй или примени `--bump <level>`.
   - Если версия в `Cargo.toml` уже поднята (например, `1.3.1` при последнем теге `v1.2.1`) — используй `--bump none`.

3. **Прогнать локальную проверку** (если не прогонялась после последнего коммита):
   ```bash
   cargo test && cargo clippy --all-targets
   ```

4. **Запустить скрипт релиза**:
   ```bash
   chmod +x scripts/release.sh
   ./scripts/release.sh <COMMIT_SHA> --bump <none|patch|minor|major> --push --watch
   ```
   Скрипт сам:
   - при необходимости сделает bump-коммит в `master`,
   - переключит/обновит ветку `release` (`merge --ff-only` или `cherry-pick`),
   - поставит аннотированный тег `v<version>` с перечнем коммитов,
   - запушит `release` и тег в `origin`,
   - дождётся окончания `release.yml` через `gh run watch` и выведет ссылку на опубликованный GitHub Release.

5. **Проверка результата**:
   - Убедись, что на GitHub Release (`gh release view v<version>`) прикреплены все 4 файла:
     - `bitbybeat-linux-x64.zip`
     - `bitbybeat-windows-x64.zip`
     - `bitbybeat-windows-gnu-x64.zip`
     - `SHA256SUMS.txt`
