#!/usr/bin/env python3
"""Проверка приватного реестра Sitta на loopback без Docker."""

import argparse
import base64
import hashlib
import json
import os
import socket
import sqlite3
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
from http.client import HTTPConnection
from pathlib import Path
from threading import Barrier
from urllib.parse import quote, urlencode, urljoin, urlsplit


HOST = "127.0.0.1"
PASSWORDS = {"admin": "fixture-admin-password", "reader": "fixture-reader-password"}
REPO = "team/image"
BASE = "/v2/" + REPO
UPLOAD = BASE + "/blobs/uploads/"
TAG = BASE + "/manifests/stable"
MEDIA = "application/vnd.oci.image.manifest.v1+json"
INDEX = "application/vnd.oci.image.index.v1+json"
CONFIG = b'{"architecture":"amd64","os":"linux","rootfs":{"type":"layers","diff_ids":[]}}'


def basic(user, password):
	return "Basic " + base64.b64encode(f"{user}:{password}".encode()).decode()


def digest(data):
	return "sha256:" + hashlib.sha256(data).hexdigest()


MANIFEST = (json.dumps({
	"schemaVersion": 2,
	"mediaType": MEDIA,
	"config": {"mediaType": "application/vnd.oci.image.config.v1+json", "size": len(CONFIG), "digest": digest(CONFIG)},
	"layers": [],
}, indent=2) + "\n").encode()


@contextmanager
def serve(binary, root, config=None, **settings):
	with socket.socket() as sock:
		sock.bind((HOST, 0))
		port = sock.getsockname()[1]
	address = f"{HOST}:{port}"
	origin = "http://" + address
	env = dict(SITTA_LISTEN=address, SITTA_PUBLIC_URL=origin, SITTA_STORAGE_PATH=str(root / "data"),
		SITTA_ADMIN_PASSWORD=PASSWORDS["admin"], SITTA_READER_PASSWORD=PASSWORDS["reader"])
	env.update(settings)
	command = [binary, "serve"]
	if config:
		command.extend(["--config", config])
	process = subprocess.Popen(command, cwd=root, env=env)
	try:
		deadline = time.monotonic() + 10
		while True:
			if process.poll() is not None:
				raise RuntimeError(f"Sitta завершилась с кодом {process.returncode}")
			# HTTP-порт открывается до завершения миграций и появления сокета управления.
			if subprocess.run([binary, "ready"], cwd=root, env=env, capture_output=True, timeout=5).returncode == 0:
				break
			if time.monotonic() >= deadline:
				raise TimeoutError("Sitta не завершила запуск")
			time.sleep(.05)
		yield Registry(origin)
	finally:
		process.terminate()
		try:
			process.wait(timeout=5)
		except subprocess.TimeoutExpired:
			process.kill()
			process.wait()


