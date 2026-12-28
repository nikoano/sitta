# Разработка Sitta

[Руководство по установке и настройке](../README.md) · [Нагрузочные тесты](benchmarks.md) · [Проверка подписей](../SECURITY.md)

## Сборка для Linux

Команды выполняются из корня репозитория. Нужны rustup, компилятор C и CMake. Версия Rust, Clippy и rustfmt заданы в [rust-toolchain.toml](../rust-toolchain.toml). Для статического бинарника дополнительно нужен `musl-tools`. В [CI](../.github/workflows/build.yml) Linux amd64 и arm64 собираются на отдельных нативных машинах.

```bash
cargo build --locked --release
./target/release/sitta --version
```

Для [запуска из исходников](../README.md#запуск-из-исходников) достаточно этого бинарника. Контейнер и проверка установщика в chroot используют статическую сборку.

## Локальный образ

Для Linux amd64 цель Rust — `x86_64-unknown-linux-musl`. На Linux arm64 используется `aarch64-unknown-linux-musl`. Docker упаковывает готовый бинарник по [рецепту выпуска](../.github/release.Dockerfile). Контекст сборки содержит только файл `sitta`.

```bash
target=x86_64-unknown-linux-musl
rustup target add "$target"
cargo build --locked --release --target "$target"
context=$(mktemp -d)
cp "target/$target/release/sitta" "$context/sitta"
docker build -f .github/release.Dockerfile -t sitta:2.5.0-local "$context"
docker run --rm sitta:2.5.0-local --version
```

В [примерах с Docker](../README.md#docker-run) и Compose переменная `SITTA_IMAGE=sitta:2.5.0-local` выбирает этот образ. У него одна архитектура. Публикация в GHCR для локальной проверки не требуется.

## Проверки

Для тестов API нужен Python 3. Скрипты запускают отдельные экземпляры Sitta на loopback с временными каталогами. Команды для обычной сборки используют `target/debug/sitta`.

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked
python3 -B tests/registry.py --binary target/debug/sitta
python3 -B tests/npm.py --binary target/debug/sitta
python3 -B tests/pypi.py --binary target/debug/sitta
python3 -B tests/management.py --binary target/debug/sitta
python3 -B tests/release.py
```

| Сценарий | Что проверяет |
|---|---|
| [registry.py](../tests/registry.py) | OCI, Generic и Maven, права, прерванные загрузки, диапазоны, контрольные суммы, индексы OCI, Referrers, миграции и повторный запуск |
| [npm.py](../tests/npm.py), [pypi.py](../tests/pypi.py) | Публикация, параллельная запись, теги npm, Simple API, доступ к архивам и сохранность после GC |
| [management.py](../tests/management.py) | Один объект в пяти реестрах, одновременные запросы, страницы каталога, отключение протоколов, отмена и подтверждение удаления, GC, аварийное завершение и восстановление |
| [release.py](../tests/release.py) | Сценарий выпуска с локальными заменами git, gh, Docker и Cosign |

Модульные тесты TUI работают с тестовым терминалом. Для Telegram используется локальная имитация Bot API.

### Контейнер и установщик

[Тест Docker](../tests/docker.py) использует локальный образ из раздела выше, Docker с Buildx и хранилищем образов containerd. Он проверяет вход, push и pull, права `reader`, сборку для amd64 и arm64 и восстановление после заполнения тестового тома. Конфигурация Docker временная, тестовые образы остаются локально.

```bash
python3 -B tests/docker.py --image sitta:2.5.0-local
```

[Тест установщика](../tests/install.py) требует root и статического BusyBox. Временный chroot содержит имитации systemd и OpenRC. Для проверки интерактивного мастера в псевдотерминале используется статический бинарник из раздела «Локальный образ» и то же значение `target`.

```bash
sudo python3 -B tests/install.py
sudo python3 -B tests/install.py --binary "target/$target/release/sitta"
```

### OCI Distribution 1.1.1

В CI выполняются три категории [официального набора тестов](https://github.com/opencontainers/distribution-spec/tree/v1.1.1/conformance) — Pull, Push и Content Discovery. Категория Content Management включает удаление манифеста по digest и проверку списка тегов после удаления. Удаление манифестов OCI в Sitta отключено, поэтому эта категория в CI не входит.

Для локальной проверки нужен Go. В каталоге `conformance` репозитория `opencontainers/distribution-spec` на теге `v1.1.1` команда `CGO_ENABLED=0 go test -mod=readonly -c` собирает файл `conformance.test`. Путь к нему передаётся параметром `--conformance` при запуске тестов из корня Sitta.

```bash
python3 -B tests/registry.py --binary target/debug/sitta --conformance /path/to/conformance.test
```

Проверка проходит в отдельном временном хранилище. Отчёты сохраняются в `target/oci/report.html` и `target/oci/junit.xml`.

## Выпуск

Для выпуска из интерфейса GitHub есть отдельный [workflow Release](../.github/workflows/release.yml). В меню **Actions → Release → Run workflow** выбирается ветка с нужной версией в `Cargo.toml`. Например, для версии `2.5.0` workflow создаёт тег `v2.5.0` на выбранном коммите. Создавать тег или черновик выпуска вручную не требуется.

В сводке Release появляется ссылка на [сборку и публикацию](../.github/workflows/build.yml). Первый workflow заканчивается после запуска второго. Выпуск готов после успешного завершения задания **Выпуск GitHub Releases и GHCR**.

При повторном запуске для того же коммита Release использует существующий тег. Если тег указывает на другой коммит или его имя занято веткой, запуск прерывается. Прямая отправка тега `vX.Y.Z`, совпадающего с версией в `Cargo.toml`, также запускает выпуск. Обычная сборка ветки выполняет только проверки.

Из проверенных бинарников Linux amd64 и arm64 собирается единый образ для двух платформ. [Сценарий выпуска](../.github/release.sh) подписывает файлы и образ с помощью Cosign, публикует файлы в GitHub Releases и образ в GHCR. Подробности и команды проверки приведены в [SECURITY.md](../SECURITY.md).
