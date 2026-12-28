#!/usr/bin/env python3
"""Изолированная проверка install.sh с BusyBox в chroot без сети, реальных служб и пользователей."""

import argparse
import os
import pty
import select
import shutil
import subprocess
import tempfile
import termios
import time
from pathlib import Path


STUB = r'''#!/bin/sh
set -eu
name=${0##*/}
case "$name" in
	curl)
		[ "$1 $2 $3 $4 $5 $6 $7 $8" = "-qfsSL --proto =https --proto-redir =https --retry 3 -o" ]
		repo=https://github.com/nikoano/sitta/releases
		if [ "$9" = /dev/null ]; then
			[ "${12}" = "$repo/latest" ]
			echo "$repo/tag/$(cat /tag)"
			exit 0
		fi
		url=${10}
		[ "$url" = "$repo/download/$(cat /tag)/${url##*/}" ]
		case "$url" in
			*.sigstore.json)
				bundle=${url##*/}
				echo "$bundle" >> /bundles
				[ ! -f "/missing-${bundle%.sigstore.json}" ] || exit 22
				echo "$bundle" > "$9" ;;
			*/SHA256SUMS)
				check=$(sha256sum /artifact)
				echo "${check%% *}  sitta-linux-amd64" > "$9"
				echo "${check%% *}  sitta-linux-arm64" >> "$9" ;;
			*/sitta-linux-*)
				cp /artifact "$9"
				if [ -f /corrupt ]; then echo bad >> "$9"; fi ;;
			*) exit 12 ;;
		esac ;;
	cosign)
		[ "$1 $2" = 'verify-blob --bundle' ]
		[ "$(cat "$3")" = "${8##*/}.sigstore.json" ]
		[ "$4" = --certificate-identity ]
		[ "$5" = "https://github.com/nikoano/sitta/.github/workflows/build.yml@refs/tags/$(cat /tag)" ]
		[ "$6 $7" = '--certificate-oidc-issuer https://token.actions.githubusercontent.com' ]
		[ ! -f "/bad-signature-${8##*/}" ] ;;
	od)
		busybox od "$@"
		if [ -e /random2 ]; then mv /random2 /dev/urandom; fi ;;
	useradd|adduser)
		echo 'sitta:x:381:381::/var/lib/sitta:/bin/false' >> /etc/passwd
		echo 'sitta:x:381:' >> /etc/group ;;
	runuser)
		[ "$1 $2 $3" = "-u sitta --" ]
		shift 3
		exec su -s /bin/sh -c 'exec "$@"' -- sitta sh "$@" ;;
	addgroup|sleep) ;;
	rc-update)
		case "$1" in
			add) ln -s /etc/init.d/sitta /etc/runlevels/default/sitta ;;
			del) rm /etc/runlevels/default/sitta ;;
		esac ;;
	rc-service|systemctl)
		if [ "$name" = systemctl ]; then op=$1; else op=$2; fi
		case "$op" in
			start)
				if [ -e /fail-start ]; then rm /fail-start; exit 1; fi
				touch /run/active ;;
			stop) rm -f /run/active ;;
			is-active|status) [ -e /run/active ] || exit 3 ;;
			enable|disable|daemon-reload) ;;
			*) exit 1 ;;
		esac ;;
esac
'''

ARTIFACT = r'''#!/bin/sh
set -eu
[ "$(id -u)" = 381 ]
[ "$(pwd)" = /var/lib/sitta ]
[ -z "${SITTA_ADMIN_PASSWORD:-}" ]
case "$1" in
	--version) echo "sitta VERSION" ;;
	check)
		[ "$2" = --config ] && [ -r "$3" ] && [ ! -e /invalid ]
		if [ -x /cli ]; then /cli "$@"; fi ;;
	ready) [ -e /run/active ] ;;
	*) exit 1 ;;
esac
'''