class Registry:
	def __init__(self, origin):
		self.origin = origin

	def request(self, method, path, status, auth=None, data=None, media="application/octet-stream", extra=None):
		url = urlsplit(urljoin(self.origin, path))
		assert f"{url.scheme}://{url.netloc}" == self.origin, path
		headers = {"Accept": MEDIA, "Content-Type": media, **(extra or {})}
		if auth:
			headers["Authorization"] = auth
		conn = HTTPConnection(url.netloc, timeout=10)
		try:
			conn.request(method, url.path + ("?" + url.query if url.query else ""), data, headers)
			response = conn.getresponse()
			body = response.read()
			if response.status not in (status if isinstance(status, tuple) else (status,)):
				raise AssertionError((method, path, response.status, status, body[:300]))
			return response.headers, body
		finally:
			conn.close()

	def token(self, user, repo=REPO):
		path = f"/auth?service=registry&scope=repository:{repo}:pull,push"
		_, body = self.request("GET", path, 200, basic(user, PASSWORDS[user]))
		return "Bearer " + json.loads(body)["token"]

	def upload(self, admin, data, sha):
		headers, _ = self.request("POST", UPLOAD, 202, admin)
		assert headers["Location"]
		path = urljoin(self.origin + UPLOAD, headers["Location"])
		headers, _ = self.request("PATCH", path, 202, admin, data[:-1])
		assert headers["Location"]
		path = urljoin(path, headers["Location"])
		path += ("&" if urlsplit(path).query else "?") + "digest=" + sha
		if sha == digest(data):
			headers, _ = self.request("PUT", path, 201, admin, data[-1:])
			assert headers["Docker-Content-Digest"] == sha
		else:
			self.request("PUT", path, 400, admin, data[-1:])
			for key in (sha, digest(data)):
				self.request("GET", BASE + "/blobs/" + key, 404, admin)

	def publish(self):
		headers, _ = self.request("GET", "/v2/", 401)
		challenge = headers["WWW-Authenticate"]
		assert challenge.startswith("Bearer ") and f'realm="{self.origin}/auth"' in challenge
		assert 'service="registry"' in challenge
		self.request("GET", f"/auth?service=registry&scope=repository:{REPO}:pull,push",
			401, basic("admin", "wrong-password"))
		admin = self.token("admin")
		self.request("GET", "/v2/", 200, admin)
		self.upload(admin, b"bad upload", digest(b"other content"))
		self.upload(admin, CONFIG, digest(CONFIG))
		headers, _ = self.request("PUT", TAG, 201, admin, MANIFEST, MEDIA)
		assert headers["Docker-Content-Digest"] == digest(MANIFEST)

	def streamed_uploads(self, data):
		admin = self.token("admin")
		barrier = Barrier(2, timeout=10)

		def upload(i):
			first = bytes([i]) + bytes(range(256)) * 513
			second = bytes(reversed(range(256))) * 514 + bytes([i])
			headers, _ = self.request("POST", UPLOAD, 202, admin)
			path = headers["Location"]
			self.request("PATCH", path, 202, admin, first)
			barrier.wait()
			if i == 0:
				# Начало верное, несовпадение конца обнаруживается после записи.
				headers, _ = self.request("PATCH", path, 416, admin, b"wrong",
					extra={"Content-Range": f"{len(first)}-{len(first) + 5}"})
				assert headers["Range"] == f"0-{len(first) - 1}"
			self.request("PATCH", path, 202, admin, second)
			sha = digest(first + second)
			self.request("PUT", path + "?digest=" + sha, 201, admin, b"")
			assert self.request("GET", BASE + "/blobs/" + sha, 200, admin)[1] == first + second

		with ThreadPoolExecutor(max_workers=2) as pool:
			list(pool.map(upload, range(2)))

		headers, _ = self.request("POST", UPLOAD, 202, admin)
		path = headers["Location"]
		self.request("PATCH", path, 202, admin, b"initial")
		temp = next((data / "uploads").glob("*" + headers["Docker-Upload-Uuid"]))
		stat = temp.stat()
		temp.write_bytes(b"changed")
		os.utime(temp, ns=(stat.st_atime_ns, stat.st_mtime_ns - 1_000_000_000))
		self.request("PUT", path + "?digest=" + digest(b"initial"), 400, admin, b"")
		assert not temp.exists()
		for sha in (digest(b"initial"), digest(b"changed")):
			self.request("GET", BASE + "/blobs/" + sha, 404, admin)
			assert not (data / "blobs/sha256" / sha[7:9] / sha[7:]).exists()

	def start_partial(self):
		admin = self.token("admin")
		headers, _ = self.request("POST", UPLOAD, 202, admin)
		path = headers["Location"]
		self.request("PATCH", path, 416, admin, b"wrong", extra={"Content-Range": "2-6"})
		headers, _ = self.request("PATCH", path, 202, admin, b"first", extra={"Content-Range": "0-4"})
		assert headers["Range"] == "0-4"
		return headers["Location"], admin

	def resume(self, path, old):
		self.request("GET", "/v2/", 401, old)
		admin = self.token("admin")
		headers, _ = self.request("GET", path, 204, admin)
		assert headers["Range"] == "0-4"
		sha = digest(b"firstsecond")
		self.request("PUT", path + "?digest=" + sha, 201, admin, b"second", extra={"Content-Range": "5-10"})
		self.request("PATCH", path, 404, admin, b"changed")
		headers, data = self.request("GET", BASE + "/blobs/" + sha, 206, admin, extra={"Range": "bytes=3-6"})
		assert headers["Content-Range"] == "bytes 3-6/11" and data == b"stse"
		self.request("GET", BASE + "/blobs/" + sha, 416, admin, extra={"Range": "bytes=11-"})

	def tags(self):
		admin = self.token("admin")
		tags = BASE + "/tags/list"
		for tag in ["Version", "debug", "version"]:
			self.request("PUT", BASE + "/manifests/" + tag, 201, admin, MANIFEST, MEDIA)
		headers, data = self.request("GET", tags + "?n=0", 200, admin)
		assert "Link" not in headers and json.loads(data)["tags"] == []
		headers, data = self.request("GET", tags + "?n=3", 200, admin)
		assert json.loads(data)["tags"] == ["debug", "stable", "Version"]
		page = headers["Link"].split(">")[0].removeprefix("<")
		headers, data = self.request("GET", page, 200, admin)
		assert "Link" not in headers and json.loads(data)["tags"] == ["version"]
		updated = MANIFEST + b" "
		self.request("PUT", TAG, 201, admin, updated, MEDIA)
		assert self.request("GET", TAG, 200, admin)[1] == updated
		assert self.request("GET", BASE + "/manifests/" + digest(MANIFEST), 200, admin)[1] == MANIFEST
		self.request("DELETE", TAG, 405, admin)

	def check_referrers(self, path, token, expected, artifact_type=None):
		if artifact_type:
			path += "?" + urlencode({"artifactType": artifact_type})
		headers, body = self.request("GET", path, 200, token, extra={"Accept": INDEX})
		assert headers["Content-Type"] == INDEX
		if artifact_type:
			assert headers["OCI-Filters-Applied"] == "artifactType"
		index = json.loads(body)
		assert index["schemaVersion"] == 2 and index["mediaType"] == INDEX
		actual = sorted(index["manifests"], key=lambda item: item["digest"])
		assert actual == sorted(expected, key=lambda item: item["digest"]), (actual, expected)

	def referrers(self):
		admin = self.token("admin")
		reader = self.token("reader")
		subject = MANIFEST + b"\n"
		sha = digest(subject)
		path = BASE + "/referrers/" + sha
		manifest_path = BASE + "/manifests/" + sha
		self.request("GET", manifest_path, 404, reader)
		self.request("GET", path, 401)
		self.request("GET", BASE + "/referrers/sha256:bad", 400, reader)
		self.check_referrers(path, reader, [])

		def attach(doc, label, artifact_type=None):
			doc["subject"] = {"mediaType": MEDIA, "size": len(subject), "digest": sha}
			doc["annotations"] = {"org.opencontainers.image.title": label, "org.example.source": "ci"}
			media = doc["mediaType"]
			if artifact_type:
				doc["artifactType"] = artifact_type
			elif media == MEDIA:
				artifact_type = doc["config"]["mediaType"]
			data = json.dumps(doc).encode()
			target = BASE + "/manifests/" + digest(data)
			self.request("PUT", target, 403, reader, data, media)
			for _ in range(2):
				headers, _ = self.request("PUT", target, 201, admin, data, media)
				assert headers["OCI-Subject"] == sha
				assert headers["Docker-Content-Digest"] == digest(data)
			descriptor = {"mediaType": media, "size": len(data), "digest": digest(data),
				"annotations": doc["annotations"]}
			if artifact_type:
				descriptor["artifactType"] = artifact_type
			return descriptor

		# Связь должна стать видимой ещё до публикации самого образа.
		signature = attach(json.loads(MANIFEST), "signature", "application/vnd.example.signature+json")
		self.check_referrers(path, reader, [signature])
		headers, _ = self.request("PUT", manifest_path, 201, admin, subject, MEDIA)
		assert "OCI-Subject" not in headers
		fallback = attach(json.loads(MANIFEST), "config")
		index = {"schemaVersion": 2, "mediaType": INDEX, "manifests": []}
		untyped = attach(index.copy(), "collection")
		sbom = attach(index.copy(), "sbom", "application/vnd.example.sbom.v1")
		expected = [signature, fallback, untyped, sbom]
		self.check_referrers(path, reader, expected)
		page = path + "?n=2"
		collected = []
		for _ in range(2):
			headers, data = self.request("GET", page, 200, reader)
			collected.extend(json.loads(data)["manifests"])
			page = headers.get("Link", "").split(">")[0].removeprefix("<")
		assert not page and collected == sorted(expected, key=lambda item: item["digest"])
		for item in (signature, fallback, sbom):
			self.check_referrers(path, reader, [item], item["artifactType"])
		self.check_referrers(path, reader, [], "application/vnd.example.missing")
		self.check_referrers(BASE + "/referrers/" + digest(MANIFEST), reader, [])

		other = self.token("reader", "team/other")
		self.request("GET", path, 401, other)
		self.check_referrers("/v2/team/other/referrers/" + sha, other, [])
		self.request("GET", "/v2/team/other/manifests/" + signature["digest"], 404, other)
		return path, expected

	def verify(self):
		reader = self.token("reader")
		invalid = BASE + "/manifests/.invalid"
		for method in ("HEAD", "GET"):
			self.request(method, invalid, 404, reader)
		self.request("POST", UPLOAD, (401, 403), reader)
		self.request("PUT", TAG, (401, 403), reader, MANIFEST, MEDIA)
		for path, data in [
			(BASE + "/blobs/" + digest(CONFIG), CONFIG),
			(TAG, MANIFEST),
			(BASE + "/manifests/" + digest(MANIFEST), MANIFEST),
		]:
			for method in ("HEAD", "GET"):
				headers, body = self.request(method, path, 200, reader)
				assert headers["Docker-Content-Digest"] == digest(data), path
				assert int(headers["Content-Length"]) == len(data), path
				assert body == (data if method == "GET" else b""), path
		other = self.token("reader", "team/other")
		self.request("GET", "/v2/team/other/blobs/" + digest(CONFIG), 404, other)


