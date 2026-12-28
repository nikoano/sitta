# Безопасность Sitta

## Проверка выпуска

Короткая команда из [README](README.md#установка-на-linux) передаёт скачанный скрипт напрямую оболочке с правами root. Проверки внутри скрипта относятся к загружаемым им файлам. Проверить подпись самого скрипта до запуска можно отдельно.

В [последнем выпуске](https://github.com/nikoano/sitta/releases/latest) у файлов `install.sh`, `SHA256SUMS`, `sitta-linux-amd64` и `sitta-linux-arm64` есть отдельные подписи `<имя файла>.sigstore.json`. Для проверки нужен [Cosign 3](https://docs.sigstore.dev/cosign/system_config/installation/). Подпись должна соответствовать [workflow сборки](.github/workflows/build.yml) и тегу выпуска. Примеры определяют этот тег по перенаправлению `releases/latest`, чтобы проверить подпись именно этого выпуска.

### Установка с проверкой скрипта

Пример для Bash загружает установщик и его подпись из одного выпуска. Если загрузка или проверка завершится ошибкой, скрипт не запустится. Параметр `--version` закрепляет тот же выпуск для бинарника. Для проверки его подписи Cosign должен быть доступен и в системном `PATH` установщика.

```bash
(
  set -eu
  repo=https://github.com/nikoano/sitta
  release=$(curl -qfsSL --proto '=https' -o /dev/null -w '%{url_effective}' "$repo/releases/latest")
  tag=${release##*/}
  [[ "$release" == "$repo/releases/tag/$tag" && "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]
  work=$(mktemp -d)
  cd "$work"
  curl -fsSLO "$repo/releases/download/$tag/install.sh"
  curl -fsSLO "$repo/releases/download/$tag/install.sh.sigstore.json"
  cosign verify-blob --bundle install.sh.sigstore.json \
    --certificate-identity "$repo/.github/workflows/build.yml@refs/tags/$tag" \
    --certificate-oidc-issuer https://token.actions.githubusercontent.com install.sh
  sudo sh install.sh install --version "$tag"
)
```

При установке и обновлении Sitta сверяет SHA-256 бинарника со значением из `SHA256SUMS`. Если контрольная сумма отсутствует или не совпадает, установка прерывается. Сама по себе сверка с файлом из того же источника позволяет обнаружить повреждение при загрузке, но не подтверждает издателя.

При отсутствии Cosign в системном `PATH` установщик выводит предупреждение и продолжает работу после сверки SHA-256. Если Cosign найден, нужны действительные подписи и бинарника, и списка сумм. Ошибка загрузки подписи или её проверки останавливает установку до замены бинарника.

Команда `sudo sitta update` использует установщик из уже установленного бинарника.

### Проверка бинарника

Для Linux amd64 в примере используется файл `sitta-linux-amd64`. Для arm64 значение `asset` меняется на `sitta-linux-arm64`. Команды рассчитаны на пустой каталог.

```bash
(
  set -eu
  repo=https://github.com/nikoano/sitta
  release=$(curl -qfsSL --proto '=https' -o /dev/null -w '%{url_effective}' "$repo/releases/latest")
  tag=${release##*/}
  [[ "$release" == "$repo/releases/tag/$tag" && "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]
  asset=sitta-linux-amd64
  for file in SHA256SUMS "$asset"; do
    curl -fsSLO "$repo/releases/download/$tag/$file"
    curl -fsSLO "$repo/releases/download/$tag/$file.sigstore.json"
    cosign verify-blob --bundle "$file.sigstore.json" \
      --certificate-identity "$repo/.github/workflows/build.yml@refs/tags/$tag" \
      --certificate-oidc-issuer https://token.actions.githubusercontent.com "$file"
  done
  sum=$(awk -v file="$asset" '$2 == file { print $1 }' SHA256SUMS)
  actual=$(sha256sum "$asset")
  test "${actual%% *}" = "$sum"
  chmod +x "$asset"
)
```

### Проверка образа

В GHCR подписан digest общего индекса для amd64 и arm64. Для развёртывания можно закрепить проверенный digest в имени образа.

```bash
(
  set -eu
  repo=https://github.com/nikoano/sitta
  release=$(curl -qfsSL --proto '=https' -o /dev/null -w '%{url_effective}' "$repo/releases/latest")
  tag=${release##*/}
  [[ "$release" == "$repo/releases/tag/$tag" && "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]
  cosign verify \
    --certificate-identity "$repo/.github/workflows/build.yml@refs/tags/$tag" \
    --certificate-oidc-issuer https://token.actions.githubusercontent.com \
    ghcr.io/nikoano/sitta:latest
)
```
