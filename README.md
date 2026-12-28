# Sitta

**Sitta — приватный реестр образов, пакетов и файлов для Linux.** По умолчанию работает реестр Docker/OCI. Для библиотек Maven и Gradle, пакетов npm и Python (PyPI) и произвольных файлов (Generic) можно включить отдельные реестры. Все они используют одно хранилище со встроенной SQLite.

Sitta запускается [как служба Linux](#установка-на-linux), [одним бинарником](#готовый-бинарник), [в Docker](#docker-run), [через Compose](#docker-compose) или [в Kubernetes](#установка-в-kubernetes). Для настройки есть [интерактивный мастер](#мастер-настройки), [терминальный интерфейс](#терминальный-интерфейс), [файл YAML и переменные окружения](#настройки).

[Установка](#установка) · [Первый запуск](#первый-запуск) · [Клиенты](#подключение-клиентов) · [Управление](#управление-реестром) · [Устройство](#как-устроена-sitta) · [Сравнение](#сравнение-с-другими-реестрами) · [Настройки](#настройки) · [Разработка](#разработка)

## Установка

Установщик загружает [последний выпуск](https://github.com/nikoano/sitta/releases/latest). Для Docker, Compose и Kubernetes используется образ `ghcr.io/nikoano/sitta:latest`.

### Установка на Linux

Для постоянной работы на Linux amd64 или arm64 подходят systemd и OpenRC. Нужны curl, права root и свободный порт 5000. [Скрипт](install.sh) выполняется от root. Доступна [проверка подписи скрипта до запуска](SECURITY.md#установка-с-проверкой-скрипта).

```sh
curl -fsSL https://github.com/nikoano/sitta/releases/latest/download/install.sh | sudo sh -s -- install
```

Служба сразу запускается на `127.0.0.1:5000`. При первой установке создаются пользователи `admin` и `reader` со случайными паролями. Они находятся в `/etc/sitta/config.yaml`, доступном root и группе `sitta`. Исполняемый файл — `/usr/local/bin/sitta`, каталог данных — `/var/lib/sitta`. Состояние показывает `sudo sitta status`. Дальше можно [опубликовать первый образ](#первый-образ).

Установщик сверяет SHA-256 бинарника. Если в системном `PATH` есть Cosign, он также проверяет подписи бинарника и `SHA256SUMS`. Без Cosign установка продолжается с предупреждением.

### Установка с мастером

<details>
<summary>Настройка до первого запуска службы</summary>

Режим `install -i` позволяет настроить адрес и пользователей до запуска службы. Нужны Linux с systemd или OpenRC, curl, права root, терминал и доступ к `/proc`. В примере для Linux amd64 [проверенный бинарник](SECURITY.md#проверка-бинарника) лежит в текущем каталоге.

```bash
sudo ./sitta-linux-amd64 install -i
```

Для arm64 имя файла — `sitta-linux-arm64`. Мастер сохраняет YAML, затем установщик проверяет настройки от имени пользователя службы и запускает сервер. Для уже работающей службы мастер открывается командой `sudo sitta setup`.

</details>

### Готовый бинарник

<details>
<summary>Запуск в терминале без systemd и OpenRC</summary>

Для запуска без установки службы достаточно [бинарника из последнего выпуска](https://github.com/nikoano/sitta/releases/latest) под архитектуру машины и свободного порта 5000. В примере для Linux amd64 [проверенный файл](SECURITY.md#проверка-бинарника) лежит в текущем каталоге. В Bash пароли вводятся без вывода на экран. Они должны различаться.

```bash
export SITTA_PUBLIC_URL=http://127.0.0.1:5000
export SITTA_STORAGE_PATH="$PWD/data"
read -rsp 'Пароль admin: ' SITTA_ADMIN_PASSWORD
echo
read -rsp 'Пароль reader: ' SITTA_READER_PASSWORD
echo
export SITTA_ADMIN_PASSWORD SITTA_READER_PASSWORD
./sitta-linux-amd64 check && ./sitta-linux-amd64 serve
```

Сервер слушает `127.0.0.1:5000` до нажатия Ctrl+C. При повторном запуске нужны тот же каталог и пароли. Для постоянных настроек подходит [файл YAML](#пример-конфигурации).

</details>

### Docker Run

<details>
<summary>Контейнер с томом sitta-data и локальным портом 5000</summary>

Для одного контейнера с постоянным томом нужны Docker, Bash, свободный порт 5000 и два разных пароля. По умолчанию используется [образ из GHCR](https://github.com/nikoano/sitta/pkgs/container/sitta). Переменная `SITTA_IMAGE` позволяет указать конкретный тег, [проверенный digest](SECURITY.md#проверка-образа) или локальный образ.

```bash
read -rsp 'Пароль admin: ' SITTA_ADMIN_PASSWORD
echo
read -rsp 'Пароль reader: ' SITTA_READER_PASSWORD
echo
export SITTA_ADMIN_PASSWORD SITTA_READER_PASSWORD
docker run -d --name sitta --restart unless-stopped \
  -p 127.0.0.1:5000:5000 -v sitta-data:/var/lib/sitta \
  -e SITTA_PUBLIC_URL=http://127.0.0.1:5000 \
  -e SITTA_ADMIN_PASSWORD -e SITTA_READER_PASSWORD \
  "${SITTA_IMAGE:-ghcr.io/nikoano/sitta:latest}"
```

После сообщения о запуске в `docker logs sitta` готовность проверяется командой `docker exec sitta /usr/local/bin/sitta ready`.

Сервер работает с UID и GID 65532. При подключении каталога хоста вместо тома `sitta-data` этому пользователю нужна запись в каталог. Для перехода на другой образ сохраняются том и настройки.

</details>

### Docker Compose

<details>
<summary>Файл compose.yaml и запуск с паролями из окружения</summary>

Для запуска через [Docker Compose](https://docs.docker.com/compose/how-tos/environment-variables/set-environment-variables/) нужны свободный порт 5000 и файл `compose.yaml` в отдельном каталоге. Два разных пароля передаются из окружения Bash. По умолчанию Compose создаёт именованный том в пределах проекта.

```yaml
services:
  sitta:
    image: "${SITTA_IMAGE:-ghcr.io/nikoano/sitta:latest}"
    restart: unless-stopped
    healthcheck:
      test: ["CMD", "/usr/local/bin/sitta", "ready"]
      interval: 10s
      timeout: 5s
      retries: 6
    ports:
      - "127.0.0.1:5000:5000"
    environment:
      SITTA_PUBLIC_URL: http://127.0.0.1:5000
      SITTA_ADMIN_PASSWORD: "${SITTA_ADMIN_PASSWORD:?SITTA_ADMIN_PASSWORD is required}"
      SITTA_READER_PASSWORD: "${SITTA_READER_PASSWORD:?SITTA_READER_PASSWORD is required}"
    volumes:
      - data:/var/lib/sitta
volumes:
  data:
```

```bash
read -rsp 'Пароль admin: ' SITTA_ADMIN_PASSWORD
echo
read -rsp 'Пароль reader: ' SITTA_READER_PASSWORD
echo
export SITTA_ADMIN_PASSWORD SITTA_READER_PASSWORD
docker compose up -d --wait
```

Параметр [`--wait`](https://docs.docker.com/reference/cli/docker/compose/up/) ожидает успешной проверки `ready`. Оба варианта Docker привязывают порт к [локальному адресу хоста](https://docs.docker.com/engine/network/port-publishing/). Для удалённых клиентов нужен [HTTPS](#внешний-доступ). Пароли в окружении контейнера видны пользователям с доступом к настройкам Docker.

</details>

### Установка в Kubernetes

Этот вариант запускает саму Sitta. Если реестр уже работает и нужно скачивать образы приложений, подходит раздел [Kubernetes как клиент](#kubernetes-как-клиент).

<details>
<summary>Deployment, PVC, Secret и Traefik</summary>

[Манифест](examples/kubernetes.yaml) рассчитан на один Pod, том ReadWriteOnce на 20 ГиБ и Traefik с [IngressRoute](https://doc.traefik.io/traefik/reference/routing-configuration/kubernetes/crd/http/ingressroute/). Нужен класс хранения по умолчанию с поддержкой блокировок и атомарного переименования. При [обновлении Deployment](https://kubernetes.io/docs/concepts/workloads/controllers/deployment/#strategy) стратегия `Recreate` останавливает прежний Pod до запуска нового.

В примере используется существующее пространство имён `registry`. До применения локальной копии `sitta.yaml` нужны следующие настройки.

- В Secret `sitta-passwords` заданы два разных пароля вместо `REPLACE_…`. Заполненный файл хранится вне репозитория с ограниченным доступом.
- В `SITTA_PUBLIC_URL` и правиле `Host` указан один домен. В том же пространстве имён есть TLS-секрет `sitta-tls`. Ноды могут скачать образ самой Sitta.
- В шаблоне включены OCI и еженедельная [очистка](#очистка-хранилища). Для каждого дополнительного реестра в Deployment задаётся [переменная окружения](#переменные-окружения), а в IngressRoute добавляется маршрут к его HTTP-префиксу.

```bash
kubectl -n registry apply -f sitta.yaml
kubectl -n registry rollout status deployment/sitta
kubectl -n registry exec deployment/sitta -- /usr/local/bin/sitta ready
```

</details>

### Запуск из исходников

<details>
<summary>Сборка текущей версии через Cargo и запуск в терминале</summary>

Для сборки нужны rustup, компилятор C и CMake. Команды выполняются в Bash из корня репозитория. [rust-toolchain.toml](rust-toolchain.toml) задаёт версию Rust. Сервер слушает `127.0.0.1:5000` и пишет данные в `./data`. При первом запуске нужны два разных пароля.

```bash
cargo build --locked --release
export SITTA_PUBLIC_URL=http://127.0.0.1:5000
export SITTA_STORAGE_PATH="$PWD/data"
read -rsp 'Пароль admin: ' SITTA_ADMIN_PASSWORD
echo
read -rsp 'Пароль reader: ' SITTA_READER_PASSWORD
echo
export SITTA_ADMIN_PASSWORD SITTA_READER_PASSWORD
./target/release/sitta check && ./target/release/sitta serve
```

Команда `check` проверяет настройки без создания каталога и открытия порта. Команда `serve` запускает сервер в текущем терминале. Остановка — Ctrl+C. [Сборка контейнера из исходников](docs/development.md#локальный-образ) описана отдельно.

</details>

## Первый запуск

### Первый образ

На той же машине, где реестр слушает `127.0.0.1:5000`, нужны Docker, локальный образ `my-app:1.0` и пароли двух пользователей. При запуске как службы пароли находятся в `/etc/sitta/config.yaml`. В остальных локальных примерах это значения, введённые при запуске. Для проверки на машине без готового приложения можно создать образ командой `docker build -t my-app:1.0 .` в каталоге проекта с Dockerfile.

```bash
host=127.0.0.1:5000
docker login "$host" -u admin
docker tag my-app:1.0 "$host/team/my-app:1.0"
docker push "$host/team/my-app:1.0"
docker login "$host" -u reader
docker pull "$host/team/my-app:1.0"
```

Docker запрашивает пароль при каждом входе. После второго входа клиент работает от имени `reader`. При успешном `pull` digest манифеста совпадает с опубликованным. Для следующей публикации снова нужна учётная запись с правом записи.

### Где менять настройки

| Способ запуска | Настройки и данные | Применение изменений |
|---|---|---|
| Служба Linux | `sudo sitta setup` или `/etc/sitta/config.yaml`, данные в `/var/lib/sitta` | `sudo systemctl restart sitta` или `sudo rc-service sitta restart` |
| Бинарник | Файл из `--config` или переменные процесса, в локальном примере данные в `./data` | Остановка и повторный запуск `serve` с тем же каталогом |
| Docker Run | Переменные контейнера, том `sitta-data` | Новый контейнер с тем же томом после остановки прежнего |
| Compose | `environment` в `compose.yaml`, том `data` проекта | `docker compose up -d` с заданными паролями |
| Kubernetes | Deployment, Secret и PVC | Обновление манифеста и замена Pod. После изменения только Secret нужна команда `kubectl -n registry rollout restart deployment/sitta` |

Команда `sudo sitta tui` открывает [терминальный интерфейс](#терминальный-интерфейс) установленной службы. Для проверки конфигурации и связи со службой есть `sudo sitta doctor`. В Docker [локальные команды](#управление-реестром) выполняются внутри контейнера, например `docker exec sitta /usr/local/bin/sitta status`.

### Выбор реестров

Каждый протокол включается отдельно. При отсутствии раздела `registries` работает только OCI. В примере включены все пять реестров.

```yaml
registries:
  oci: true
  generic: true
  maven: true
  npm: true
  pypi: true
```

[Переменные окружения](#настройки) имеют приоритет над YAML. Те же переключатели доступны на шаге «Сервер» в `sitta setup`. После [перезапуска службы](#где-менять-настройки) команда `sitta status` показывает действующие настройки в `registries`.

Выключенный реестр отвечает HTTP 404. При `oci: false` недоступны и `/v2/`, и `/auth`. При отключении всех реестров остаются доступны локальное управление и настроенный Telegram-бот. Переключение сохраняет данные и не меняет [правила очистки](#очистка-хранилища).

Например, к заполненному реестру Docker можно добавить Maven, задав `maven: true` в разделе `registries` или `SITTA_REGISTRIES_MAVEN=true` в окружении. После перезапуска с прежним каталогом данных образы доступны по прежним именам.

### Внешний доступ

В примерах для удалённого доступа реестру выделен домен `registry.example.org`. Клиенты и ноды Kubernetes должны разрешать это имя и доверять сертификату. Sitta принимает HTTP за обратным прокси, который завершает TLS. Прямой доступ внешних клиентов к HTTP-порту Sitta должен быть закрыт. В поле `server.public_url` указывается адрес, который видят клиенты, без пути и без `/v2/`. HTTP в этом поле разрешён только для `localhost` и loopback-адресов.

В примерах ниже Sitta и прокси работают на одном хосте. Фрагмент YAML задаёт адреса для бинарника. В контейнере сохраняется внутренний `SITTA_LISTEN=0.0.0.0:5000`, порт публикуется на `127.0.0.1` хоста, а `SITTA_PUBLIC_URL` получает значение `https://registry.example.org`.

```yaml
server:
  listen: 127.0.0.1:5000
  public_url: https://registry.example.org
```

На выделенном домене можно направить все пути в Sitta. Для выборочной маршрутизации нужны `/v2/` и `/auth` для OCI, а также префиксы включённых реестров — `/maven/`, `/npm/`, `/pypi/` и `/generic/`. Прокси должен передавать `Authorization` и параметры запроса, поддерживать PATCH и достаточно большие тела запросов. Для пакетов npm вида `@team/demo` важно сохранить `%2F` в URL.

<details>
<summary>Nginx с готовым сертификатом</summary>

В секции `http` используется отдельный виртуальный сервер. [proxy_pass без URI](https://nginx.org/en/docs/http/ngx_http_proxy_module.html#proxy_pass) сохраняет исходный путь. В примере [лимит тела одного запроса](https://nginx.org/en/docs/http/ngx_http_core_module.html#client_max_body_size) составляет 10 ГиБ. Его можно изменить под размер слоёв и пакетов.

```nginx
server {
    listen 443 ssl;
    server_name registry.example.org;
    ssl_certificate     /etc/nginx/tls/fullchain.pem;
    ssl_certificate_key /etc/nginx/tls/privkey.pem;
    client_max_body_size 10g;

    location / {
        proxy_pass http://127.0.0.1:5000;
        proxy_http_version 1.1;
        proxy_set_header Host $http_host;
        proxy_set_header Connection "";
        proxy_request_buffering off;
        proxy_buffering off;
        proxy_read_timeout 300s;
        proxy_send_timeout 300s;
    }
}
```

</details>

<details>
<summary>Caddy с автоматическим HTTPS</summary>

Для публичного домена с настроенным DNS и доступными портами 80 и 443 Caddy может [получить сертификат автоматически](https://caddyserver.com/docs/automatic-https). В `Caddyfile` достаточно [reverse_proxy](https://caddyserver.com/docs/caddyfile/directives/reverse_proxy).

```caddyfile
registry.example.org {
    reverse_proxy 127.0.0.1:5000
}
```

</details>

<details>
<summary>Traefik с файловым провайдером</summary>

В примере настроены точка входа `websecure` и получение сертификатов через `letsencrypt`. Динамическая конфигурация задаёт [маршрут](https://doc.traefik.io/traefik/reference/routing-configuration/http/routing/router/) и [адрес сервиса](https://doc.traefik.io/traefik/reference/routing-configuration/http/load-balancing/service/). Если Traefik работает в отдельном контейнере, ему нужен доступный по сети адрес Sitta вместо `127.0.0.1`.

```yaml
http:
  routers:
    sitta:
      rule: "Host(`registry.example.org`)"
      entryPoints: [websecure]
      service: sitta
      tls:
        certResolver: letsencrypt
  services:
    sitta:
      loadBalancer:
        servers:
          - url: http://127.0.0.1:5000
```

При отказе на запросах npm с `%2F` важны [настройки точки входа](https://doc.traefik.io/traefik/reference/install-configuration/entrypoints/) для закодированных символов. Для долгой загрузки больших файлов также важен `transport.respondingTimeouts.readTimeout`.

</details>

### Проверка доступа

При включённом OCI запрос без учётных данных должен вернуть `401 Unauthorized`. В заголовке `WWW-Authenticate` ожидается `Bearer` с `realm="https://registry.example.org/auth"`. Адрес `127.0.0.1` в этом заголовке на внешнем домене указывает на неверный `public_url`.

```bash
curl -sS -D - -o /dev/null https://registry.example.org/v2/
docker login registry.example.org -u reader
```

Если вход проходит, но при загрузке слоя появляется HTTP 413, стоит проверить лимит тела запроса на прокси. При HTTP 404 на адресе реестра пакетов важны и переключатель протокола, и маршрут на прокси.

## Подключение клиентов

| Задача | Инструкции |
|---|---|
| Публикация и запуск образов | [Docker и Buildx](#docker-и-buildx) · [Compose](#docker-compose-как-клиент) · [Podman](#podman) |
| Загрузка образов на ноды | [Kubernetes](#kubernetes-как-клиент) · [containerd, K3s, RKE2 и MicroK8s](#собственный-центр-сертификации) |
| Чарты, SBOM и сборки | [Helm OCI](#helm-oci) · [ORAS](#oras) · [GitHub Actions и GitLab CI](#github-actions-и-gitlab-ci) |
| Библиотеки JVM | [Maven](#настройка-maven) · [Gradle](#настройка-gradle) |
| JavaScript | [npm и pnpm](#npm-и-pnpm) · [Yarn](#yarn) |
| Python | [Twine](#публикация-через-twine) · [pip и uv](#установка-через-pip-и-uv) |
| Произвольные файлы | [Generic и curl](#файлы-generic) |

В примерах используется внешний адрес `https://registry.example.org`. Для публикации подходит роль `writer` или `admin`, для скачивания достаточно `reader`. [Права пользователей](#пользователи-и-права-доступа) действуют во всех включённых реестрах. Sitta хранит собственные публикации. Для зависимостей из других источников клиенту нужны соответствующие репозитории.

В примерах Maven, Gradle и npm используются переменные `SITTA_USER` и `SITTA_PASSWORD` на стороне клиента. В Bash их можно задать для текущего сеанса без записи пароля в историю команд.

```bash
read -rp 'Имя пользователя Sitta: ' SITTA_USER
read -rsp 'Пароль: ' SITTA_PASSWORD
echo
export SITTA_USER SITTA_PASSWORD
```

### Docker и Buildx

[Команда входа Docker](https://docs.docker.com/reference/cli/docker/login/) принимает имя хоста с необязательным портом без схемы и пути. Пароль запрашивается в терминале.

Готовый локальный образ `my-app:1.0` получает полное имя с адресом Sitta и [публикуется](https://docs.docker.com/reference/cli/docker/image/push/) в репозитории `team/my-app`.

```bash
docker login registry.example.org -u admin
docker tag my-app:1.0 registry.example.org/team/my-app:1.0
docker push registry.example.org/team/my-app:1.0
```

[Сборка для нескольких платформ](https://docs.docker.com/build/building/multi-platform/) сразу публикует результат. Для неё нужны Dockerfile в текущем каталоге и сборщик Buildx с поддержкой обеих архитектур. В примере используется отдельный тег `1.0-multi`, чтобы сохранить исходный образ под тегом `1.0`.

```bash
docker buildx build --platform linux/amd64,linux/arm64 \
  --tag registry.example.org/team/my-app:1.0-multi --push .
```

На машине, где запускается приложение, [скачивание](https://docs.docker.com/reference/cli/docker/image/pull/) доступно по тегу или digest. Для фиксации конкретной сборки вместо `:1.0` указывается `@sha256:…` с полным digest манифеста из вывода `docker push`.

```bash
docker login registry.example.org -u reader
docker pull registry.example.org/team/my-app:1.0
```

### Docker Compose как клиент

В `compose.yaml` приложения достаточно полного имени образа. [Compose](https://docs.docker.com/reference/cli/docker/compose/pull/) использует учётные данные того пользователя, который запускает команды Docker.

```yaml
services:
  app:
    image: registry.example.org/team/my-app:1.0
```

```bash
docker login registry.example.org -u reader
docker compose pull app
docker compose up -d app
```

### Podman

Для [публикации](https://docs.podman.io/en/latest/markdown/podman-push.1.html) образ `my-app:1.0` должен быть в локальном хранилище Podman. При [входе](https://docs.podman.io/en/latest/markdown/podman-login.1.html) пароль вводится в терминале.

```bash
podman login -u admin registry.example.org
podman push my-app:1.0 docker://registry.example.org/team/my-app:1.0
```

Учётной записи `reader` доступно [скачивание](https://docs.podman.io/en/latest/markdown/podman-pull.1.html) образа.

```bash
podman login -u reader registry.example.org
podman pull registry.example.org/team/my-app:1.0
```

### Kubernetes как клиент

Образ `registry.example.org/team/my-app:1.0` уже опубликован в Sitta, а в кластере есть пространство имён `apps`. Каждой ноде, где может запуститься приложение, нужны DNS для `registry.example.org` и доступ к `/v2/` и `/auth` по HTTPS. Если ноды доверяют сертификату реестра, достаточно [учётных данных для загрузки образа](https://kubernetes.io/docs/tasks/configure-pod-container/pull-image-private-registry/). Это работает и в K3s, RKE2 и MicroK8s.

#### Доступ для одного приложения

В примере Bash запрашивает пароль пользователя `reader` без вывода на экран. `kubectl` получает [Secret](https://kubernetes.io/docs/concepts/configuration/secret/#docker-config-secrets) через стандартный ввод. Пароль не попадает в аргументы процессов. Secret и Pod должны находиться в одном пространстве имён.

```bash
(
  set +x
  set -eo pipefail
  IFS= read -rsp 'Пароль reader: ' password
  echo
  auth=$(printf 'reader:%s' "$password" | base64 | tr -d '\n')
  kubectl create -f - <<YAML
apiVersion: v1
kind: Secret
metadata:
  name: sitta-pull
  namespace: apps
type: kubernetes.io/dockerconfigjson
stringData:
  .dockerconfigjson: '{"auths":{"registry.example.org":{"auth":"$auth"}}}'
YAML
)
```

В манифесте Pod ссылка на Secret находится в `spec.imagePullSecrets`, в Deployment — в `spec.template.spec.imagePullSecrets`. В примере `imagePullPolicy: Always` позволяет проверить доступ к реестру даже при наличии образа на ноде.

```yaml
apiVersion: v1
kind: Pod
metadata:
  name: my-app
  namespace: apps
spec:
  imagePullSecrets:
    - name: sitta-pull
  containers:
    - name: app
      image: registry.example.org/team/my-app:1.0
      imagePullPolicy: Always
```

Для манифеста в `my-app.yaml` команда `kubectl apply -f my-app.yaml` создаёт Pod. При `ImagePullBackOff` причина видна в разделе `Events` команды `kubectl -n apps describe pod my-app`. Ошибка `FailedToRetrieveImagePullSecret` указывает на проблему с доступом к Secret, `401 Unauthorized` — с авторизацией, `x509: certificate signed by unknown authority` — с доверием к сертификату на ноде.

#### Доступ для нескольких приложений

Для общей настройки подходит отдельный [ServiceAccount](https://kubernetes.io/docs/tasks/configure-pod-container/configure-service-account/#add-imagepullsecrets-to-a-service-account) в том же пространстве имён.

```yaml
apiVersion: v1
kind: ServiceAccount
metadata:
  name: sitta-reader
  namespace: apps
imagePullSecrets:
  - name: sitta-pull
```

После создания ServiceAccount в шаблоне Deployment достаточно `spec.template.spec.serviceAccountName: sitta-reader`. Kubernetes [копирует список секретов](https://kubernetes.io/docs/reference/access-authn-authz/service-accounts-admin/#serviceaccount-admission-controller) только в новые Pod без собственного `imagePullSecrets`. Если у приложения уже есть ServiceAccount с нужными правами, ссылка на `sitta-pull` добавляется к существующему списку секретов.

#### Собственный центр сертификации

Когда сертификат реестра выдан внутренним центром сертификации (CA), его корневой сертификат в формате PEM нужен на каждой ноде, которая скачивает образы. Secret передаёт логин и пароль. Доверие к CA настраивается отдельно в среде выполнения контейнеров.

**Kubernetes с [containerd](https://github.com/containerd/containerd/blob/main/docs/hosts.md).** В `/etc/containerd/config.toml` параметр `config_path = "/etc/containerd/certs.d"` задаётся в секции, соответствующей формату конфигурации.

| Версия | Секция |
|---|---|
| containerd 1.x, `version = 2` | `[plugins."io.containerd.grpc.v1.cri".registry]` |
| containerd 2.x, `version = 3` | `[plugins."io.containerd.cri.v1.images".registry]` |

После изменения `config.toml` нужен перезапуск containerd. Если каталог реестров уже настроен, достаточно добавить в него папку `registry.example.org` с сертификатом `ca.crt` и файлом `hosts.toml`. Изменения в этой папке применяются без перезапуска.

```toml
server = "https://registry.example.org"
capabilities = ["pull", "resolve"]
ca = "ca.crt"
```

**[K3s](https://docs.k3s.io/installation/private-registry) и [RKE2](https://docs.rke2.io/install/private_registry).** Путь к сертификату задаётся в `/etc/rancher/k3s/registries.yaml` или `/etc/rancher/rke2/registries.yaml` соответственно. В примере файл CA на ноде расположен в `/etc/registry-ca.crt`.

```yaml
configs:
  "registry.example.org":
    tls:
      ca_file: /etc/registry-ca.crt
```

Настройки вступают в силу после перезапуска службы K3s или RKE2 на каждой изменённой ноде, включая серверные ноды, на которых запускаются приложения.

**[MicroK8s 1.23 и новее](https://canonical.com/microk8s/docs/registry-private).** Файлы `hosts.toml` и `ca.crt` из примера containerd располагаются в `/var/snap/microk8s/current/args/certs.d/registry.example.org/`. Вместо `kubectl` доступна команда `microk8s kubectl`.

### Helm OCI

Для примера нужен чарт в каталоге `./my-app` с полями `name: my-app` и `version: 1.0.0` в `Chart.yaml`. При публикации [Helm](https://helm.sh/docs/topics/registries/) добавляет имя чарта и версию к пути сам. При скачивании путь включает имя чарта.

```bash
helm registry login registry.example.org -u admin
helm package ./my-app
helm push my-app-1.0.0.tgz oci://registry.example.org/charts
```

```bash
helm registry login registry.example.org -u reader
helm pull oci://registry.example.org/charts/my-app --version 1.0.0
```

### ORAS

Для привязки списка компонентов нужен опубликованный образ и файл `sbom.json` в формате SPDX. [ORAS](https://oras.land/docs/commands/oras_attach/) прикрепляет его к digest образа. При переносе тега на другую сборку список компонентов остаётся у исходной. Команда [`oras discover`](https://oras.land/docs/commands/oras_discover/) показывает связанные артефакты.

```bash
oras login -u admin registry.example.org
ref=registry.example.org/team/my-app:1.0
oras attach --artifact-type application/spdx+json "$ref" sbom.json:application/spdx+json
oras discover "$ref"
```

### GitHub Actions и GitLab CI

Для CI подходит отдельная учётная запись с ролью `writer`. В примерах используются одноразовые доверенные Linux-раннеры с меткой `sitta`, доступом к Docker и HTTPS-адресу реестра. В корне проекта находится Dockerfile. Базовые образы доступны до входа в Sitta. Тег образа совпадает с SHA коммита. Пароль передаётся через стандартный ввод.

<details>
<summary>Примеры публикации из обеих систем CI</summary>

**GitHub Actions.** В [секретах репозитория](https://docs.github.com/en/actions/how-tos/write-workflows/choose-what-workflows-do/use-secrets) заданы `SITTA_USER` и `SITTA_PASSWORD`. Пример `.github/workflows/publish.yml` для защищённой ветки `main`.

```yaml
name: Публикация образа
"on":
  push:
    branches: [main]
permissions:
  contents: read
jobs:
  publish:
    runs-on: [self-hosted, linux, sitta]
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          persist-credentials: false
      - env:
          SITTA_USER: ${{ secrets.SITTA_USER }}
          SITTA_PASSWORD: ${{ secrets.SITTA_PASSWORD }}
        run: |
          image="registry.example.org/team/my-app:$GITHUB_SHA"
          docker build -t "$image" .
          printf '%s' "$SITTA_PASSWORD" | docker login registry.example.org -u "$SITTA_USER" --password-stdin
          docker push "$image"
```

**GitLab CI.** В [переменных проекта](https://docs.gitlab.com/ci/variables/) заданы защищённые `SITTA_USER` и `SITTA_PASSWORD`, для пароля включено маскирование. Задание в `.gitlab-ci.yml` запускается при публикации коммита в защищённую основную ветку. В примере у [раннера](https://docs.gitlab.com/ci/docker/using_docker_build/) с исполнителем Shell уже есть доступ к Docker.

```yaml
publish:
  tags: [sitta]
  rules:
    - if: '$CI_PIPELINE_SOURCE == "push" && $CI_COMMIT_BRANCH == $CI_DEFAULT_BRANCH && $CI_COMMIT_REF_PROTECTED == "true"'
  script:
    - |
      image="registry.example.org/team/my-app:$CI_COMMIT_SHA"
      docker build -t "$image" .
      printf '%s' "$SITTA_PASSWORD" | docker login registry.example.org -u "$SITTA_USER" --password-stdin
      docker push "$image"
```

</details>

### Maven и Gradle

В [настройках Sitta](#выбор-реестров) включён `maven`. Оба клиента используют HTTP Basic и переменные `SITTA_USER` и `SITTA_PASSWORD`. В проекте Java команда `mvn deploy` или `./gradlew publish` выбирает адрес по версии библиотеки.

| Адрес | Версии | Правила публикации |
|---|---|---|
| `/maven/releases/` | Например, `1.0.0` | Повторная загрузка тех же байтов допустима. Замена файла другим содержимым возвращает HTTP 409 |
| `/maven/snapshots/` | Например, `1.1.0-SNAPSHOT` | Поддерживаются файлы с суффиксом `-SNAPSHOT` и имена с датой и номером сборки. Файлы можно обновлять |

Сервер принимает JAR, POM, AAR, Gradle Module Metadata (`.module`), исходники, Javadoc, подписи и другие артефакты по [правилам размещения Maven](https://maven.apache.org/repositories/layout.html). Файлы `maven-metadata.xml` формирует клиент при публикации. Они обновляются и в репозитории релизов. Каждый PUT фиксируется отдельно. При одновременной публикации версий одного модуля клиенты могут перезаписать общие метаданные друг друга.

Контрольные суммы `.sha256`, `.sha512`, `.sha1` и `.md5` вычисляются за один проход при записи артефакта и доступны через GET и HEAD. При PUT файла контрольной суммы сервер сверяет её с сохранённым содержимым. Несовпадение возвращает HTTP 400. Проверка отдельной суммы не отменяет уже завершённый PUT артефакта.

#### Настройка Maven

<details>
<summary>Авторизация в settings.xml, публикация и подключение зависимости в pom.xml</summary>

В [файле `~/.m2/settings.xml`](https://maven.apache.org/settings.html#servers) записи `server` связывают учётные данные с идентификаторами репозиториев в `pom.xml`.

```xml
<settings>
  <servers>
    <server>
      <id>sitta-releases</id>
      <username>${env.SITTA_USER}</username>
      <password>${env.SITTA_PASSWORD}</password>
    </server>
    <server>
      <id>sitta-snapshots</id>
      <username>${env.SITTA_USER}</username>
      <password>${env.SITTA_PASSWORD}</password>
    </server>
  </servers>
</settings>
```

В проекте библиотеки секция `distributionManagement` внутри `project` задаёт адреса для `mvn deploy`. Maven выбирает репозиторий по версии проекта.

```xml
<distributionManagement>
  <repository>
    <id>sitta-releases</id>
    <url>https://registry.example.org/maven/releases/</url>
  </repository>
  <snapshotRepository>
    <id>sitta-snapshots</id>
    <url>https://registry.example.org/maven/snapshots/</url>
  </snapshotRepository>
</distributionManagement>
```

В проекте-потребителе секция `repositories` внутри `project` задаёт адреса для скачивания зависимостей. В примере `mvn package` получает из Sitta библиотеку `org.example:demo:1.0.0`.

```xml
<repositories>
  <repository>
    <id>sitta-releases</id>
    <url>https://registry.example.org/maven/releases/</url>
    <snapshots><enabled>false</enabled></snapshots>
  </repository>
  <repository>
    <id>sitta-snapshots</id>
    <url>https://registry.example.org/maven/snapshots/</url>
    <releases><enabled>false</enabled></releases>
    <snapshots><enabled>true</enabled></snapshots>
  </repository>
</repositories>
```

```xml
<dependencies>
  <dependency>
    <groupId>org.example</groupId>
    <artifactId>demo</artifactId>
    <version>1.0.0</version>
  </dependency>
</dependencies>
```

</details>

#### Настройка Gradle

<details>
<summary>Публикация и подключение библиотеки в build.gradle</summary>

В проекте библиотеки с `rootProject.name = 'demo'` в `settings.gradle` используется следующий `build.gradle`. Библиотека публикуется командой `./gradlew publish`. Плагин [Maven Publish](https://docs.gradle.org/current/userguide/publishing_maven.html) передаёт артефакты и метаданные в выбранный репозиторий.

```groovy
plugins {
    id 'java-library'
    id 'maven-publish'
}

group = 'org.example'
version = '1.0.0-SNAPSHOT'

def target = version.toString().endsWith('-SNAPSHOT') ? 'snapshots' : 'releases'
publishing {
    publications {
        mavenJava(MavenPublication) { from components.java }
    }
    repositories {
        maven {
            url = uri("https://registry.example.org/maven/$target/")
            credentials {
                username = System.getenv('SITTA_USER')
                password = System.getenv('SITTA_PASSWORD')
            }
            authentication { basic(BasicAuthentication) }
        }
    }
}
```

В проекте-потребителе с плагином `java` репозитории и зависимость задаются в `build.gradle`.

```groovy
repositories {
    maven {
        url = uri('https://registry.example.org/maven/releases/')
        mavenContent { releasesOnly() }
        credentials {
            username = System.getenv('SITTA_USER')
            password = System.getenv('SITTA_PASSWORD')
        }
    }
    maven {
        url = uri('https://registry.example.org/maven/snapshots/')
        mavenContent { snapshotsOnly() }
        credentials {
            username = System.getenv('SITTA_USER')
            password = System.getenv('SITTA_PASSWORD')
        }
    }
}

dependencies {
    implementation 'org.example:demo:1.0.0-SNAPSHOT'
}
```

</details>

### npm

Нужны включённый `registries.npm`, доступ к `/npm/` и учётная запись Sitta. Адрес архива в ответах npm строится по `server.public_url`. Для установки достаточно роли `reader`. Публикация и управление тегами доступны `writer` и `admin`. Используется HTTP Basic. Вход через `npm login` и выдача токенов npm не поддерживаются.

#### npm и pnpm

В примере `SITTA_USER` и `SITTA_PASSWORD` уже заданы в окружении клиента. Значение `SITTA_NPM_AUTH` содержит строку `логин:пароль` в Base64. Оно даёт доступ к реестру и хранится как секрет. Команда для Bash формирует его без вывода на экран.

```bash
export SITTA_NPM_AUTH="$(printf '%s:%s' "$SITTA_USER" "$SITTA_PASSWORD" | base64 | tr -d '\n')"
```

В пользовательском [`~/.npmrc`](https://docs.npmjs.com/cli/v11/configuring-npm/npmrc/) указываются адрес для пакетов `@team` и ссылка на переменную. [pnpm](https://pnpm.io/npmrc) также читает учётные данные из пользовательского файла. Область действия `_auth` ограничена доменом и путём.

```ini
@team:registry=https://registry.example.org/npm/
//registry.example.org/npm/:_auth=${SITTA_NPM_AUTH}
```

Для остальных имён сохраняется обычный реестр клиента. Если все зависимости хранятся в Sitta, вместо первой строки подходит `registry=https://registry.example.org/npm/`.

В примере каталог издателя содержит `package.json` с именем `@team/demo` и версией `1.0.0`. Повторная публикация этой версии возвращает HTTP 409. Тег можно переназначить или удалить без удаления версии.

```bash
npm publish --registry=https://registry.example.org/npm/
npm view @team/demo versions
npm dist-tag add @team/demo@1.0.0 beta
npm dist-tag ls @team/demo
npm dist-tag rm @team/demo beta
```

В проекте-потребителе достаточно прав `reader`. Подходит одна из двух команд.

```bash
npm install @team/demo@1.0.0
pnpm add @team/demo@1.0.0
```

Sitta поддерживает обычные пакеты и пакеты с областью имён. API аудита зависимостей npm отсутствует.

#### Yarn

Для Yarn 4 в [`.yarnrc.yml`](https://yarnpkg.com/configuration/yarnrc#npmScopes) реестр привязан к области `team`. Переменная `SITTA_NPM_IDENT` содержит `логин:пароль` без Base64, например из хранилища секретов CI.

```yaml
npmScopes:
  team:
    npmRegistryServer: "https://registry.example.org/npm/"
    npmAlwaysAuth: true
    npmAuthIdent: "${SITTA_NPM_IDENT}"
```

В проекте-потребителе команда `yarn add @team/demo@1.0.0` подключает указанную версию. Если новая версия уже видна в реестре, но Yarn сообщает `All versions … are quarantined`, причина может быть в минимальном возрасте пакета. В Yarn за него отвечает [`npmMinimalAgeGate`](https://yarnpkg.com/configuration/yarnrc#npmMinimalAgeGate), в pnpm — [`minimumReleaseAge`](https://pnpm.io/settings).

#### Ограничения публикации

Для одного PUT принимается один архив `.tgz` в Base64. Максимальный размер всего JSON — 96 МиБ, раздела `versions` — 1 МиБ, раздела `dist-tags` — 64 КиБ. При наличии `dist.integrity` или `dist.shasum` сервер сверяет SHA-512 и SHA-1 соответственно. Запись версии, тегов и ссылки на содержимое фиксируется одной транзакцией. Крупные ответы со всеми версиями пакета могут использовать временное место на томе данных.

### PyPI

Для публикации нужен включённый `registries.pypi` и роль `writer` или `admin`. Для скачивания подходит также `reader`. Индекс пакетов доступен по адресу `/pypi/simple/`, дистрибутивы — по `/pypi/files/`, публикация — по `/pypi/upload/`.

#### Публикация через Twine

В каталоге проекта с `pyproject.toml` установлены инструменты `build` и `twine`. Переменные [`TWINE_USERNAME` и `TWINE_PASSWORD`](https://twine.readthedocs.io/en/stable/) содержат имя пользователя Sitta и пароль. В `dist/` находятся только файлы публикуемой версии.

```bash
python -m build
python -m twine check dist/*
python -m twine upload --repository-url https://registry.example.org/pypi/upload/ dist/*
```

Сервер принимает wheel (`.whl`) и исходные архивы (`.tar.gz`, `.zip`). Один запрос содержит один файл. Параметр `sha256_digest` обязателен, Twine передаёт его автоматически. Лимит метаданных multipart с заголовками — 4 МиБ, файл записывается потоком. Имя и версия дистрибутива должны соответствовать имени файла. У одной версии может быть несколько файлов. Повторное имя файла в пределах проекта возвращает HTTP 409.

#### Установка через pip и uv

В примере для [pip](https://pip.pypa.io/en/stable/topics/authentication/#netrc-support) и [uv](https://docs.astral.sh/uv/concepts/authentication/http/) используется запись в пользовательском `~/.netrc` с правами `0600`. В этом файле пароль хранится открытым текстом. Учётные данные относятся ко всему хосту. Для `.netrc` подходят пароли из символов ASCII без пробелов.

```text
machine registry.example.org
  login reader
  password REPLACE_WITH_PASSWORD
```

Следующие команды показывают два варианта установки из Sitta в активное виртуальное окружение. Зависимости пакета также должны быть доступны в выбранном индексе или уже установлены.

```bash
python -m pip install --index-url https://registry.example.org/pypi/simple/ sitta-demo==1.0.0
uv pip install --index-url https://registry.example.org/pypi/simple/ sitta-demo==1.0.0
```

[Simple API](https://packaging.python.org/en/latest/specifications/simple-repository-api/) возвращает HTML или JSON с SHA-256 и ограничениями `Requires-Python`, если они переданы при публикации. Имена проектов приводятся к нижнему регистру, последовательности точек, дефисов и подчёркиваний заменяются одним дефисом.

### Файлы Generic

#### Загрузка и скачивание

Для примера нужны `registries.generic: true`, файл `app.zip`, curl и пароли пользователей Sitta. curl запрашивает пароль при каждом вызове.

```bash
url=https://registry.example.org/generic/releases/app/1.0/app.zip
curl -f -u admin -T app.zip "$url"
curl -f -u reader -I "$url"
curl -f -u reader -o downloaded.zip "$url"
```

Путь после `/generic/` чувствителен к регистру. Папки создаются автоматически. Имена в URL кодируются в UTF-8 с процентным кодированием, например пробел — `%20`. Разделитель папок — `/`. Длина декодированного пути ограничена 4096 байтами. Пустые части пути, `.`, `..`, управляющие символы, обратная косая черта и закодированный разделитель `%2F` недопустимы.

| Метод | Роли | Результат |
|---|---|---|
| `PUT` | `writer`, `admin` | Загрузка целого файла. Новый путь — HTTP 201, повтор тех же данных — HTTP 204 |
| `HEAD` | Все пользователи | Размер файла, ETag и контрольная сумма |
| `GET` | Все пользователи | Содержимое файла или один диапазон байтов |
| `DELETE` | `admin` | Удаление одного файла по пути, HTTP 204. Пустые папки исчезают автоматически |

Заголовок `X-Checksum-Sha256` содержит SHA-256 в шестнадцатеричном виде без префикса, а `ETag` — `"sha256:<хеш>"`. При загрузке клиент может передать ожидаемую сумму в `X-Checksum-Sha256`. При несовпадении сервер возвращает HTTP 400 и сохраняет прежнюю версию. Файл становится доступен по пути только после приёма всех данных и фиксации записи в SQLite.

Для продолжения прерванного скачивания curl поддерживает `-C -`. Если содержимое по этому пути может измениться, запрос с `Range` и сохранённым `If-Range` получает HTTP 206 при совпадении ETag и полную новую версию с HTTP 200 при несовпадении. Загрузка на сервер после обрыва начинается заново.

```bash
curl -f -u reader -C - -o downloaded.zip "$url"
```

#### Замена и удаление

При попытке загрузить другие данные по существующему пути сервер возвращает HTTP 409. Параметр `?overwrite=true` разрешает замену файла. Путь к папке нельзя занять файлом. Удаление и замена затрагивают только выбранный путь. В примере первая команда заменяет файл содержимым `updated.zip`, вторая удаляет его из каталога.

```bash
curl -f -u admin -T updated.zip "$url?overwrite=true"
curl -f -u admin -X DELETE "$url"
```

## Управление реестром

Команды управления подключаются к работающему процессу через Unix-сокет `sitta.sock` в каталоге данных. Доступ есть у пользователя службы и root. Пароли Docker для этого не нужны. Сетевого API управления нет.

Команды возвращают JSON. В примерах используется установленная служба со стандартным каталогом. При запуске из исходников из корня проекта подходит `./target/release/sitta --storage-path "$PWD/data" status`. Если каталог определён в YAML, путь к этому файлу передаётся через `--config`. В контейнере команда управления выполняется внутри того же контейнера.

```bash
sudo sitta status
sudo sitta storage
sudo sitta repositories
sudo sitta tags team/my-app
sudo sitta gc status
sudo sitta gc history --limit 10
```

Команда `status` показывает версию, время работы, доступность записи и последнюю операцию. В выводе `storage` поля `total_bytes`, `available_bytes` и `used_bytes` относятся ко всей файловой системе. Поле `blob_bytes` учитывает каждый уникальный объект реестра один раз. В статистике отдельных репозиториев один общий слой входит в размер каждого репозитория.

Публикации, удаление и очистка обновляют счётчики в той же транзакции SQLite, что и данные реестра. Команды `repositories` и `tags` получают списки со службы по 100 строк и последовательно выводят полный список в формате JSON. Каждая страница отражает состояние на момент запроса.

При включённом Generic команда `sudo sitta files` выводит корневую папку, а `sudo sitta files releases/app` — её подкаталог. Путь задаётся без начального и конечного `/`. В выводе `storage` поля `generic_files` и `generic_bytes` учитывают каждый путь к файлу, в том числе при совпадении содержимого. Поле `blob_bytes` включает все уникальные объекты, в том числе данные отключённых реестров.

Команда `sudo sitta maven` показывает корень Maven, `sudo sitta maven snapshots/org/example` — выбранную папку. Репозитории появляются в списке после первой публикации. В `storage` поля `maven_files` и `maven_bytes` учитывают артефакты и метаданные по каждому пути. Вычисляемые контрольные суммы в список и счётчики файлов не входят.

Команды `sudo sitta npm` и `sudo sitta pypi` выводят содержимое соответствующего реестра. Аргумент команды задаёт папку, например `sudo sitta npm @team/demo/1.0.0` или `sudo sitta pypi sitta-demo/1.0.0`. Счётчики `npm_files`, `npm_bytes`, `pypi_files` и `pypi_bytes` учитывают пути и размеры архивов в каждом реестре.

Команда `health` проверяет, отвечает ли процесс. Команда `ready` дополнительно проверяет доступность SQLite и каталогов данных. При ошибке команда завершается с ненулевым кодом.

### Терминальный интерфейс

Команды `tui` и `setup` работают в терминале от 64 столбцов и 16 строк, в том числе через SSH. В примере используется установленная служба.

```bash
sudo sitta tui
sudo sitta setup
sudo sitta doctor
```

Команда `tui` открывает главное меню. Стрелки выбирают пункт, Enter открывает его, Esc возвращает на уровень выше, `q` в главном меню завершает сеанс. Данные реестра загружаются при входе в раздел и по клавише `r`. Действия с подтверждением выполняются по `y` или `д`, Esc отменяет выбор.

| Раздел | Возможности |
|---|---|
| Обзор и хранилище | Время работы, доступность записи, последняя операция, заполнение тома и объём уникальных объектов |
| Репозитории | Переход к тегам по Enter, страницы по ← и →, поиск по `/`, смена сортировки по `s` |
| Файлы Generic, Maven / Gradle, npm и PyPI | Enter открывает папку, Esc возвращает на уровень выше, ← и → переключают страницы. У выбранного файла видны размер и SHA-256 |
| Очистка | До 100 последних операций, расчёт без удаления по `d` и [очистка](#очистка-хранилища) по `g`. Выход из TUI не отменяет начатую операцию |
| Мастер настройки, пользователи, расписание GC и Telegram | Разные точки входа в один редактор YAML |
| Служба и журнал | Состояние, запуск, перезапуск, остановка, обновление и последние записи журнала |
| Диагностика | Отдельный результат для конфигурации, связи с сервером и готовности хранилища |

Меню показывает реестры, включённые на работающем сервере. Клавиша `r` обновляет список разделов. В разделах Generic, Maven, npm и PyPI поиск по `/` и Enter охватывает имена в текущей папке. Латинские буквы ASCII сравниваются без учёта регистра, для остальных символов регистр важен.

Клавиша Del открывает [предпросмотр удаления](#ручное-удаление) выбранного объекта. Для npm и PyPI выбирается папка пакета или версии, для Maven — папка артефакта, версии или файл конкретной сборки SNAPSHOT. Длинные пути листаются стрелками ← и →. Подтверждение — `y` или `д`, отмена — Enter или Esc. После удаления список обновляется.

Сервер выдаёт содержимое папок, репозитории и теги страницами по 100 строк. Стрелки ↑ и ↓ на границе страницы переходят к соседней. При возврате из тегов сохраняются страница и выбранный репозиторий. Enter применяет поиск по всему списку, Esc отменяет ввод. Поиск по подстроке учитывает название репозитория либо тег и digest без учёта регистра. При редком совпадении сервер может просмотреть весь список. По умолчанию строки упорядочены по имени. Клавиша `s` переключает репозитории на сортировку по убыванию объёма слоёв, а теги — по digest. После смены фильтра или сортировки открывается первая страница.

Разделы службы и журнала рассчитаны на установку через `install.sh` с системным конфигом без переопределения пути к хранилищу. Для управления службой нужны права root. При подтверждении обновления TUI закрывается и в терминале выполняется `sitta update`.

Команда `doctor` выполняет проверки `check`, `health` и `ready`. При ошибке любой из них код завершения ненулевой. По умолчанию используется `/etc/sitta/config.yaml`, если он существует. Параметр `--config` задаёт другой файл. Для подключения к сокету в другом каталоге подходят `--storage-path` и `SITTA_STORAGE_PATH`.

#### Мастер настройки

<details>
<summary>Настройка сервера, пользователей и Telegram, сохранение и откат YAML</summary>

Команда `setup` открывает мастер даже при остановленном сервере. По умолчанию файл настроек находится в `/etc/sitta/config.yaml`. При запуске из исходников с отдельным YAML путь задаётся явно. Для работы без прав root в мастере подходит доступный для записи каталог, например абсолютный путь к `./data`. Для просмотра содержимого через `tui` нужен процесс `serve` с тем же каталогом данных.

```bash
./target/release/sitta setup --config ./config.yaml
./target/release/sitta tui --config ./config.yaml
```

Для нового файла мастер предлагает локальный URL и случайные пароли для `admin` и `reader`. Стрелки ← и → переключают шаги, ↑ и ↓ выбирают поле. Enter открывает ввод и принимает значение, Esc отменяет ввод. Пробел переключает реестры, автоматическую очистку и Telegram. Поля допускают ссылки вида `${ENV}`. В разделе Telegram клавиша `t` запрашивает подтверждение пробного сообщения по настройкам черновика.

В списке пользователей `a` добавляет учётную запись, Enter открывает карточку, Del запрашивает подтверждение удаления. В карточке Enter на строке роли переключает её, `g` на строке пароля предлагает новый случайный пароль, F2 показывает значение из черновика до следующего нажатия. Клавиша `s` переносит изменения карточки в черновик. Пароли, токен и прокси скрыты в списках и при вводе. Пустой ввод в скрытом поле оставляет прежнее значение, Ctrl+U и Enter очищают поле.

На основных шагах `s` открывает проверку и список изменений. Мастер проверяет системный файл без переменных текущего терминала, как установщик. Для остальных файлов действует [обычный приоритет параметров](#настройки). Значения из окружения не записываются вместо ссылок. Смена `storage.path` не переносит данные. Установленная служба systemd получает доступ на запись в `/var/lib/sitta`, для другого каталога нужны соответствующие права и настройка службы.

Enter на шаге проверки запрашивает подтверждение сохранения. При изменении YAML мастер перезаписывает файл без комментариев и исходного форматирования. Предыдущий файл целиком остаётся рядом с расширением `.bak` и доступен только владельцу. Клавиша `b` на шаге проверки без несохранённых изменений позволяет восстановить эту копию, текущая версия занимает её место. Работающая служба применяет сохранённую или восстановленную конфигурацию после перезапуска.

</details>

### Ручное удаление

Команда `sitta delete` доступна локально для включённых реестров. Для работы нужен запущенный сервер. В примерах `--dry-run` показывает цель, число файлов и тегов и логический размер в байтах. Содержимое реестра при этом сохраняется. Пути совпадают с путями в каталоге Sitta, без начального и конечного `/` и без URL-кодирования.

```bash
sudo sitta delete tag team/my-app 1.0 --dry-run
sudo sitta delete repository team/my-app --dry-run
sudo sitta delete file releases/app/1.0/app.zip --dry-run
sudo sitta delete directory releases/app/1.0 --dry-run
sudo sitta delete maven releases/org/example/demo/1.0.0 --dry-run
sudo sitta delete maven snapshots/org/example/demo/1.0.0-SNAPSHOT/demo-1.0.0-20261229.123456-1.jar --dry-run
sudo sitta delete npm @team/demo 1.0.0 --dry-run
sudo sitta delete pypi sitta-demo 1.0.0 --dry-run
```

Без флагов команда запрашивает подтверждение в терминале. Ответ `д` или `y` подтверждает удаление, пустой ответ отменяет его. Если во время подтверждения изменились выбранные данные, сервер отклоняет запрос. Для скриптов есть `--yes` — удаление без вопроса по состоянию на момент запуска команды. Отдельный вызов с `--dry-run` не резервирует данные.

| Команда | Что удаляется |
|---|---|
| `tag` | Только выбранный тег. Манифест остаётся доступен по digest до очистки, срок защиты начинается заново |
| `repository` | Все теги, манифесты, связанные артефакты и привязки слоёв в этом репозитории. Доступ через него по digest прекращается сразу |
| `file`, `directory` | Один файл Generic или папка со всем содержимым. Пустые родительские папки исчезают автоматически |
| `maven` | Путь к артефакту выбирает все его версии в выбранном репозитории, путь к версии — одну версию. Путь к файлу с временной меткой в SNAPSHOT выбирает всю сборку с этим временем и номером, включая POM и классификаторы |
| `npm`, `pypi` | Указанная версия со всеми архивами. **Без версии удаляется весь пакет.** Теги npm, указывавшие на удалённые версии, снимаются без переназначения |

При удалении из Maven сервер обновляет затронутые `maven-metadata.xml` и их контрольные суммы. Подпись `.asc` изменённых метаданных удаляется. Неоднозначный путь или ошибка чтения метаданных прерывают операцию. Для разбора XML действует предел 16 МиБ и 500 000 узлов. Один запрос удаления фиксируется одной транзакцией SQLite. Публикация Maven может занимать несколько отдельных PUT, поэтому одновременное удаление и повторная публикация одного артефакта могут оставить неполную сборку.

При удалении меняются ссылки в каталоге. Восстановление по команде отмены не предусмотрено. Физические файлы остаются до [очистки хранилища](#очистка-хранилища). Для файлов размер в отчёте учитывает каждый выбранный путь, для OCI — уникальные слои и конфигурации образов. Фактический объём доступного для очистки места показывает `sudo sitta gc --dry-run` после удаления. Общие файлы сохраняются, пока есть хотя бы одна ссылка.

### Очистка хранилища

Команда `sudo sitta gc --dry-run` показывает, сколько манифестов, объектов и незавершённых загрузок можно удалить. Поле `report.bytes` содержит суммарный размер файлов без учёта SQLite. Проверка не прерывает публикацию и скачивание.

**Команда `sudo sitta gc` удаляет неиспользуемые данные.** Перед каждой очисткой сервер заново определяет список объектов. Он сохраняет образы с тегами, их платформы, связанные артефакты и все файлы Generic, Maven, npm и PyPI независимо от настроек реестров. После удаления или замены файла освободить место можно при очередной очистке, если на содержимое больше нет ссылок и истёк срок защиты. Если нарушена целостность графа зависимостей или отсутствует файл слоя, удаление не начинается.

В Maven, npm и PyPI удаление версий по HTTP отключено. Удаление тега npm сохраняет архив. Каждая сборка SNAPSHOT с отдельной временной меткой остаётся доступной по своему пути до ручного удаления. Очистка не ограничивает число таких сборок.

Sitta не получает список образов из Kubernetes. Для сборок, которые нужны по digest или для отката, важно сохранить отдельные теги. Теги не истекают автоматически. После переноса или удаления тега прежний манифест защищён ещё 24 часа по умолчанию. Срок также распространяется на новые объекты и незавершённые загрузки. Значение `0s` отключает этот запас времени.

Во время очистки скачивание остаётся доступным. Новые запросы записи получают HTTP 503. Если текущие запросы записи не завершились за минуту, Sitta отменяет очистку до удаления данных. Одновременно выполняется только одна проверка или очистка. Закрытие терминала не отменяет начатую операцию. После аварийного перезапуска прерванная операция получает статус `failed`. Файлы, оставшиеся после фиксации изменений в SQLite, учитываются при следующем обходе.

По умолчанию автоматическая очистка выключена. В этом примере раздел `gc` основного файла YAML включает запуск по воскресеньям в 04:00 по Москве.

```yaml
gc:
  enabled: true
  schedule: "0 4 * * 0"
  timezone: Europe/Moscow
  grace_period: 24h
```

### Telegram

Бот работает внутри процесса Sitta и по умолчанию выключен. Для одного экземпляра реестра нужен отдельный токен. Команды и кнопки доступны только в личном чате с указанным администратором. Входящий порт и webhook не нужны.

В следующем примере раздел `telegram` использует токен и числовой идентификатор администратора из окружения.

```yaml
telegram:
  enabled: true
  token: ${TELEGRAM_BOT_TOKEN}
  admin_id: ${TELEGRAM_ADMIN_ID}
  name: Домашний реестр
```

Все поля и соответствующие переменные окружения перечислены в [справочнике](#настройки).

При заданном прокси DNS-запросы к Telegram также проходят через SOCKS5. При сбое прокси бот повторяет попытку через него. Недоступность Telegram не прерывает работу реестра.

Команда `/start` открывает меню. Команды `/status`, `/storage` и `/lastgc` показывают состояние реестра, заполнение диска и последнюю операцию. Для `/dryrun` и `/gc` нужно одноразовое подтверждение в течение двух минут.

Раз в минуту бот проверяет заполнение тома и результат последней операции. Уведомления приходят при достижении 80, 90 и 95 процентов, после трёх ошибок проверки подряд и при восстановлении. Если за минуту завершилось несколько операций, в уведомление попадает последняя. Полная история доступна через CLI. Когда процесс Sitta остановлен, вместе с ним останавливается и бот.

### Диагностика

| Симптом | Что проверить |
|---|---|
| Нет подключения к `sitta.sock` | Запущена ли служба, совпадает ли `storage.path`, есть ли доступ от имени root или пользователя службы |
| Локальная диагностика проходит, удалённый клиент не входит | DNS, доверие к сертификату, доступ к `/auth` и [адрес в ответе на запрос `/v2/`](#проверка-доступа) |
| HTTP 403 при публикации | Роль учётной записи, в том числе повторный вход после проверки с `reader` |
| HTTP 409 при повторной публикации | Существующая версия npm, имя файла PyPI, изменение релиза Maven или занятый путь Generic |
| HTTP 429 при входе | Очередь проверки паролей, частоту получения токенов и повторяющиеся ошибки входа |
| HTTP 503 при записи | Поля `writes_enabled` и `gc` в `sitta status`, текущая операция в `sitta gc status` |
| HTTP 507 | Свободное место на томе с файлами, SQLite и временными загрузками |

Для systemd журнал доступен через `sudo journalctl -u sitta.service -n 100`, для OpenRC — в `/var/log/sitta.log`. В примере Docker Run журнал показывает `docker logs --tail 100 sitta`.

### Резервное копирование и восстановление

Единая копия включает каталог данных целиком и конфигурацию. При настройке через окружение отдельно сохраняются источники переменных и секретов. Для согласованной копии на время копирования процесс Sitta остановлен. Файлы `sitta.db`, журнал SQLite, `blobs/` и `uploads/` относятся к одному состоянию реестра.

В примере для systemd используются стандартные пути. Архив содержит пароли. Каталог `/backup` доступен только root, находится на отдельном томе и имеет достаточно места. Имя архива уникально. После успешного копирования служба запускается снова.

```bash
sudo systemctl stop sitta &&
sudo sh -c 'umask 077; tar -C / -czf "/backup/sitta-$(date +%Y%m%d-%H%M%S).tar.gz" etc/sitta/config.yaml var/lib/sitta' &&
sudo systemctl start sitta
```

При ошибке создания архива служба остаётся остановленной. Для OpenRC используются `sudo rc-service sitta stop` и `sudo rc-service sitta start`. Для Docker и Kubernetes копируются данные остановленного тома и отдельно настройки контейнера или Pod.

Для восстановления нужна совместимая версия Sitta. При остановленном сервере архив распаковывается в пустой каталог. Сохранённые данные и YAML возвращаются на их места без смешивания с новой базой. Каталог данных принадлежит пользователю службы, у файла настроек владельцы `root:sitta` и права `0640`. После запуска результат проверяется через `sudo sitta doctor`, списки тегов и скачивание контрольного образа или пакета. Для отката после миграции нужна копия, сделанная до обновления.

### Обновление Sitta

Для службы, установленной через `install.sh`, команда `sudo sitta update` загружает последний выпуск. Перед обновлением нужна [резервная копия](#резервное-копирование-и-восстановление). Обновление перезапускает работающую службу. Остановленная служба остаётся остановленной. При ошибке запуска установщик возвращает прежний бинарник. Изменения в данных после запуска новой версии требуют отдельного восстановления.

Для обновления в контейнере нужен новый образ с тегом `latest` и повторное создание контейнера с прежним томом и настройками. В Compose для этого подходят `docker compose pull sitta` и `docker compose up -d --wait`. При первом запуске сервер автоматически применяет [миграции SQLite](#миграции) независимо от включённых протоколов.

Команда `sudo sitta uninstall` удаляет управляемую службу и установленный бинарник. Данные, настройки и системная учётная запись сохраняются.

### Переход с Distribution

У Distribution и Sitta разные форматы хранения. Для Sitta нужен отдельный каталог. Образы переносятся через Registry API. Прямой импорт с тома Distribution не поддерживается.

## Как устроена Sitta

### Файлы и дедупликация

Sitta хранит содержимое слоёв OCI, пакетов и файлов Generic на диске. Манифесты, теги, пути и связи между объектами находятся в SQLite. Для каталога данных нужна локальная файловая система с блокировками и атомарным переименованием. Один каталог обслуживает **один процесс** Sitta.

SHA-256 определяет путь физического файла. Например, объект `sha256:abcdef…` лежит в `blobs/sha256/ab/` под полным шестнадцатеричным именем. При скачивании сервер находит digest по имени и проверяет доступ через выбранный реестр. Обходить каталог слоёв для каждого pull не требуется.

Одинаковые байты архива Maven и файла Generic занимают место один раз. Удаление одного пути сохраняет другой. Два файла с именем `demo.jar` и разным содержимым получают разные digest. Правила замены по одному и тому же пути зависят от протокола.

Контрольные суммы вычисляются во время записи. Даже при повторной передаче тех же байтов сервер принимает данные во временный файл и проверяет содержимое. Отдельной проверки содержимого на диске после записи нет. В [результатах замеров](docs/benchmarks.md) приведены задержки записи и загрузка CPU до и после перехода на потоковый расчёт.

### SQLite и параллельные запросы

Sitta использует SQLite в режиме WAL. Четыре соединения обслуживают чтение, отдельное соединение — запись. Пока транзакция записи открыта, читатели видят последние зафиксированные данные. Индексы и счётчики позволяют выводить каталоги и статистику без обхода файлов на диске. GC использует собственное соединение.

### Образы и артефакты OCI

Sitta поддерживает манифесты и индексы OCI, манифесты Docker Schema 2 и списки манифестов для нескольких платформ. Максимальный размер манифеста — 8 МиБ. Сервер вычисляет SHA-256 слоя во время записи и перед публикацией сверяет результат с digest клиента.

При загрузке по частям Sitta хранит в памяти состояние SHA-256 для 1024 последних незавершённых загрузок. После перезапуска, вытеснения записи из кеша или изменения временного файла между запросами сервер один раз читает уже записанные данные при завершающем PUT. Клиент продолжает загрузку с сохранённой позиции.

Sitta связывает подписи, списки компонентов и другие артефакты OCI с образом по digest из поля `subject`. Если тег переходит к новой сборке, артефакты остаются связаны с исходным образом. Криптографическую подпись проверяет клиент.

Запрос `GET /v2/<имя>/referrers/<digest>` возвращает индекс связанных артефактов в том же репозитории. Параметр `artifactType` ограничивает выборку по типу. Если у ответа несколько страниц, заголовок `Link` содержит адрес следующей страницы. Артефакт можно опубликовать раньше основного манифеста.

### Авторизация

При входе OCI клиент получает адрес `/auth` и запрашивает Bearer-токен со списком разрешённых операций. Токен действует 15 минут. Ключ подписи создаётся при каждом запуске, поэтому после перезапуска клиенту нужен новый токен.

Реестры пакетов и Generic используют HTTP Basic. Для Basic и выдачи токенов OCI действует общий кеш успешных проверок. В памяти хранится по одной метке HMAC-SHA256 на пользователя со случайным ключом процесса. Пароли в кеш не записываются. Запись действует пять минут без продления и сбрасывается при перезапуске. Права проверяются при каждом запросе.

При промахе кеша сервер одновременно проверяет до четырёх паролей через Argon2. Для каждой проверки нужно 19 МиБ рабочей памяти. До 100 запросов могут ждать начала проверки до пяти секунд. Если очередь заполнена или время ожидания истекло, сервер возвращает HTTP 429. Запросы с готовым Bearer-токеном не занимают очередь.

### Как GC выбирает данные

Сначала GC проверяет связи в SQLite, наличие и размеры файлов и контрольные суммы манифестов. При нарушении целостности удаление не начинается. От тегов и манифестов, у которых ещё действует срок защиты, GC переходит к платформам, связанным артефактам и слоям. Для содержимого пакетов и Generic учитываются ссылки из всех реестров, включая выключенные.

Затем GC фиксирует изменения в SQLite и удаляет оставшиеся без ссылок файлы с учётом срока защиты. Временные файлы старых незавершённых загрузок тоже попадают под очистку. Занятые файлы пропускаются. После сбоя между фиксацией изменений и удалением файлов следующий обход подбирает остатки.

### Миграции

При запуске Sitta проверяет версию схемы SQLite и применяет недостающие [миграции](migrations) по порядку. Существующие образы и пакеты остаются на диске по прежним путям. При создании индексов и счётчиков сервер обходит каталог метаданных. На большом реестре этот этап занимает время и требует свободного места для индексов и временных файлов SQLite.

Для возврата к версии с более старой схемой нужна [резервная копия до обновления](#резервное-копирование-и-восстановление).

## Сравнение с другими реестрами

Sitta подходит для домашнего сервера или небольшой команды, которой нужен один адрес для собственных образов, пакетов и файлов. Все протоколы используют общий диск, а роли пользователей действуют сразу во всех включённых реестрах. Если проектам нужны разные права на публикацию, одного разделения по именам в Sitta недостаточно.

В таблице приведены примеры для самостоятельного размещения. В колонке «Прокси» указано, как реестр загружает и кеширует внешние зависимости по запросу клиента.

| Реестр | Примеры форматов | Запуск и управление | Прокси |
|---|---|---|---|
| Sitta | OCI, Maven, npm, PyPI, Generic | Бинарник или контейнер, SQLite, CLI и TUI | Нет |
| [Distribution](https://distribution.github.io/distribution/about/deploying/) | Образы Docker и OCI | Контейнер, файловое или объектное хранилище, YAML и HTTP API | [Режим зеркала](https://distribution.github.io/distribution/about/configuration/#proxy) без публикации |
| [Harbor](https://goharbor.io/docs/main/install-config/) | Образы и артефакты OCI, включая Helm | Docker Compose или Helm, веб-интерфейс с [ролями в проектах](https://goharbor.io/docs/main/working-with-projects/create-projects/) | Отдельный [проект с кешем](https://goharbor.io/docs/main/administration/configure-proxy-cache/) |
| [Nexus Repository](https://help.sonatype.com/en/formats.html) | Docker, Maven, npm, PyPI, APT, NuGet | [Контейнер](https://help.sonatype.com/en/cloud-deployments.html) или Java-приложение, веб-интерфейс, [встроенная H2 или PostgreSQL](https://help.sonatype.com/en/database-options.html) | [Прокси и группы репозиториев](https://help.sonatype.com/en/repository-types.html) |
| [Artifactory](https://docs.jfrog.com/artifactory/docs/supported-package-types) | Docker, Maven, npm, PyPI, NuGet, Generic | [Docker Compose и внешняя БД](https://docs.jfrog.com/installation/docs/docker), веб-интерфейс и CLI | [Удалённые и виртуальные репозитории](https://docs.jfrog.com/artifactory/docs/set-up-package-management-in-artifactory) |

**Отказоустойчивость.** Один каталог Sitta обслуживает один процесс. В Kubernetes при обновлении прежний Pod останавливается до запуска нового. Несколько экземпляров [Distribution](https://distribution.github.io/distribution/about/deploying/#load-balancing-considerations) за балансировщиком используют общее хранилище и одинаковый HTTP-секрет. Для [Harbor в режиме высокой доступности](https://goharbor.io/docs/main/install-config/harbor-ha-helm/) нужны отказоустойчивые PostgreSQL, Redis и хранилище артефактов.

В [Nexus Repository](https://help.sonatype.com/en/nexus-repository-tiers-and-feature-availability.html) кластер доступен начиная с Pro и требует [внешней базы PostgreSQL](https://help.sonatype.com/en/sonatype-nexus-repository-system-requirements.html). Для [кластера Artifactory](https://docs.jfrog.com/installation/docs/high-availability) нужны внешняя БД и лицензия Enterprise X или Enterprise+.

## Настройки

Порядок приоритета — параметры командной строки, переменные окружения, YAML, значения по умолчанию. При запуске `serve` и `check` путь к файлу задаётся явно через `--config`. Установленная служба запускается с `--config /etc/sitta/config.yaml`. Относительные пути к данным отсчитываются от рабочего каталога процесса. Неизвестные поля YAML приводят к ошибке проверки.

### Переменные окружения

| Поле YAML | Переменная | По умолчанию и ограничения |
|---|---|---|
| `server.listen` | `SITTA_LISTEN` | `127.0.0.1:5000`, в образе задано `0.0.0.0:5000`. Аргумент `--listen` |
| `server.public_url` | `SITTA_PUBLIC_URL` | Обязательный адрес без пути, аргумент `--public-url`. Установщик задаёт `http://127.0.0.1:5000` |
| `storage.path` | `SITTA_STORAGE_PATH` | `/var/lib/sitta`, аргумент `--storage-path` |
| `registries.oci` | `SITTA_REGISTRIES_OCI` | `true` |
| `registries.generic` | `SITTA_REGISTRIES_GENERIC` | `false` |
| `registries.maven` | `SITTA_REGISTRIES_MAVEN` | `false` |
| `registries.npm` | `SITTA_REGISTRIES_NPM` | `false` |
| `registries.pypi` | `SITTA_REGISTRIES_PYPI` | `false` |
| `auth.users[].password` для `admin` | `SITTA_ADMIN_PASSWORD` | Пароль стандартной учётной записи администратора |
| `auth.users[].password` для `reader` | `SITTA_READER_PASSWORD` | Пароль стандартной учётной записи читателя |
| `gc.enabled` | `SITTA_GC_ENABLED` | `false`, [запуск по расписанию](#очистка-хранилища) |
| `gc.schedule` | `SITTA_GC_SCHEDULE` | `0 4 * * 0`, cron из пяти полей |
| `gc.timezone` | `SITTA_GC_TIMEZONE` | `UTC` |
| `gc.grace_period` | `SITTA_GC_GRACE_PERIOD` | `24h`, длительность с точностью до целых секунд. `0s` отключает защитный период |
| `telegram.enabled` | `SITTA_TELEGRAM_ENABLED` | `false` |
| `telegram.token` | `SITTA_TELEGRAM_TOKEN` | Обязателен для включённого бота |
| `telegram.admin_id` | `SITTA_TELEGRAM_ADMIN_ID` | Положительный числовой ID администратора, обязателен для включённого бота |
| `telegram.name` | `SITTA_TELEGRAM_NAME` | Имя хоста из `server.public_url` |
| `telegram.proxy` | `SITTA_TELEGRAM_PROXY` | Без прокси. Поддерживается `socks5://[user:password@]host:port` |

### Пользователи и права доступа

По умолчанию Sitta ожидает две учётные записи, `admin` и `reader`. При запуске без YAML нужны обе переменные с паролями. Раздел `auth.users` заменяет весь список. Имена и пароли должны быть уникальными. Имена не могут содержать двоеточие, пробельные и управляющие символы. Пустые пароли и значения с префиксом `REPLACE_` не принимаются.

| Роль | Возможности во всех включённых реестрах |
|---|---|
| `reader` | Чтение образов, пакетов и файлов |
| `writer` | Чтение, публикация, замена тегов OCI и управление тегами npm, замена файлов Generic |
| `admin` | Все права `writer` и удаление файлов Generic через HTTP |

Анонимный доступ отключён. Роль `admin` не открывает сетевой доступ к [локальным командам управления](#управление-реестром). При наличии записей с именами `admin` и `reader` переменные `SITTA_ADMIN_PASSWORD` и `SITTA_READER_PASSWORD` имеют приоритет над паролями из YAML. При этом роли должны совпадать с именами этих стандартных записей.

### Пример конфигурации

**Пример для ручного запуска** включает все пять реестров. Обратный прокси на той же машине принимает HTTPS на `registry.example.org`. Строки вида `${ENV}` раскрываются после разбора YAML. Значения должны быть доступны процессу Sitta. Установщик проверяет конфигурацию при установке и обновлении в очищенном окружении. Для службы из `install.sh` подходит мастер с сохранением значений в защищённом `/etc/sitta/config.yaml`.

```yaml
server:
  listen: 127.0.0.1:5000
  public_url: https://registry.example.org
storage:
  path: /var/lib/sitta
registries:
  oci: true
  generic: true
  maven: true
  npm: true
  pypi: true
auth:
  users:
    - {name: admin, role: admin, password: "${SITTA_ADMIN_PASSWORD}"}
    - {name: build, role: writer, password: "${BUILD_PASSWORD}"}
    - {name: reader, role: reader, password: "${SITTA_READER_PASSWORD}"}
gc:
  enabled: false
  schedule: "0 4 * * 0"
  timezone: UTC
  grace_period: 24h
telegram:
  enabled: false
  token: "${TELEGRAM_BOT_TOKEN}"
  admin_id: "${TELEGRAM_ADMIN_ID}"
  name: Домашний реестр
```

Для ручного запуска нужны бинарник `sitta` в `PATH`, права на каталог данных и три разных пароля в `SITTA_ADMIN_PASSWORD`, `BUILD_PASSWORD` и `SITTA_READER_PASSWORD`. Переменные Telegram нужны только при включённом боте. Значения `SITTA_PUBLIC_URL` и `SITTA_STORAGE_PATH` из примеров локального запуска переопределяют YAML.

```bash
sitta check --config config.yaml
sitta serve --config config.yaml
```

## Разработка

[Сборка, тесты и выпуск](docs/development.md) · [Нагрузочные тесты](docs/benchmarks.md) · [История изменений](CHANGELOG.md) · [Проверка подписей](SECURITY.md)