def competing_uploads(api, writer, reader):
	path = "/generic/race.bin"
	barrier = Barrier(4, timeout=10)

	def put(i):
		data = bytes([i]) * 65536
		with closing(HTTPConnection(urlsplit(api.origin).netloc, timeout=10)) as conn:
			conn.connect()
			barrier.wait()
			conn.request("PUT", path, data, {"Authorization": writer})
			response = conn.getresponse()
			response.read()
			return response.status, data

	with ThreadPoolExecutor(max_workers=4) as pool:
		results = list(pool.map(put, range(4)))
	assert sorted(status for status, _ in results) == [201, 409, 409, 409]
	winner = next(data for status, data in results if status == 201)
	assert api.request("GET", path, 200, reader)[1] == winner


def generic(binary, root):
	config = root / "config.yaml"
	config.write_text("storage: {path: data}\n")
	admin = basic("admin", PASSWORDS["admin"])
	reader = basic("reader", PASSWORDS["reader"])
	writer = basic("ci", "fixture-writer-password")
	path = quote("/generic/релизы/v1/тест + 1.bin")
	copy = "/generic/backup/app.bin"
	shared = "/generic/team/image/manifests/stable"
	payload = bytes(range(256)) * 1025
	replacement = b"new version"
	checksum = {"X-Checksum-Sha256": digest(payload).removeprefix("sha256:")}
	blob = BASE + "/blobs/" + digest(payload)

	def run(*args):
		return json.loads(subprocess.check_output([binary, "--config", config, *args], cwd=root, env={}, timeout=30))

	def collect():
		plan = run("gc", "--dry-run")["report"]
		assert run("gc")["report"] == plan
		return plan

	with serve(binary, root, config) as api:
		api.publish()
		assert run("status")["registries"] == {"oci": True, "generic": False, "maven": False, "npm": False, "pypi": False}
		api.request("PUT", path, 404, admin, b"x")

	config.write_text("""storage: {path: data}
gc: {grace_period: 0s}
registries: {oci: true, generic: true}
auth:
  users:
    - {name: admin, role: admin, password: '${SITTA_ADMIN_PASSWORD}'}
    - {name: reader, role: reader, password: '${SITTA_READER_PASSWORD}'}
    - {name: ci, role: writer, password: fixture-writer-password}
""")
	with serve(binary, root, config) as api:
		token = api.token("admin")
		api.request("GET", path, 401)
		api.request("GET", path, 401, basic("ci", "wrong"))
		api.request("PUT", path, 401, token, b"x")
		api.request("PUT", path, 403, reader, b"x")
		api.request("GET", path, 404, reader)
		for invalid in ["%2e%2e/file", "file%00", "file%FF", "one//two"]:
			api.request("PUT", "/generic/" + invalid, (400, 404), admin, b"x")

		api.request("PUT", path, 201, writer, payload, extra=checksum)
		# Повторный PUT восстанавливает содержимое, даже если в базе ещё есть прежний digest.
		key = checksum["X-Checksum-Sha256"]
		physical = root / "data/blobs/sha256" / key[:2] / key
		physical.rename(root / "displaced")
		api.request("PUT", path, 204, writer, payload)
		assert physical.read_bytes() == payload
		api.request("PUT", path, 409, admin, replacement)
		api.request("PUT", path + "?overwrite=true", 400, writer, replacement, extra={"Content-Range": "bytes 0-10/50"})
		api.request("PUT", path + "?overwrite=invalid", 400, admin, replacement)
		api.request("PUT", path + "?overwrite=true&overwrite=true", 400, admin, replacement)
		with closing(HTTPConnection(urlsplit(api.origin).netloc, timeout=5)) as conn:
			conn.request("PUT", path + "?overwrite=true", replacement,
				{"Authorization": writer, "Content-Length": str(len(replacement) + 1)})
			conn.sock.shutdown(socket.SHUT_WR)
			try:
				assert conn.getresponse().status == 400
			except ConnectionError:
				pass
		assert api.request("GET", path, 200, reader)[1] == payload
		api.request("PUT", path + "?overwrite=true", 400, writer, replacement, extra=checksum)
		api.request("DELETE", path, 403, reader)
		api.request("DELETE", path, 403, writer)
		api.request("PUT", path + "/child", 409, admin, b"x")
		api.request("PUT", quote("/generic/релизы"), 409, admin, b"x")
		for method in ["HEAD", "GET"]:
			headers, body = api.request(method, path, 200, reader)
			assert headers["X-Checksum-Sha256"] == checksum["X-Checksum-Sha256"]
			assert headers["ETag"] == f'"{digest(payload)}"'
			assert int(headers["Content-Length"]) == len(payload)
			assert body == (payload if method == "GET" else b"")
		headers, body = api.request("GET", path, 206, reader, extra={"Range": "bytes=131071-131074"})
		assert headers["Content-Range"] == f"bytes 131071-131074/{len(payload)}"
		assert body == payload[131071:131075]
		api.request("GET", path, 416, reader, extra={"Range": f"bytes={len(payload)}-"})
		for etag, status, expected in [(headers["ETag"], 206, payload[8:]), ('"old"', 200, payload)]:
			assert api.request("GET", path, status, reader, extra={"Range": "bytes=8-", "If-Range": etag})[1] == expected
		assert not list((root / "data/uploads").iterdir())

		# Наличие файла в Generic не даёт доступ к его содержимому через OCI.
		api.request("GET", blob, 404, token)
		api.request("PUT", shared, 201, admin, CONFIG)
		api.request("PUT", copy, 201, writer, payload)
		assert run("files") == [
			dict(name=name, directory=True, size=None, digest=None) for name in ["backup", "team", "релизы"]
		]
		assert run("files", "релизы/v1") == [
			dict(name="тест + 1.bin", directory=False, size=len(payload), digest=digest(payload))
		]
		api.upload(token, payload, digest(payload))
		usage = run("storage")
		assert usage["generic_files"] == 3 and usage["generic_bytes"] == len(CONFIG) + 2 * len(payload)
		assert usage["blobs"] == 2 and usage["blob_bytes"] == len(CONFIG) + len(payload)
		assert len(list((root / "data/blobs/sha256").glob("*/*"))) == 2
		api.request("PUT", "/generic/empty", 201, writer, b"")
		assert api.request("GET", "/generic/empty", 200, reader)[1] == b""
		api.request("DELETE", "/generic/empty", 204, admin)
		competing_uploads(api, writer, reader)
		api.request("DELETE", "/generic/race.bin", 204, admin)

	with serve(binary, root, config, SITTA_REGISTRIES_GENERIC="false") as api:
		api.request("GET", path, 404, reader)
		api.request("DELETE", path, 404, admin)
		disabled = subprocess.run([binary, "--config", config, "files"], cwd=root, env={}, capture_output=True, timeout=10)
		assert disabled.returncode and not disabled.stdout
		assert collect()["blobs"] >= 1
		api.request("GET", blob, 404, api.token("reader"))
		api.verify()

	with serve(binary, root, config, SITTA_REGISTRIES_OCI="false") as api:
		for off in ["/auth", "/v2/", TAG]:
			api.request("GET", off, 404, admin)
		assert run("status")["registries"] == {"oci": False, "generic": True, "maven": False, "npm": False, "pypi": False}
		assert api.request("GET", path, 200, reader)[1] == payload
		assert api.request("GET", shared, 200, reader)[1] == CONFIG
		api.request("DELETE", shared, 204, admin)
		api.request("GET", shared, 404, reader)
		api.request("PUT", path + "?overwrite=true", 204, writer, replacement)
		assert api.request("GET", copy, 200, reader)[1] == payload
		assert [row["name"] for row in run("files")] == ["backup", "релизы"]
		collect()

	with serve(binary, root, config, SITTA_REGISTRIES_OCI="false", SITTA_REGISTRIES_GENERIC="false") as api:
		api.request("GET", path, 404, reader)
		api.request("GET", TAG, 404, admin)
		assert not any(collect().values())

	with serve(binary, root, config) as api:
		api.verify()
		assert api.request("GET", path, 200, reader)[1] == replacement
		assert api.request("GET", copy, 200, reader)[1] == payload
		api.request("DELETE", copy, 204, admin)
		assert collect()["bytes"] == len(payload)
		usage = run("storage")
		assert usage["generic_files"] == 1 and usage["generic_bytes"] == len(replacement)
		assert usage["blobs"] == 2 and usage["blob_bytes"] == len(CONFIG) + len(replacement)
		assert not any(collect().values())


