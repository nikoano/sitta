#!/bin/sh
set -eu
set -f
PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
umask 077

repo=https://github.com/nikoano/sitta
bin=/usr/local/bin/sitta
etc=/etc/sitta
config=$etc/config.yaml
data=/var/lib/sitta
marker=$etc/.release
lock=/run/sitta-install.lock

fail() {
	echo "sitta: $*" >&2
	exit 1
}

control() {
	if [ "$init" = systemd ]; then
		systemctl "$1" sitta.service
	else
		case "$1" in
			enable) rc-update add sitta default ;;
			disable) if [ -L /etc/runlevels/default/sitta ]; then rc-update del sitta default; fi ;;
			*) rc-service sitta "$1" ;;
		esac
	fi
}

active() {
	if [ "$init" = systemd ]; then
		systemctl is-active --quiet sitta.service
	else
		rc-service sitta status >/dev/null 2>&1
	fi
}

as_sitta() {
	if command -v runuser >/dev/null; then
		env -i PATH="$PATH" runuser -u sitta -- "$@"
	else
		env -i PATH="$PATH" su -s /bin/sh -c 'exec "$@"' -- sitta sh "$@"
	fi
}

start() {
	control start || return 1
	attempt=0
	while [ "$attempt" -lt 30 ]; do
		if as_sitta "$bin" ready --config "$config" >/dev/null 2>&1 && active; then return 0; fi
		attempt=$((attempt + 1))
		sleep 1
	done
	return 1
}

write_unit() {
	if [ "$init" = systemd ]; then
		cat > "$tmp/unit" <<EOF
# Managed by Sitta
[Unit]
Description=Sitta
After=network.target

[Service]
User=sitta
Group=sitta
WorkingDirectory=$data
ExecStart=$bin serve --config $config
Restart=on-failure
RestartSec=5s
UMask=0077
NoNewPrivileges=yes
PrivateTmp=yes
ProtectSystem=strict
ReadWritePaths=$data

[Install]
WantedBy=multi-user.target
EOF
		chmod 644 "$tmp/unit"
	else
		cat > "$tmp/unit" <<EOF
#!/sbin/openrc-run
# Managed by Sitta
supervisor=supervise-daemon
command=$bin
command_args="serve --config $config"
command_user=sitta:sitta
directory=$data
respawn_delay=5
no_new_privs=yes
umask=0077
output_log=/var/log/sitta.log
error_log=/var/log/sitta.log

start_pre() {
	checkpath -f -m 0600 -o sitta:sitta /var/log/sitta.log
}

depend() {
	need net
}
EOF
		chmod 755 "$tmp/unit"
	fi
	mv "$tmp/unit" "$unit"
	if [ "$init" = systemd ]; then systemctl daemon-reload; fi
}

download() {
	curl -qfsSL --proto '=https' --proto-redir '=https' --retry 3 "$@"
}

fetch() {
	verify_signatures=no
	if command -v cosign >/dev/null; then verify_signatures=yes; fi
	case "$(uname -m)" in
		x86_64|amd64) asset=sitta-linux-amd64 ;;
		aarch64|arm64) asset=sitta-linux-arm64 ;;
		*) fail 'Поддерживаются Linux amd64 и arm64' ;;
	esac
	if [ -z "$tag" ]; then
		url=$(download -o /dev/null --write-out '%{url_effective}' "$repo/releases/latest")
		tag=${url#"$repo/releases/tag/"}
		[ "$url" = "$repo/releases/tag/$tag" ] || fail 'Неожиданный адрес последнего выпуска'
	fi
	case "$tag" in *[!v0-9.]*) fail 'Недопустимый тег' ;; esac
	printf '%s\n' "$tag" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+$' || fail 'Нужен тег vX.Y.Z'
	if [ -f "$marker" ]; then
		newest=$(printf '%s\n' "$old_tag" "$tag" | LC_ALL=C sort -V | tail -n 1)
		[ "$newest" = "$tag" ] || fail 'Понижение версии может нарушить совместимость хранилища'
	fi
	for file in SHA256SUMS "$asset"; do
		base=$repo/releases/download/$tag/$file
		download -o "$tmp/$file" "$base"
		if [ "$verify_signatures" = yes ]; then
			download -o "$tmp/$file.sigstore.json" "$base.sigstore.json"
			cosign verify-blob --bundle "$tmp/$file.sigstore.json" \
				--certificate-identity "$repo/.github/workflows/build.yml@refs/tags/$tag" \
				--certificate-oidc-issuer https://token.actions.githubusercontent.com \
				"$tmp/$file" || fail "Не удалось проверить подпись $file"
		fi
	done
	sum=$(awk -v file="$asset" '$2 == file { print $1 }' "$tmp/SHA256SUMS")
	actual=$(sha256sum "$tmp/$asset")
	[ "${#sum}" = 64 ] && [ "${actual%% *}" = "$sum" ] || fail "Не совпадает SHA-256 для $asset"
	if [ "$verify_signatures" = no ]; then
		echo 'Предупреждение. Cosign не найден. Проверена только контрольная сумма SHA-256. Подпись издателя не проверена.' >&2
	fi
	mv "$tmp/$asset" "$tmp/new"
	chmod 755 "$tmp/new"
}

