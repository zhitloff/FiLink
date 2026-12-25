# AGENTS.md — FiLink

## Обязательная сборка дистрибутива

После завершения **любой** задачи, изменяющей код проекта, всегда собирай новый
дистрибутив для Windows x64. Задачу нельзя считать завершённой без готового
артефакта в `dist/`.

### Порядок действий

1. Если код изменился после предыдущей сборки, подними версию в
   `Cargo.toml` (`[workspace.package] version`) и добавь раздел в
   `CHANGELOG.md`.
2. Запусти проверки:

   ```powershell
   cargo test --workspace -- --test-threads=1
   ```

   Тесты ядра/обнаружения занимают фиксированный порт, поэтому запускай их
   последовательно (`--test-threads=1`), иначе возможна ошибка `AddrInUse`.

3. Собери release-бинарник:

   ```powershell
   cargo build --release -p filink-app
   ```

4. Скопируй `target/release/filink.exe` в
   `dist/filink-<version>-windows-x64.exe`.

5. Обнови `dist/build-info.txt`:

   ```text
   name=FiLink
   version=<version>
   built=<YYYY-MM-DD HH:MM:SS>Z
   target=windows-x64
   kind=single-exe
   sha256=<sha256 exe строчными буквами>
   ```

6. Закоммить все изменения задачи (код, `Cargo.toml`, `Cargo.lock`,
   `CHANGELOG.md`, `README.md`, новые файлы и т. п.) в git. Задачу нельзя
   считать завершённой, пока рабочая копия не чистая (`git status` не содержит
   изменений, кроме игнорируемых `dist/` и `target/`). Не закоммиченные
   изменения не должны оставаться.

7. В ответе укажи путь к новому exe, версию, sha256, результат тестов и хеш
   коммита.

`dist/` не отслеживается git (см. `.gitignore`), но артефакт и `build-info.txt`
обязательно должны быть созданы локально.