def maven(binary, root):
	config = root / "config.yaml"
	config.write_text("""storage: {path: data}
gc: {grace_period: 0s}
registries: {generic: true, maven: true}
auth:
  users:
    - {name: admin, role: admin, password: '${SITTA_ADMIN_PASSWORD}'}
    - {name: reader, role: reader, password: '${SITTA_READER_PASSWORD}'}
    - {name: ci, role: writer, password: fixture-writer-password}
""")
	admin = basic("admin", PASSWORDS["admin"])
	reader = basic("reader", PASSWORDS["reader"])
	writer = basic("ci", "fixture-writer-password")
	release = "/maven/releases/org/example/demo/"
	prefix = release + "1.0/demo-1.0"
	jar = prefix + ".jar"
	other = jar.replace("/maven/", "/generic/")
	snapshots = "/maven/snapshots/org/example/demo/1.1-SNAPSHOT/"
	snapshot = snapshots + "demo-1.1-20261229.123456-1.jar"
	metadata = snapshots + "maven-metadata.xml"
	files = {
		jar: b"binary",
		prefix + ".pom": b"<project/>",
		prefix + ".module": b'{"formatVersion":"1.1"}',
		prefix + ".aar": b"android",
		prefix + "-sources.jar": b"sources",
		prefix + "-javadoc.jar": b"docs",
		release + "maven-metadata.xml": b"<metadata/>",
		snapshot: b"second snapshot",
		metadata: b"<metadata>" + b" " * (256 * 1024) + b"<version>1.1-SNAPSHOT</version></metadata>",
	}

	def run(*args):
		return json.loads(subprocess.check_output([binary, "--config", config, *args], cwd=root, env={}, timeout=30))

	# Переход со схемы 5 с двумя путями к одному физическому файлу Generic.
	data = root / "data"
	legacy = b"before migration"
	sha = digest(legacy)
	physical = data / "blobs/sha256" / sha[7:9] / sha[7:]
	physical.parent.mkdir(parents=True)
	physical.write_bytes(legacy)
	inode = physical.stat().st_ino
	with closing(sqlite3.connect(data / "sitta.db")) as db, db:
		db.execute("PRAGMA foreign_keys=ON")
		for i in range(1, 6):
			db.executescript((Path(__file__).resolve().parents[1] / "migrations" / f"{i:03}.sql").read_text())
		db.execute("INSERT INTO blobs VALUES (?,?)", (sha, len(legacy)))
		db.execute("INSERT INTO generic_entries VALUES ('', 'dir', NULL), ('dir', 'a', ?), ('dir', 'b', ?)", (sha, sha))
	with serve(binary, root, config, SITTA_REGISTRIES_MAVEN="false") as api:
		api.request("GET", jar, 404, reader)
		assert physical.stat().st_ino == inode
		assert [row["name"] for row in run("files", "dir")] == ["a", "b"]
		usage = run("storage")
		assert usage["generic_files"] == 2 and usage["generic_bytes"] == 2 * len(legacy)
		assert usage["maven_files"] == usage["maven_bytes"] == 0
		assert not any(run("gc")["report"].values())
	with serve(binary, root, config) as api:
		assert api.request("GET", "/generic/dir/a", 200, reader)[1] == legacy
		token = api.token("admin")
		api.request("GET", jar, 401)
		api.request("PUT", jar, 401, token, files[jar])
		api.request("PUT", jar, 403, reader, files[jar])
		api.request("PUT", jar.replace("/releases/", "/snapshots/"), (400, 409), writer, files[jar])
		api.request("PUT", snapshot.replace("/snapshots/", "/releases/"), (400, 409), writer, files[snapshot])
		api.request("PUT", snapshot, 201, writer, b"first snapshot")
		api.request("PUT", metadata, 201, writer, b"<metadata/>")
		for path, content in files.items():
			api.request("PUT", path, 204 if path in (snapshot, metadata) else 201, writer, content)
		api.request("PUT", jar, 204, writer, files[jar])
		api.request("PUT", jar + "?overwrite=true", 409, admin, b"replacement")
		api.request("DELETE", jar, 405, admin)
		headers, body = api.request("HEAD", jar, 200, reader)
		assert not body and int(headers["Content-Length"]) == len(files[jar])

		for algorithm in ("md5", "sha1", "sha256", "sha512"):
			path = metadata + "." + algorithm
			checksum = hashlib.new(algorithm, files[metadata]).hexdigest().encode()
			assert api.request("GET", path, 200, reader)[1].strip() == checksum
			headers, body = api.request("HEAD", path, 200, reader)
			assert not body and int(headers["Content-Length"]) >= len(checksum)
			api.request("PUT", path, 403, reader, checksum)
			api.request("PUT", path, (201, 204), writer, checksum)
			api.request("PUT", path, 400, writer, b"0" * len(checksum))
			assert api.request("GET", path, 200, reader)[1].strip() == checksum

		assert [row["name"] for row in run("maven")] == ["releases", "snapshots"]
		assert [row["name"] for row in run("maven", "releases/org/example/demo/1.0")] == sorted(
			path.rsplit("/", 1)[1] for path in files if path.startswith(prefix))
		usage = run("storage")
		assert usage["maven_files"] == len(files) and usage["maven_bytes"] == sum(map(len, files.values()))

		# Совпадение содержимого не даёт прав на него в соседних реестрах.
		sha = digest(files[jar])
		api.request("GET", other, 404, reader)
		api.request("GET", BASE + "/blobs/" + sha, 404, token)
		api.request("PUT", other, 201, writer, files[jar])
		api.upload(token, files[jar], sha)
		assert run("storage")["blobs"] == usage["blobs"]
		api.request("PUT", other + "?overwrite=true", 204, writer, b"generic")
		api.request("DELETE", other, 204, admin)
		assert api.request("GET", jar, 200, reader)[1] == files[jar]
		api.request("PUT", other, 201, writer, b"generic")

	with serve(binary, root, config, SITTA_REGISTRIES_MAVEN="false") as api:
		api.request("GET", jar, 404, reader)
		api.request("PUT", snapshot, 404, writer, b"off")
		assert api.request("GET", other, 200, reader)[1] == b"generic"
		plan = run("gc", "--dry-run")["report"]
		assert plan["blobs"] > 0 and run("gc")["report"] == plan
		api.request("GET", BASE + "/blobs/" + sha, 404, api.token("reader"))

	with serve(binary, root, config, SITTA_REGISTRIES_GENERIC="false", SITTA_REGISTRIES_OCI="false") as api:
		assert run("status")["registries"] == {"oci": False, "generic": False, "maven": True, "npm": False, "pypi": False}
		for path, content in files.items():
			assert api.request("GET", path, 200, reader)[1] == content
		assert api.request("GET", jar + ".sha256", 200, reader)[1].strip() == sha[7:].encode()
		assert not any(run("gc")["report"].values())


