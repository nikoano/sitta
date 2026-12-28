#!/usr/bin/env python3
"""Изолированное хранилище, конкурирующие публикации, GC и аварийный перезапуск."""

import argparse
import json
import os
import socket
import sqlite3
import stat
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, closing, contextmanager
from http.client import HTTPConnection
from pathlib import Path
from urllib.parse import urlsplit

from registry import BASE, CONFIG, HOST, MANIFEST, MEDIA, PASSWORDS, REPO, TAG, UPLOAD, Registry, basic, digest


def wait_for(check):
	deadline = time.monotonic() + 15
	while not check():
		if time.monotonic() >= deadline:
			raise TimeoutError("Не выполнено условие " + str(check))
		time.sleep(.04)


class Instance:
	def __init__(self, binary, root):
		self.binary = binary
		self.root = root
		self.data = root / "data"
		self.config = self.root / "config.yaml"
		self.config.write_text("storage: {path: data}\n")

	def run(self, *args, failure=False):
		cmd = [self.binary, "--config", self.config, *args]
		result = subprocess.run(cmd, cwd=self.root, env={}, input="", capture_output=True, text=True, timeout=30)
		if failure:
			assert result.returncode, result.stdout
			return result.stderr
		assert result.returncode == 0, (args, result.stderr)
		return json.loads(result.stdout)

	@contextmanager
	def serve(self, **settings):
		with socket.socket() as sock:
			sock.bind((HOST, 0))
			host = f"{HOST}:{sock.getsockname()[1]}"
		self.env = dict(SITTA_LISTEN=host, SITTA_STORAGE_PATH=str(self.data),
			SITTA_PUBLIC_URL="http://" + host, SITTA_ADMIN_PASSWORD=PASSWORDS["admin"],
			SITTA_READER_PASSWORD=PASSWORDS["reader"])
		self.env.update(settings)
		server = subprocess.Popen([self.binary, "serve"], cwd=self.root, env=self.env)
		try:
			self.server = server
			def ready():
				assert server.poll() is None, server.returncode
				return subprocess.run([self.binary, "ready"], env={"SITTA_STORAGE_PATH": str(self.data)},
					timeout=4, capture_output=True).returncode == 0
			wait_for(ready)
			assert self.run("health")["healthy"] and self.run("ready")["ready"]
			assert stat.S_IMODE((self.data / "sitta.sock").stat().st_mode) == 0o600
			yield Registry(self.env["SITTA_PUBLIC_URL"])
		finally:
			if server.poll() is None:
				server.terminate()
				try:
					assert server.wait(10) == 0
				except subprocess.TimeoutExpired:
					server.kill()
					server.wait()
					raise

	def parallel(self, api):
		admin = api.token("admin")
		reader = api.token("reader")
		payload = os.urandom(64 * 1024)
		sha = digest(payload)

		def publish(i):
			api.request("POST", UPLOAD + "?digest=" + sha, 201, admin, payload)
			doc = json.loads(MANIFEST)
			doc["layers"] = [{"mediaType": "application/octet-stream", "digest": sha, "size": len(payload)}]
			doc["annotations"] = {"test": str(i)}
			data = json.dumps(doc).encode()
			api.request("PUT", TAG, 201, admin, data, MEDIA)
			assert api.request("GET", BASE + "/manifests/" + digest(data), 200, reader)[1] == data
			assert api.request("GET", BASE + "/blobs/" + sha, 200, reader)[1] == payload
			return digest(data)

		with ThreadPoolExecutor(max_workers=8) as pool:
			hashes = set(pool.map(publish, range(32)))
		tags = self.run("tags", REPO)["tags"]
		assert len(tags) == 1 and tags[0]["digest"] in hashes
		repos = self.run("repositories")
		assert len(repos) == 1 and repos[0]["manifests"] == 33 and repos[0]["blobs"] == 2, repos
		usage = self.run("storage")
		assert usage["blob_bytes"] == len(CONFIG) + len(payload)
		assert usage["available_bytes"] <= usage["total_bytes"]
		assert self.run("gc", "--dry-run")["report"]["manifests"] == 0

	def control(self, **action):
		with socket.socket(socket.AF_UNIX) as conn:
			conn.settimeout(5)
			conn.connect(str(self.data / "sitta.sock"))
			conn.sendall(json.dumps(action).encode() + b"\n")
			with conn.makefile("rb") as stream:
				return json.load(stream)

	def pages(self, repository=None, search="", by_value=False):
		query = dict(repository=repository, filter=search, by_value=by_value, cursor=None)
		rows = []
		while True:
			page = self.control(catalog=query)["Ok"]
			assert len(page["rows"]) <= 100
			rows.extend(page["rows"])
			if page["next"] is None:
				return rows
			assert len(page["rows"]) == 100 and query["cursor"] != page["next"]
			query["cursor"] = page["next"]

	def catalog(self):
		payload = b"shared"
		other = MANIFEST + b" "
		with self.serve() as api:
			api.publish()
			admin = api.token("admin")
			api.upload(admin, payload, digest(payload))
			api.request("PUT", BASE + "/manifests/zz", 201, admin, other, MEDIA)

		# На границе страниц теги различаются только регистром, у репозиториев одинаковые размеры.
		names = [f"team/group_{i:03d}" for i in range(205)]
		aliases = [f"release_{i:03d}" for i in range(205)] + ["Release_099"]
		with closing(sqlite3.connect(self.data / "sitta.db")) as db, db:
			db.execute("PRAGMA foreign_keys=ON")
			db.executemany("INSERT INTO repository_blobs VALUES (?, ?, unixepoch())",
				[(name, digest(CONFIG if i % 2 else payload)) for i, name in enumerate(names)])
			db.executemany("INSERT INTO tags VALUES (?, ?, ?)",
				[(REPO, tag, digest(MANIFEST)) for tag in aliases])

		with self.serve(SITTA_GC_GRACE_PERIOD="0s"):
			repos = self.run("repositories")
			assert [r["name"] for r in repos] == sorted(names + [REPO])
			assert self.pages() == repos
			assert self.pages(by_value=True) == sorted(repos, key=lambda r: (-r["blob_bytes"], r["name"]))
			assert [r["name"] for r in self.pages(search="GROUP_1")] == names[100:200]
			assert self.pages(search="%") == []
			tags = self.run("tags", REPO)["tags"]
			expected = sorted(aliases + ["stable", "zz"], key=lambda t: (t.lower(), t))
			assert [r["tag"] for r in tags] == expected
			assert self.pages(REPO) == tags
			assert self.pages(REPO, by_value=True) == sorted(tags, key=lambda r: r["digest"])
			assert [r["tag"] for r in self.pages(REPO, "_099")] == ["Release_099", "release_099"]
			assert self.pages(REPO, digest(other).upper()) == [{"tag": "zz", "digest": digest(other)}]
			assert self.pages(REPO, "release%") == []
			usage = self.run("storage")
			assert usage["repositories"] == len(repos) and usage["tags"] == len(tags)
			assert usage["blobs"] == 2 and usage["blob_bytes"] == len(CONFIG) + len(payload)
			assert self.run("gc")["report"]["blobs"] == 1
			assert self.pages() == [dict(name=REPO, tags=len(tags), manifests=2, blobs=1, blob_bytes=len(CONFIG))]
			usage = self.run("storage")
			assert usage["repositories"] == 1 and usage["blob_bytes"] == len(CONFIG)

	def blocked_cleanup(self, api, crash):
		admin = api.token("admin")
		generic = basic("admin", PASSWORDS["admin"])
		api.request("PUT", "/generic/config", (201, 204), generic, CONFIG)
		start, _ = api.request("POST", UPLOAD, 202, admin)
		path = start["Location"]
		upload = next((self.data / "uploads").glob("*" + start["Docker-Upload-Uuid"]))
		conn = HTTPConnection(urlsplit(api.origin).netloc, timeout=10)
		try:
			conn.request("PATCH", path, b"x" * 262144,
				{"Authorization": admin, "Content-Length": "262145"})
			wait_for(lambda: upload.stat().st_size > 0)
			job = subprocess.Popen([self.binary, "gc"], cwd=self.root, env={"SITTA_STORAGE_PATH": str(self.data)},
				stdout=subprocess.PIPE, stderr=subprocess.PIPE)
			try:
				wait_for(lambda: not self.run("status")["writes_enabled"])
				assert self.run("gc", "status")["status"] == "running"
				assert "Уже выполняется" in self.run("gc", "--dry-run", failure=True)
				api.request("POST", UPLOAD, 503, admin)
				api.request("PUT", TAG, 503, admin, MANIFEST, MEDIA)
				api.request("PUT", "/generic/config?overwrite=true", 503, generic, b"other")
				api.request("DELETE", "/generic/config", 503, generic)
				self.run("delete", "file", "config", "--yes", failure=True)
				assert api.request("GET", "/generic/config", 200, generic)[1] == CONFIG
				for _ in range(10):
					api.request("GET", TAG, 200, admin)
					assert api.request("GET", BASE + "/blobs/" + digest(CONFIG), 200, admin)[1] == CONFIG
				if crash:
					self.server.kill()
					self.server.wait(10)
				else:
					# Отключение CLI не отменяет GC. Обрыв PATCH освобождает блокировку записи.
					job.terminate()
					conn.close()
					wait_for(lambda: self.run("gc", "status")["status"] == "success")
			finally:
				conn.close()
				job.communicate(timeout=10)
		finally:
			conn.close()

	def all_registries(self):
		from npm import package
		from pypi import publish

		protocols = ["oci", "generic", "maven", "npm", "pypi"]
		def settings(enabled):
			return {f"SITTA_REGISTRIES_{name.upper()}": str(enabled).lower() for name in protocols}

		admin = basic("admin", PASSWORDS["admin"])
		reader = basic("reader", PASSWORDS["reader"])
		doc, payload = package("sitta-probe", "1.0.0")
		sha = digest(payload)
		paths = ["/generic/package.tgz", "/maven/releases/team/shared/1.0/shared-1.0.tar.gz",
			"/npm/sitta-probe/-/sitta-probe-1.0.0.tgz", "/pypi/files/sitta-probe/1.0/sitta_probe-1.0.tar.gz"]
		with self.serve(**settings(True)) as api:
			api.publish()
			token = api.token("admin")
			api.upload(token, payload, sha)
			manifest = json.loads(MANIFEST)
			manifest["layers"] = [{"mediaType": "application/octet-stream", "digest": sha, "size": len(payload)}]
			api.request("PUT", BASE + "/manifests/shared", 201, token, json.dumps(manifest).encode(), MEDIA)
			for path in paths[:2]:
				api.request("PUT", path, 201, admin, payload)
			api.request("PUT", "/npm/sitta-probe", 201, admin, json.dumps(doc).encode(), "application/json")
			publish(api, payload, 200, "sitta_probe-1.0.tar.gz", auth=admin)
			usage = self.run("storage")
			assert usage["registries"] == dict.fromkeys(protocols, True)
			assert usage["blobs"] == 2 and usage["blob_bytes"] == len(CONFIG) + len(payload)
			for name in protocols[1:]:
				assert usage[name + "_files"] == 1 and usage[name + "_bytes"] == len(payload)
			# Незавершённая замена не меняет опубликованный путь даже при аварийном завершении.
			with closing(HTTPConnection(urlsplit(api.origin).netloc, timeout=10)) as conn:
				conn.request("PUT", paths[0] + "?overwrite=true", b"x" * 262144,
					{"Authorization": admin, "Content-Length": "262145"})
				wait_for(lambda: any(f.stat().st_size for f in (self.data / "uploads").iterdir()))
				self.server.kill()
				self.server.wait(10)
		with self.serve(**settings(False), SITTA_GC_GRACE_PERIOD="0s") as api:
			for path in [TAG, *paths]:
				api.request("GET", path, 404, admin)
			self.run("delete", "repository", REPO, "--yes", failure=True)
			self.run("delete", "file", "package.tgz", "--yes", failure=True)
			plan = self.run("gc", "--dry-run")["report"]
			assert plan["uploads"] == 1 and plan["manifests"] == plan["blobs"] == 0
			assert self.run("gc")["report"] == plan
		with self.serve(**settings(True), SITTA_GC_GRACE_PERIOD="0s") as api:
			assert api.request("GET", paths[0], 200, reader)[1] == payload
			api.request("DELETE", paths[0], 204, admin)
			assert not any(self.run("gc")["report"].values())
			for path in paths[1:]:
				assert api.request("GET", path, 200, reader)[1] == payload
			assert api.request("GET", BASE + "/blobs/" + sha, 200, api.token("reader"))[1] == payload

			# Удаление тега сохраняет доступ по digest до GC. Слой нужен ещё трём реестрам.
			token = api.token("admin")
			self.run("delete", "tag", REPO, "stable", failure=True)
			api.request("GET", TAG, 200, token)
			assert self.delete("tag", REPO, "stable")["tags"] == 1
			api.request("GET", TAG, 404, token)
			api.request("GET", BASE + "/manifests/" + digest(MANIFEST), 200, token)
			assert self.delete("repository", REPO)["tags"] == 1
			api.request("GET", BASE + "/manifests/" + digest(MANIFEST), 404, token)
			api.request("GET", BASE + "/blobs/" + sha, 404, token)
			assert not self.run("repositories")
			assert self.run("gc")["report"] == dict(manifests=0, blobs=1, uploads=0, bytes=len(CONFIG))
			for path in paths[1:]:
				assert api.request("GET", path, 200, reader)[1] == payload

			beta, _ = package("sitta-probe", "2.0.0", "beta")
			api.request("PUT", "/npm/sitta-probe", 201, admin, json.dumps(beta).encode(), "application/json")
			# Одинаковый архив не делает новую публикацию с другими метаданными прежней.
			stale = self.run("delete", "pypi", "sitta-probe", "1.0", "--dry-run")
			self.delete("pypi", "sitta-probe", "1.0")
			publish(api, payload, 200, "sitta_probe-1.0.tar.gz", auth=admin, fields={"requires_python": ">=3.12"})
			answer = self.control(delete=dict(target={"pypi": {"name": "sitta-probe", "version": "1.0"}},
				dry_run=False, yes=True, revision=stale["revision"]))
			assert "Err" in answer and api.request("GET", paths[3], 200, reader)[1] == payload
			publish(api, payload, 200, auth=admin)
			publish(api, payload, 200, "sitta_probe-2.0.tar.gz", "2.0", auth=admin)
			api.request("DELETE", "/npm/sitta-probe/1.0.0", 405, admin)
			api.request("DELETE", paths[3], 405, admin)
			self.delete("npm", "sitta-probe", "1.0.0")
			info = json.loads(api.request("GET", "/npm/sitta-probe", 200, reader)[1])
			assert list(info["versions"]) == ["2.0.0"] and info["dist-tags"] == {"beta": "2.0.0"}
			assert self.delete("pypi", "sitta-probe", "1.0")["files"] == 2
			index = api.request("GET", "/pypi/simple/sitta-probe/", 200, reader)[1]
			assert b"sitta_probe-2.0.tar.gz" in index and b"sitta_probe-1.0" not in index
			self.delete("maven", "releases/team/shared/1.0")
			for path in [*paths[1:], paths[1] + ".sha256"]:
				api.request("GET", path, 404, reader)
			assert not any(self.run("gc")["report"].values())
			self.delete("npm", "sitta-probe")
			self.delete("pypi", "sitta-probe")
			assert self.run("storage")["blobs"] == 2

		with self.serve(**settings(True), SITTA_GC_GRACE_PERIOD="0s") as api:
			for command in ["npm", "pypi", "maven"]:
				assert self.run(command) == []
			assert self.run("gc")["report"]["blobs"] == 2
			assert not self.run("storage")["blob_bytes"]
			api.publish()
			api.request("PUT", paths[1], 201, admin, payload)
			api.request("PUT", "/npm/sitta-probe", 201, admin, json.dumps(doc).encode(), "application/json")
			publish(api, payload, 200, "sitta_probe-1.0.tar.gz", auth=admin)
			assert not any(self.run("gc")["report"].values())
			self.delete("maven", "releases/team/shared")
			assert not self.run("maven")

	def delete(self, *target):
		plan = self.run("delete", *target, "--dry-run")
		assert plan["dry_run"] and plan["revision"] and plan["target"]
		result = self.run("delete", *target, "--yes")
		assert not result["dry_run"]
		for key in ["target", "files", "bytes", "tags"]:
			assert result[key] == plan[key]
		return result

	def delete_paths(self):
		admin = basic("admin", PASSWORDS["admin"])
		with self.serve(SITTA_REGISTRIES_GENERIC="true", SITTA_REGISTRIES_MAVEN="true",
				SITTA_GC_GRACE_PERIOD="0s") as api:
			for path in ["ci_/a", "ci_/sub/b", "ciX/sub/b", "ci_2/c"]:
				api.request("PUT", "/generic/" + path, 201, admin, CONFIG)
			for kind, path in [("directory", ""), ("directory", "ci_/.."), ("directory", "ci_/a"),
					("file", "ci_"), ("file", "/ci_/a")]:
				self.run("delete", kind, path, "--yes", failure=True)
			self.run("delete", "directory", "ci_", "--dry-run", "--yes", failure=True)
			plan = self.run("delete", "directory", "ci_", "--dry-run")
			assert plan["files"] == 2 and plan["bytes"] == len(CONFIG) * 2
			# Пока первые 32 обработчика ждут команду, остальные подключения остаются в очереди.
			with ExitStack() as stack:
				peers = [stack.enter_context(socket.socket(socket.AF_UNIX)) for _ in range(40)]
				for peer in peers:
					peer.settimeout(5)
					peer.connect(str(self.data / "sitta.sock"))
				for peer in peers:
					peer.sendall(b'{"delete":{"target":{"directory":{"path":"ci_"}},"dry_run":true,"yes":false}}\n')
					with peer.makefile("rb") as stream:
						assert json.load(stream)["Ok"] == plan
			# Число файлов и размер не меняются, но подтверждение старого плана недействительно.
			api.request("PUT", "/generic/ci_/a?overwrite=true", 204, admin, CONFIG[::-1])
			answer = self.control(delete=dict(target={"directory": {"path": "ci_"}}, dry_run=False,
				yes=True, revision=plan["revision"]))
			assert "Err" in answer and self.run("storage")["generic_files"] == 4
			self.delete("directory", "ci_")
			assert [entry["name"] for entry in self.run("files")] == ["ciX", "ci_2"]
			self.delete("file", "ciX/sub/b")
			assert [entry["name"] for entry in self.run("files")] == ["ci_2"]
			assert self.run("gc")["report"]["blobs"] == 1
			assert api.request("GET", "/generic/ci_2/c", 200, admin)[1] == CONFIG
			for answer in [b"\n", b"y\n"]:
				master, slave = os.openpty()
				try:
					os.write(master, answer)
					result = subprocess.run([self.binary, "--config", self.config, "delete", "file", "ci_2/c"],
						cwd=self.root, env={}, stdin=slave, stderr=slave, stdout=subprocess.PIPE, timeout=10)
					assert (result.returncode == 0) == (answer == b"y\n")
				finally:
					os.close(master)
					os.close(slave)
				api.request("GET", "/generic/ci_2/c", 404 if result.returncode == 0 else 200, admin)

			version = "snapshots/team/demo/1-SNAPSHOT"
			build = version + "/demo-1-20261229.123456-"
			for suffix in ["1.jar", "1-sources.jar", "10.jar"]:
				api.request("PUT", "/maven/" + build + suffix, 201, admin, CONFIG)
			self.run("delete", "maven", "snapshots/team", "--yes", failure=True)
			assert self.delete("maven", build + "1.jar")["files"] == 2
			assert [r["name"] for r in self.run("maven", version)] == ["demo-1-20261229.123456-10.jar"]

	def test(self):
		with self.serve() as api:
			assert self.run("status")["gc"] is None
			assert self.run("status")["grace_seconds"] == 86400
			duplicate = subprocess.run([self.binary, "serve", "--listen", "127.0.0.1:0"],
				cwd=self.root, env=self.env, capture_output=True, text=True, timeout=10)
			assert duplicate.returncode and "заблокировать каталог" in duplicate.stderr
			api.publish()
			self.parallel(api)
		with self.serve(SITTA_GC_GRACE_PERIOD="0s", SITTA_REGISTRIES_GENERIC="true") as api:
			assert self.run("gc", "--dry-run")["report"]["manifests"] == 32
			assert self.run("storage")["manifests"] == 33
			self.blocked_cleanup(api, crash=True)
		with self.serve(SITTA_GC_GRACE_PERIOD="0s", SITTA_REGISTRIES_GENERIC="true") as api:
			assert self.run("gc", "status")["status"] == "failed"
			assert self.run("status")["writes_enabled"]
			plan = self.run("gc", "--dry-run")["report"]
			assert plan["uploads"] == 1 and plan["manifests"] == 32
			assert self.run("gc")["report"] == plan
			assert self.run("storage")["manifests"] == 1
			assert not any(self.run("gc")["report"].values())
			self.blocked_cleanup(api, crash=False)
			assert self.run("gc", "history", "--limit", "1")[0]["status"] == "success"
			assert self.run("status")["writes_enabled"]
		with self.serve(SITTA_GC_ENABLED="true", SITTA_GC_SCHEDULE="* * * * *"):
			wait_for(lambda: self.run("gc", "status")["scheduled"])
			wait_for(lambda: self.run("gc", "status")["status"] == "success")
		assert not (self.data / "sitta.sock").exists()


if __name__ == "__main__":
	parser = argparse.ArgumentParser(description=__doc__)
	parser.add_argument("--binary", type=Path, default=Path("target/debug/sitta"))
	binary = parser.parse_args().binary.resolve(strict=True)
	with tempfile.TemporaryDirectory() as work:
		Instance(binary, Path(work)).test()
	with tempfile.TemporaryDirectory() as work:
		Instance(binary, Path(work)).catalog()
	with tempfile.TemporaryDirectory() as work:
		Instance(binary, Path(work)).all_registries()
	with tempfile.TemporaryDirectory() as work:
		Instance(binary, Path(work)).delete_paths()
	print("Управление OK · страницы, поиск, статистика, конкурентный push, удаление, dry-run, чтение при GC, обрыв, восстановление и расписание")
