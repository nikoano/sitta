#!/usr/bin/env python3
"""Изолированная проверка API npm без доступа к внешним реестрам."""

import argparse
import base64
import hashlib
import io
import json
import subprocess
import tarfile
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.parse import quote

from registry import PASSWORDS, basic, serve


def package(name, version, tag="latest"):
	manifest = {"name": name, "version": version, "description": "Пример",
		"dependencies": {"other": "^1.0.0"}}
	data = io.BytesIO()
	with tarfile.open(fileobj=data, mode="w:gz") as archive:
		payload = json.dumps(manifest).encode()
		info = tarfile.TarInfo("package/package.json")
		info.size = len(payload)
		archive.addfile(info, io.BytesIO(payload))
	tarball = data.getvalue()
	manifest["dist"] = {
		"tarball": "https://example.invalid/injected.tgz",
		"integrity": "sha512-" + base64.b64encode(hashlib.sha512(tarball).digest()).decode(),
		"shasum": hashlib.sha1(tarball).hexdigest(),
	}
	doc = {
		"name": name, "versions": {version: manifest}, "dist-tags": {tag: version},
		"_attachments": {f"{name}-{version}.tgz": {
			"length": len(tarball), "data": base64.b64encode(tarball).decode()
		}}
	}
	return doc, tarball


def verify(binary, root):
	reader = basic("reader", PASSWORDS["reader"])
	writer = basic("ci", "fixture-writer-password")
	admin = basic("admin", PASSWORDS["admin"])
	config = root / "config.yaml"
	config.write_text("""storage: {path: data}
registries: {generic: true, npm: true}
gc: {grace_period: 0s}
auth:
  users:
    - {name: admin, role: admin, password: '${SITTA_ADMIN_PASSWORD}'}
    - {name: reader, role: reader, password: '${SITTA_READER_PASSWORD}'}
    - {name: ci, role: writer, password: fixture-writer-password}
""")

	def cli(*args):
		return json.loads(subprocess.check_output([binary, "--config", config, *args], cwd=root, env={}, timeout=30))

	name = "@scope/module"
	url = "/npm/" + quote(name, safe="@")
	tags = "/npm/-/package/" + quote(name, safe="@") + "/dist-tags"
	doc, tgz = package(name, "1.0.0")

	with serve(binary, root, config, SITTA_REGISTRIES_NPM="false") as api:
		api.request("GET", url, 404, reader)
		api.request("PUT", url, 404, admin, json.dumps(doc).encode())

	with serve(binary, root, config) as api:
		def put(path, data, status, auth=writer):
			api.request("PUT", path, status, auth, json.dumps(data).encode(), "application/json")

		def get(path):
			return json.loads(api.request("GET", path, 200, reader)[1])

		api.request("GET", url, 401)
		api.request("GET", url, 401, api.token("admin"))
		put(url, doc, 403, reader)
		put("/npm/other", doc, 400)
		put(url, {}, 400)
		for field in ["shasum", "integrity"]:
			bad, _ = package(name, "1.0.0")
			bad["versions"]["1.0.0"]["dist"][field] = "incorrect"
			put(url, bad, 400)
		bad, _ = package(name, "1.0.0")
		next(iter(bad["_attachments"].values()))["length"] = 1
		put(url, bad, 400)
		bad, _ = package(name, "1.0.0")
		bad["_attachments"]["extra.tgz"] = {"data": "Yg=="}
		put(url, bad, 400)
		api.request("GET", url, 404, reader)
		doc["versions"]["1.0.0"]["_resolved"] = "https://example.invalid/injected.tgz"
		put(url, doc, 201)
		put(url, doc, 409, admin)
		info = get(url)
		assert info["dist-tags"] == {"latest": "1.0.0"}
		release = info["versions"]["1.0.0"]
		assert release["dependencies"] == {"other": "^1.0.0"}
		assert "_resolved" not in release
		assert get("/npm/@scope/module/latest") == get(url + "/1.0.0") == release
		tar = "/npm/@scope/module/-/module-1.0.0.tgz"
		assert release["dist"]["tarball"] == api.origin + tar
		assert release["dist"]["shasum"] == hashlib.sha1(tgz).hexdigest()
		assert release["dist"]["integrity"] == doc["versions"]["1.0.0"]["dist"]["integrity"]
		headers, body = api.request("HEAD", tar, 200, reader)
		assert not body and int(headers["Content-Length"]) == len(tgz)
		assert api.request("GET", tar, 206, reader, extra={"Range": "bytes=3-9"})[1] == tgz[3:10]
		api.request("GET", tar.replace("@scope/", "@other/"), 404, reader)

		beta, _ = package(name, "1.1.0-beta.1", "beta")
		put(url, beta, 201)
		put(tags + "/next", "1.1.0-beta.1", 403, reader)
		put(tags + "/next", "2.0.0", 404)
		put(tags + "/1.0.0", "1.0.0", 400)
		put(tags + "/next", "1.1.0-beta.1", 204)
		assert get(tags) == {"latest": "1.0.0", "beta": "1.1.0-beta.1", "next": "1.1.0-beta.1"}
		api.request("DELETE", tags + "/next", 403, reader)
		api.request("DELETE", tags + "/next", 204, writer)
		assert "next" not in get(tags)

		def publish(i):
			put("/npm/plain", package("plain", f"1.0.{i}", f"build-{i}")[0], 201)

		with ThreadPoolExecutor(max_workers=4) as pool:
			list(pool.map(publish, range(8)))
		assert get("/npm/plain")["dist-tags"] == {f"build-{i}": f"1.0.{i}" for i in range(8)}
		assert len(get("/npm/plain")["versions"]) == 8
		# Общий ответ выходит за порог хранения в памяти, а запрос версии остаётся точечным.
		for version in ("1.0.0", "2.0.0"):
			large, _ = package("large", version)
			large["versions"][version]["readme"] = "a" * 550000
			put("/npm/large", large, 201)
		headers, body = api.request("HEAD", "/npm/large", 200, reader)
		assert not body and int(headers["Content-Length"]) > 1024 * 1024
		assert get("/npm/large")["versions"]["2.0.0"] == get("/npm/large/latest")
		large["versions"]["2.0.0"]["readme"] *= 2
		put("/npm/large", large, 413)
		usage = cli("storage")
		assert usage["npm_files"] == 12
		api.request("PUT", "/generic/pkg.tgz", 201, admin, tgz)
		assert cli("storage")["blob_bytes"] == usage["blob_bytes"]

	with serve(binary, root, config, SITTA_REGISTRIES_NPM="false") as api:
		api.request("GET", url, 404, admin)
		api.request("DELETE", "/generic/pkg.tgz", 204, admin)
		assert not any(cli("gc")["report"].values())
	with serve(binary, root, config, SITTA_REGISTRIES_OCI="false", SITTA_REGISTRIES_GENERIC="false") as api:
		assert get(url)["versions"]["1.0.0"]["dist"]["tarball"] == api.origin + tar
		assert api.request("GET", tar, 200, reader)[1] == tgz
		assert get(tags) == {"latest": "1.0.0", "beta": "1.1.0-beta.1"}


if __name__ == "__main__":
	parser = argparse.ArgumentParser(description=__doc__)
	parser.add_argument("--binary", type=Path, default=Path("target/debug/sitta"))
	with tempfile.TemporaryDirectory() as work:
		verify(parser.parse_args().binary.resolve(strict=True), Path(work))
	print("npm OK · публикация, теги, параллельность, контрольные суммы, права, GC и перезапуск")