password() {
	value=$(od -An -v -N32 -tx1 /dev/urandom | tr -d ' \n')
	[ "${#value}" = 64 ] || fail 'Не удалось создать пароль'
	printf '%s\n' "$value"
}

prepare() {
	if [ ! -f "$etc/.owner" ]; then
		[ ! -e "$data" ] || fail "Каталог $data уже существует и не управляется Sitta"
		if id -u sitta >/dev/null 2>&1; then fail 'Пользователь sitta уже существует'; fi
	else
		check_owner
	fi
	if [ -n "$setup" ]; then
		env -i PATH="$PATH" TERM="${TERM:-}" "$setup" setup --config "$config"
	fi
	if [ ! -f "$etc/.owner" ]; then
		mkdir -p "$etc"
		if command -v useradd >/dev/null; then
			useradd -r -M -U -d "$data" -s /sbin/nologin sitta
		else
			addgroup -S sitta
			adduser -S -D -H -h "$data" -s /sbin/nologin -G sitta sitta
		fi
		id -u sitta > "$etc/.owner"
	fi
	check_owner
	chown root:sitta "$etc"
	chmod 750 "$etc"
	mkdir -p "$data"
	chown sitta:sitta "$data"
	chmod 700 "$data"
	if [ ! -e "$config" ]; then
		admin=$(password)
		reader=$(password)
		cat > "$tmp/config" <<EOF
server:
  public_url: http://127.0.0.1:5000
auth:
  users:
    - {name: admin, role: admin, password: "$admin"}
    - {name: reader, role: reader, password: "$reader"}
EOF
		mv "$tmp/config" "$config"
	fi
	chown root:sitta "$config"
	chmod 640 "$config"
}

check_owner() {
	uid=$(id -u sitta)
	[ "$uid" != 0 ] && [ "$uid" = "$(cat "$etc/.owner")" ] || fail 'Неверная системная учётная запись sitta'
}

cleanup() {
	result=$?
	trap - EXIT
	trap '' HUP INT TERM
	set +e
	if [ "$rollback" = install ]; then
		if [ -f "$unit" ]; then
			control stop
			control disable
			rm -f "$unit"
			if [ "$init" = systemd ]; then systemctl daemon-reload; fi
		fi
		rm -f "$bin"
	elif [ "$rollback" = update ]; then
		echo 'Возврат предыдущего бинарника Sitta' >&2
		if [ "$running" = yes ]; then control stop; fi
		if [ ! -e "$tmp/new" ] && ! mv -f "$tmp/prev" "$bin"; then
			echo "Резервная копия осталась в $tmp/prev" >&2
			tmp=
		fi
		if [ "$running" = yes ]; then start || echo 'Прежняя версия не запустилась, требуется проверка данных' >&2; fi
	fi
	if [ -n "$tmp" ]; then rm -rf "$tmp"; fi
	if [ -n "$record" ]; then rm -f "$record"; fi
	rmdir "$lock"
	exit "$result"
}