def conformance(binary, suite):
	reports = Path("target/oci").resolve()
	reports.mkdir(parents=True, exist_ok=True)
	with tempfile.TemporaryDirectory() as work, serve(binary, Path(work)) as registry:
		env = dict(OCI_ROOT_URL=registry.origin, OCI_USERNAME="admin", OCI_PASSWORD=PASSWORDS["admin"],
			OCI_NAMESPACE=REPO, OCI_CROSSMOUNT_NAMESPACE="team/copy", OCI_AUTOMATIC_CROSSMOUNT="0",
			OCI_AUTH_SCOPE=f"repository:{REPO}:pull,push repository:team/copy:pull,push",
			OCI_TEST_PULL="1", OCI_TEST_PUSH="1", OCI_TEST_CONTENT_DISCOVERY="1",
			OCI_TEST_CONTENT_MANAGEMENT="0", OCI_REPORT_DIR=str(reports))
		subprocess.run([suite.resolve(strict=True), "-ginkgo.no-color"], cwd=work, env=env, check=True, timeout=180)


def main():
	parser = argparse.ArgumentParser(description=__doc__)
	parser.add_argument("--binary", type=Path, default=Path("target/debug/sitta"))
	parser.add_argument("--conformance", type=Path, help="Дополнительно запустить conformance.test из OCI Distribution Spec 1.1.1")
	args = parser.parse_args()
	binary = args.binary.resolve(strict=True)
	with tempfile.TemporaryDirectory() as work:
		data = Path(work) / "data"
		data.mkdir()
		# В 0.1.0 до основного образа можно было опубликовать индекс с subject.
		legacy = json.dumps({"schemaVersion": 2, "mediaType": INDEX, "manifests": [],
			"subject": {"digest": digest(MANIFEST), "size": len(MANIFEST), "mediaType": MEDIA},
			"annotations": {"org.example.build": "123", "legacy.number": 42}}).encode()
		with closing(sqlite3.connect(data / "sitta.db")) as db, db:
			db.executescript((Path(__file__).resolve().parents[1] / "migrations/001.sql").read_text())
			db.execute("INSERT INTO manifests VALUES (?, ?, ?, ?)", ("team/legacy", digest(legacy), INDEX, legacy))
		with serve(binary, Path(work)) as registry:
			token = registry.token("reader", "team/legacy")
			registry.check_referrers("/v2/team/legacy/referrers/" + digest(MANIFEST), token,
				[{"digest": digest(legacy), "size": len(legacy), "mediaType": INDEX, "annotations": {"org.example.build": "123"}}])
			assert registry.request("GET", "/v2/team/legacy/manifests/" + digest(legacy), 200, token)[1] == legacy
			registry.publish()
			registry.verify()
			referrers, expected = registry.referrers()
			registry.streamed_uploads(data)
			path, old = registry.start_partial()
		with serve(binary, Path(work)) as registry:
			registry.check_referrers(referrers, registry.token("reader"), expected)
			registry.verify()
			registry.resume(path, old)
			registry.tags()
	print("OCI OK · авторизация, загрузка, digest, права, изоляция репозиториев, Referrers, миграция и перезапуск")
	with tempfile.TemporaryDirectory() as work:
		generic(binary, Path(work))
	print("Generic OK · права, SHA-256, диапазоны, параллельная публикация, дедупликация и GC при переключении реестров")
	with tempfile.TemporaryDirectory() as work:
		maven(binary, Path(work))
	print("Maven OK · releases, snapshots, метаданные Gradle, контрольные суммы, права и очистка")
	if args.conformance:
		conformance(binary, args.conformance)


if __name__ == "__main__":
	main()