def interactive(root, cancel, version="1.2.0"):
	# В chroot нет procfs. Ссылка ведёт на копию проверяемого бинарника внутри chroot.
	master, slave = pty.openpty()
	termios.tcsetwinsize(slave, (24, 90))
	script = f'mkdir -p "/proc/$$" && ln -s /cli "/proc/$$/exe" && exec /cli install -i --version v{version}'
	with subprocess.Popen(["chroot", root, "/bin/sh", "-c", script],
			stdin=slave, stdout=slave, stderr=slave, env=dict(PATH="/usr/sbin:/usr/bin:/sbin:/bin", TERM="xterm")) as proc:
		try:
			output = b""
			deadline = time.monotonic() + 15
			while "Настройка".encode() not in output:
				assert time.monotonic() < deadline and proc.poll() is None, output
				if select.select([master], [], [], .1)[0]:
					output += os.read(master, 8192)
			assert not (root / "run/active").exists()
			# Включение очистки по расписанию и переход к проверке.
			os.write(master, b"qy" if cancel else b"\t\t s\ry")
			while proc.poll() is None:
				assert time.monotonic() < deadline, output
				if select.select([master], [], [], .1)[0]:
					output += os.read(master, 8192)
			assert (proc.returncode != 0) == cancel, output
		finally:
			os.close(master)
			os.close(slave)


