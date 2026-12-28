#!/usr/bin/env python3
"""Изолированная проверка PyPI, индекса пакетов и целостности при очистке."""

import argparse
import hashlib
import json
import subprocess
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.parse import quote

from registry import PASSWORDS, basic, serve


UPLOAD = "/pypi/upload/"
SIMPLE = "/pypi/simple/"
NAME = "sitta-probe"
FILENAME = "sitta_probe-1.0-py3-none-any.whl"
FILE = "/pypi/files/" + NAME + "/1.0/" + FILENAME
READER = basic("reader", PASSWORDS["reader"])
WRITER = basic("ci", "fixture-writer-password")
JSON = "application/vnd.pypi.simple.v1+json"


def publish(api, payload, status, filename=FILENAME, version="1.0", auth=WRITER, fields=()):
	boundary = "sitta-test-boundary"
	media = "multipart/form-data; boundary=" + boundary
	start = f'--{boundary}\r\nContent-Disposition: form-data; name='
	meta = [
		(":action", "file_upload"), ("protocol_version", "1"), ("name", "Sitta.__PROBE"),
		("version", version), ("filetype", "bdist_wheel" if filename.endswith(".whl") else "sdist"),
		("sha256_digest", hashlib.sha256(payload).hexdigest()), ("requires_python", ">=3.9,<4.0"),
	]
	if isinstance(fields, dict):
		meta = list((dict(meta) | fields).items())
	else:
		meta.extend(fields)
	# Twine передаёт поля до файла. Проверяем разбор и при обратном порядке.
	file = (start + f'"content"; filename="{filename}"\r\nContent-Type: application/octet-stream\r\n\r\n').encode()
	file += payload + b"\r\n"
	form = b"".join((start + f'"{k}"\r\n\r\n{v}\r\n').encode() for k, v in meta)
	body = (form + file if filename.endswith(".tar.gz") else file + form) + f"--{boundary}--\r\n".encode()
	return api.request("POST", UPLOAD, status, auth, body, media)


def verify(binary, root):
	config = root / "config.yaml"
	config.write_text("""storage: {path: data}
gc: {grace_period: 0s}
registries: {generic: true}
auth:
  users:
    - {name: reader, role: reader, password: '${SITTA_READER_PASSWORD}'}
    - {name: ci, role: writer, password: fixture-writer-password}
""")

	def run(*args):
		return json.loads(subprocess.check_output([binary, "--config", config, *args], env={}, cwd=root, timeout=30))

	payload = bytes(range(256)) * 1024
	sha = hashlib.sha256(payload).hexdigest()
	project = SIMPLE + NAME + "/"
	with serve(binary, root, config) as api:
		api.request("GET", SIMPLE, 404, READER)
		publish(api, payload, 404)

	with serve(binary, root, config, SITTA_REGISTRIES_PYPI="true") as api:
		for url in [SIMPLE, project, FILE]:
			api.request("GET", url, 401)
		api.request("GET", SIMPLE + "other/", 404, READER)
		publish(api, payload, 401, auth=None)
		publish(api, payload, 403, auth=READER)
		api.request("POST", UPLOAD, 400, WRITER, payload)
		for invalid in ["../" + FILENAME, "x-1.0.tar.gz", "sitta_probe-2.0.tar.gz", "sitta_probe-1.0.txt"]:
			publish(api, payload, 400, invalid)
		publish(api, payload, 400, fields={":action": "register"})
		publish(api, payload, 400, fields={"name": "sitta</a>"})
		publish(api, payload, 400, fields={"sha256_digest": "0"*64})
		publish(api, payload, 400, fields=[("name", "same")])
		publish(api, payload, 413, fields={"description": "x"*4194304})
		assert not run("storage")["pypi_files"]
		assert not list((root / "data/uploads").iterdir())

		publish(api, payload, 200)
		publish(api, payload, 409)
		publish(api, b"other", 409)
		sdist = "sitta_probe-1.0.tar.gz"
		large = b"sdist" * 1048576
		# Время прихода последнего фрагмента описания и первого фрагмента пакета может совпасть.
		publish(api, large, 200, sdist, fields={"description": "x" * (4 * 1024 * 1024 - 2048)})
		assert api.request("GET", FILE, 200, READER)[1] == payload
		head, body = api.request("HEAD", FILE, 200, READER)
		assert not body and head["X-Checksum-Sha256"] == sha
		assert api.request("GET", FILE, 206, READER, extra={"Range": "bytes=40-49"})[1] == payload[40:50]
		assert api.request("GET", SIMPLE + "Sitta..Probe", 308, READER)[0]["Location"] == project
		assert project.encode() in api.request("GET", SIMPLE, 200, READER)[1]
		headers, body = api.request("GET", project, 200, READER)
		assert headers["Content-Type"].startswith("text/html")
		assert (FILE + "#sha256=" + sha).encode() in body
		assert b'data-requires-python="&gt;=3.9,&lt;4.0"' in body
		headers, body = api.request("GET", SIMPLE, 200, READER, extra={"Accept": JSON})
		assert headers["Content-Type"] == JSON and json.loads(body)["projects"] == [{"name": NAME}]
		headers, body = api.request("GET", project, 200, READER, extra={"Accept": JSON})
		index = json.loads(body)
		assert index["name"] == NAME and len(index["files"]) == 2
		files = {f["filename"]: f for f in index["files"]}
		assert files[FILENAME]["hashes"] == {"sha256": sha}
		assert files[FILENAME]["requires-python"] == ">=3.9,<4.0"
		assert api.request("GET", files[sdist]["url"], 200, READER)[1] == large
		assert [row["name"] for row in run("pypi", NAME + "/1.0")] == sorted(files)

		local = "sitta_probe-2.0+ci.1.zip"
		def concurrent(i):
			_, body = publish(api, bytes([i]), (200, 409), local, "2.0+ci.1", fields={"requires_python": '"><a href="x'})
			return body
		with ThreadPoolExecutor(4) as pool:
			assert list(pool.map(concurrent, range(4))).count(b"") == 1
		body = api.request("GET", project, 200, READER)[1]
		assert b'&quot;&gt;&lt;a href=&quot;x' in body and body.count(b"<a href=") == 3
		encoded = quote("/pypi/files/" + NAME + "/2.0+ci.1/" + local)
		assert api.request("GET", encoded, 200, READER)[1] in [bytes([i]) for i in range(4)]
		usage = run("storage")
		assert usage["pypi_files"] == 3 and usage["pypi_bytes"] == len(payload) + len(large) + 1
		api.request("PUT", "/generic/shared", 201, WRITER, payload)
		assert run("storage")["blobs"] == 3

	with serve(binary, root, config) as api:
		api.request("GET", FILE, 404, READER)
		assert not any(run("gc", "--dry-run")["report"].values())
		assert not any(run("gc")["report"].values())

	with serve(binary, root, config, SITTA_REGISTRIES_PYPI="true",
			SITTA_REGISTRIES_GENERIC="false", SITTA_REGISTRIES_OCI="false") as api:
		assert api.request("GET", FILE, 200, READER)[1] == payload
		assert api.request("GET", files[sdist]["url"], 200, READER)[1] == large
		assert not any(run("gc")["report"].values())


if __name__ == "__main__":
	parser = argparse.ArgumentParser(description=__doc__)
	parser.add_argument("--binary", type=Path, default=Path("target/debug/sitta"))
	with tempfile.TemporaryDirectory() as work:
		verify(parser.parse_args().binary.resolve(strict=True), Path(work))
	print("PyPI OK · публикация, доступ, нормализация, Simple API, SHA-256, дедупликация, перезапуск и GC")
