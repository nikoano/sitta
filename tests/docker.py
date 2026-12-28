#!/usr/bin/env python3
"""Проверка образа Sitta с локальным Docker без обращения к внешним реестрам."""

import argparse
import gzip
import io
import json
import os
import secrets
import socket
import subprocess
import tarfile
import tempfile
import time
from pathlib import Path

from registry import BASE, HOST, MEDIA, PASSWORDS, TAG, UPLOAD, Registry, digest


def publish_fixture(registry):
	# Уникальный слой заставляет Docker скачать содержимое из Sitta даже при прогретом кеше.
	content = secrets.token_bytes(128)
	buffer = io.BytesIO()
	with tarfile.open(fileobj=buffer, mode="w") as archive:
		info = tarfile.TarInfo("message")
		info.size = len(content)
		archive.addfile(info, io.BytesIO(content))
	tar = buffer.getvalue()
	layer = gzip.compress(tar)
	config = json.dumps({
		"architecture": "amd64", "os": "linux",
		"rootfs": {"type": "layers", "diff_ids": [digest(tar)]},
	}).encode()
	admin = registry.token("admin")

	def upload(media, data):
		registry.upload(admin, data, digest(data))
		return {"mediaType": media, "size": len(data), "digest": digest(data)}

	manifest = json.dumps({
		"schemaVersion": 2, "mediaType": MEDIA,
		"config": upload("application/vnd.oci.image.config.v1+json", config),
		"layers": [upload("application/vnd.oci.image.layer.v1.tar+gzip", layer)],
	}).encode()
	registry.request("PUT", TAG, 201, admin, manifest, MEDIA)
	return digest(manifest)


def verify(image, work):
	env = dict(os.environ, DOCKER_CONFIG=str(work / "docker"))
	with socket.socket() as sock:
		sock.bind((HOST, 0))
		port = sock.getsockname()[1]
	host = f"{HOST}:{port}"
	registry = Registry("http://" + host)
	for user in PASSWORDS:
		PASSWORDS[user] = secrets.token_hex(16)
		env[f"SITTA_{user.upper()}_PASSWORD"] = PASSWORDS[user]

	def docker(*args, password=None, denied=False):
		result = subprocess.run(["docker", *args], env=env, input=password, text=True, timeout=90,
			stdout=subprocess.PIPE, stderr=subprocess.STDOUT, cwd=work)
		if denied:
			# Docker 28 с containerd выводит HTTP-статус, Docker 29 — сообщение реестра.
			assert result.returncode and (
				"Недостаточно прав" in result.stdout or "403 Forbidden" in result.stdout
			), result.stdout
		elif result.returncode:
			raise RuntimeError(result.stdout)
		return result.stdout.strip()

	container = docker("run", "-d", "--rm", "--pull=never", "-p", f"{host}:5000",
		"--read-only", "--tmpfs", "/var/lib/sitta:rw,noexec,size=4m,mode=0700,uid=65532,gid=65532",
		"-e", "SITTA_PUBLIC_URL=" + registry.origin,
		"-e", "SITTA_ADMIN_PASSWORD", "-e", "SITTA_READER_PASSWORD", image)
	try:
		for _ in range(100):
			try:
				registry.request("GET", "/v2/", 401)
				break
			except (ConnectionError, OSError):
				time.sleep(.1)
		else:
			raise RuntimeError(docker("logs", container))
		def cli(*args):
			return json.loads(docker("exec", container, "/usr/local/bin/sitta", *args))
		assert cli("health")["healthy"] and cli("ready")["ready"]
		sha = publish_fixture(registry)
		# Ошибка ENOSPC посреди PATCH не должна повредить уже принятые части.
		admin = registry.token("admin")
		upload = registry.request("POST", UPLOAD, 202, admin)[0]["Location"]
		part = b"start"
		registry.request("PATCH", upload, 202, admin, part)
		available = cli("storage")["available_bytes"]
		assert 0 < available <= 4 * 1024 * 1024
		registry.request("PATCH", upload, 507, admin, bytes(available + 16384))
		assert registry.request("GET", upload, 204, admin)[0]["Range"] == "0-4"
		registry.request("PUT", upload + "?digest=" + digest(part), 201, admin, b"")
		assert cli("storage")["available_bytes"] > available // 2
		source = host + "/team/image:stable"
		target = host + "/team/image:copy"
		docker("login", host, "-u", "reader", "--password-stdin", password=PASSWORDS["reader"])
		assert sha in docker("pull", "--platform", "linux/amd64", source)
		docker("tag", source, target)
		docker("push", target, denied=True)
		registry.request("HEAD", BASE + "/manifests/copy", 404, registry.token("reader"))
		docker("login", host, "-u", "admin", "--password-stdin", password=PASSWORDS["admin"])
		docker("push", target)
		registry.request("HEAD", BASE + "/manifests/copy", 200, registry.token("reader"))
		context = work / "fixture"
		context.mkdir()
		(context / "Dockerfile").write_text("FROM scratch\nCOPY message /message\n")
		(context / "message").write_text("Sitta")
		multi = host + "/team/multi:test"
		docker("buildx", "build", "--platform", "linux/amd64,linux/arm64", "--push", "-t", multi, "fixture")
		docker("pull", "--platform", "linux/arm64", multi)
		assert cli("gc", "--dry-run")["status"] == "success"
		assert cli("gc")["status"] == "success"
		docker("pull", "--platform", "linux/amd64", multi)
		print("Docker OK · ENOSPC, login, pull нового слоя, запрет записи, push, GC и Buildx amd64 + arm64")
	finally:
		docker("stop", container)


if __name__ == "__main__":
	parser = argparse.ArgumentParser(description=__doc__)
	parser.add_argument("--image", default="sitta:2.5.0-local")
	with tempfile.TemporaryDirectory() as work:
		verify(parser.parse_args().image, Path(work))