def verify(root, systemd, binary):
	root.chmod(0o755)
	for folder in ("bin", "etc/systemd/system", "etc/init.d", "etc/runlevels/default", "var/lib", "run", "dev"):
		(root / folder).mkdir(parents=True, exist_ok=True)
	if systemd:
		(root / "run/systemd/system").mkdir(parents=True)
	unit = root / ("etc/systemd/system/sitta.service" if systemd else "etc/init.d/sitta")
	(root / "dev/null").touch()
	for path in ("dev/urandom", "random2"):
		(root / path).write_bytes(os.urandom(64))
	(root / "etc/passwd").write_text("root:x:0:0::/:/bin/sh\n")
	(root / "etc/group").write_text("root:x:0:\n")
	script = Path("install.sh").read_text()
	if binary:
		shutil.copy(binary, root / "cli")
		(root / "cli").chmod(0o755)
	shutil.copy(shutil.which("busybox"), root / "bin/busybox")
	subprocess.run(["chroot", root, "/bin/busybox", "--install", "-s", "/bin"], check=True)
	(root / "bin/stub").write_text(STUB)
	(root / "bin/stub").chmod(0o755)
	user_commands = ("useradd", "runuser") if systemd else ("adduser", "addgroup")
	for name in ("curl", "cosign", *user_commands, "od", "sleep", "systemctl", "rc-service", "rc-update"):
		path = root / "bin" / name
		path.unlink(missing_ok=True)
		path.symlink_to("stub")

	def run(*args, fail=False):
		command = ["/cli"] if binary else ["/bin/sh", "-s", "--"]
		bundles = root / "bundles"
		bundles.unlink(missing_ok=True)
		result = subprocess.run(["chroot", root, *command, *args], timeout=15,
			env=dict(PATH="/usr/sbin:/usr/bin:/sbin:/bin", SITTA_ADMIN_PASSWORD="not-service-env"),
			input=None if binary else script, capture_output=True, text=True)
		assert (result.returncode != 0) == fail, (args, result.stdout, result.stderr)
		if not (root / "bin/cosign").exists():
			assert not bundles.exists()
			if not fail:
				assert "Cosign не найден" in result.stderr and "SHA-256" in result.stderr
		else:
			assert "Cosign не найден" not in result.stderr

	def version(value):
		(root / "tag").write_text("v" + value)
		(root / "artifact").write_text(ARTIFACT.replace("VERSION", value))

	exe = root / "usr/local/bin/sitta"
	config = root / "etc/sitta/config.yaml"
	data = root / "var/lib/sitta/blob"
	active = root / "run/active"
	version("1.0.0")
	asset = "sitta-linux-" + ("arm64" if os.uname().machine in ("aarch64", "arm64") else "amd64")
	signature_errors = [f"{error}-{file}" for error in ("bad-signature", "missing") for file in ("SHA256SUMS", asset)]
	for bad in (*signature_errors, "corrupt"):
		(root / bad).touch()
		run("install", fail=True)
		(root / bad).unlink()
		assert not exe.exists() and not config.exists()
	(root / "bin/cosign").unlink()
	(root / "corrupt").touch()
	run("install", fail=True)
	(root / "corrupt").unlink()
	assert not exe.exists() and not config.exists()
	if binary:
		interactive(root, cancel=True, version="1.0.0")
		assert not config.parent.exists() and not data.parent.exists() and not exe.exists()
		assert "sitta:" not in (root / "etc/passwd").read_text()
	if binary and systemd:
		interactive(root, cancel=False, version="1.0.0")
		assert b"enabled:" in config.read_bytes() and not config.with_suffix(".yaml.bak").exists()
	else:
		run("install")
	assert active.exists() and unit.is_file()
	assert exe.read_bytes() == (root / "artifact").read_bytes()
	assert config.stat().st_mode & 0o777 == 0o640
	before = config.read_bytes()
	data.write_bytes(b"fixture")
	original = exe.read_bytes()
	version("1.0.1")
	(root / "corrupt").touch()
	run("update", fail=True)
	(root / "corrupt").unlink()
	assert exe.read_bytes() == original and active.exists()
	run("update")
	assert exe.read_bytes() == (root / "artifact").read_bytes() and active.exists()
	(root / "bin/cosign").symlink_to("stub")
	original = exe.read_bytes()
	(root / "tag").write_text("v1.1.0")
	run("update", fail=True)
	assert exe.read_bytes() == original and active.exists()
	version("1.1.0")
	previous_record = (root / "etc/sitta/.release").read_bytes()
	for bad in (*signature_errors, "corrupt", "invalid", "fail-start"):
		(root / bad).touch()
		run("update", fail=True)
		(root / bad).unlink(missing_ok=True)
		assert exe.read_bytes() == original and active.exists()
		assert (root / "etc/sitta/.release").read_bytes() == previous_record
	run("update", "--version", "v1.1.0")
	assert exe.read_bytes() == (root / "artifact").read_bytes() and active.exists()
	version("1.0.0")
	run("update", fail=True)
	version("1.2.0")
	active.unlink()
	run("update")
	assert not active.exists() and exe.read_bytes() == (root / "artifact").read_bytes()
	original_unit = unit.read_bytes()
	unit.write_text("external")
	run("uninstall", fail=True)
	assert unit.read_text() == "external"
	unit.write_bytes(original_unit)
	exe.write_text("external")
	run("uninstall", fail=True)
	assert exe.read_text() == "external"
	exe.write_bytes((root / "artifact").read_bytes())
	run("uninstall")
	assert not unit.exists() and not exe.exists()
	run("install", "--version", "v1.2.0")
	assert active.exists() and config.read_bytes() == before and data.read_bytes() == b"fixture"
	run("uninstall")
	assert config.read_bytes() == before and data.read_bytes() == b"fixture" and not active.exists()
	if binary:
		interactive(root, cancel=True)
		assert not unit.exists() and not exe.exists() and not active.exists() and config.read_bytes() == before
		interactive(root, cancel=False)
		assert unit.exists() and exe.exists() and active.exists()
		assert b"enabled:" in config.read_bytes() and config.stat().st_mode & 0o777 == 0o640
		assert config.with_suffix(".yaml.bak").read_bytes() == before


if __name__ == "__main__":
	os.umask(0o022)
	parser = argparse.ArgumentParser(description=__doc__)
	parser.add_argument("--binary", type=Path)
	args = parser.parse_args()
	for systemd in (True, False):
		with tempfile.TemporaryDirectory() as work:
			verify(Path(work), systemd, args.binary)
	print("Установщик OK · systemd и OpenRC в chroot, проверка выпуска, обновление, откат и удаление")