main() {
	action=${1:-install}
	if [ "$#" -gt 0 ]; then shift; fi
	tag=
	setup=
	if [ "$action" = install ] && [ "${1:-}" = --setup ]; then
		setup=${2:?Нужен путь к мастеру}
		[ "$setup" = "/proc/$PPID/exe" ] || fail 'Мастер доступен через sitta install -i'
		shift 2
	fi
	case "$action" in
		install|update)
			if [ "$#" -eq 2 ] && [ "$1" = --version ]; then tag=${2:?Нужен тег vX.Y.Z}; shift 2; fi ;;
		uninstall) ;;
		*) fail 'Доступные команды — install, update, uninstall' ;;
	esac
	[ "$#" -eq 0 ] || fail 'Недопустимые аргументы'
	[ "$(uname -s)" = Linux ] && [ "$(id -u)" = 0 ] || fail 'Нужны Linux и права root'
	if [ -d /run/systemd/system ]; then
		init=systemd
		unit=/etc/systemd/system/sitta.service
	elif command -v rc-service >/dev/null; then
		init=openrc
		unit=/etc/init.d/sitta
	else
		fail 'Нужен systemd или OpenRC'
	fi

	tmp=
	record=
	rollback=
	running=no
	mkdir "$lock" || fail 'Установщик уже запущен или /run недоступен'
	trap cleanup EXIT
	trap 'exit 1' HUP INT TERM
	for path in "$etc" "$data" "$config" "$etc/.owner" "$marker" "$bin" "$unit"; do
		[ ! -L "$path" ] || fail "$path — символическая ссылка"
	done
	for path in "$config" "$etc/.owner" "$marker" "$bin" "$unit"; do
		[ ! -e "$path" ] || [ -f "$path" ] || fail "$path не является обычным файлом"
	done
	if [ -e "$etc" ]; then
		mode=$(stat -c %a "$etc")
		if [ ! -d "$etc" ] || [ "$(stat -c %u "$etc")" != 0 ] || [ $((0$mode & 022)) != 0 ]; then
			fail "Нужен защищённый каталог $etc владельца root"
		fi
	fi
	if [ -f "$marker" ]; then
		read -r old_tag old_sum unit_sum < "$marker"
	fi
	if [ "$action" = install ]; then
		[ ! -e "$bin" ] && [ ! -e "$unit" ] || fail 'Бинарник или служба sitta уже существуют'
	else
		check_owner
		if [ ! -x "$bin" ] || [ ! -f "$marker" ] || [ ! -f "$unit" ]; then
			fail 'Нет управляемой установки Sitta'
		fi
		actual=$(sha256sum "$bin")
		[ "${actual%% *}" = "$old_sum" ] || fail "$bin изменён вне установщика"
		actual=$(sha256sum "$unit")
		[ "${actual%% *}" = "$unit_sum" ] || fail "$unit изменён вне установщика"
		if active; then
			running=yes
		else
			case "$init:$?" in
				systemd:3|openrc:3|openrc:16|openrc:32) ;;
				*) fail 'Не удалось определить состояние службы' ;;
			esac
		fi
	fi
	if [ "$action" = uninstall ]; then
		if [ "$running" = yes ]; then control stop; fi
		control disable
		rm "$unit" "$bin"
		if [ "$init" = systemd ]; then systemctl daemon-reload; fi
		echo "Сохранены $etc, $data и системный пользователь sitta"
		return
	fi

	(umask 022; mkdir -p /usr/local/bin)
	tmp=$(mktemp -d /usr/local/bin/.sitta.XXXXXX)
	fetch
	if [ "$action" = install ]; then prepare; fi
	chown root:sitta "$tmp"
	chmod 710 "$tmp"
	cd "$data"
	[ "$(as_sitta "$tmp/new" --version)" = "sitta ${tag#v}" ] || fail 'Бинарник не соответствует тегу'
	as_sitta "$tmp/new" check --config "$config"
	record=$(mktemp "$etc/.release.XXXXXX")
	if [ "$action" = install ]; then
		rollback=install
		mv "$tmp/new" "$bin"
		write_unit
		control enable
		start || fail 'Служба не запустилась'
	else
		ln "$bin" "$tmp/prev"
		rollback=update
		if [ "$running" = yes ]; then control stop; fi
		mv -f "$tmp/new" "$bin"
		if [ "$running" = yes ]; then start || fail 'Служба не запустилась после обновления'; fi
	fi
	actual=$(sha256sum "$unit")
	printf '%s %s %s\n' "$tag" "$sum" "${actual%% *}" > "$record"
	mv -f "$record" "$marker"
	rollback=
	echo "Sitta $tag, настройки и пароли в $config"
}

main "$@"
