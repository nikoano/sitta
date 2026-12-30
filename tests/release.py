#!/usr/bin/env python3
"""Проверка запуска и публикации выпуска на локальных заменах git, gh, docker и cosign."""

import hashlib
import json
import subprocess
import tempfile
from pathlib import Path


STUB = r'''#!/usr/bin/python3
import json
import os
import sys
from pathlib import Path

root = Path(__file__).parent
tool = Path(__file__).name
args = sys.argv[1:]
with (root / "log").open("a") as out:
	print(tool, *args, file=out)
tag = root / "tag"
if tool == "git":
	if args[:3] == ["show-ref", "--verify", "--quiet"]:
		target = {"refs/remotes/origin/v1.0.0": root / "branch", "refs/tags/v1.0.0": tag}[args[3]]
		sys.exit(0 if target.exists() else 1)
	assert args == ["rev-parse", "--verify", "refs/tags/v1.0.0^{commit}"]
	print(tag.read_text())
elif tool == "gh" and args[0] == "api":
	if (root / "api-failure").exists():
		sys.exit(1)
	if args[1] == "--paginate":
		print((root / "releases").read_text())
	elif args[3] == "repos/nikoano/sitta/git/refs":
		assert args[1:3] == ["--method", "POST"]
		assert args[4:] == ["-f", "ref=refs/tags/v1.0.0", "-f", "sha=" + os.environ["GITHUB_SHA"], "--silent"]
		assert not tag.exists()
		tag.write_text(os.environ["GITHUB_SHA"])
	else:
		assert args[1:4] == ["--method", "POST", "repos/nikoano/sitta/actions/workflows/build.yml/dispatches"]
		assert args[4:] == ["-H", "X-GitHub-Api-Version: 2026-03-10", "-f", "ref=v1.0.0", "--jq", ".html_url"]
		assert tag.read_text() == os.environ["GITHUB_SHA"]
		if (root / "dispatch-failure").exists():
			sys.exit(1)
		print("https://github.com/nikoano/sitta/actions/runs/123")
elif tool == "gh" and args[:2] == ["release", "create"]:
	notes = Path(args[args.index("--notes-file") + 1]).read_text()
	assert notes == f"Выпуск Sitta {args[2]}.\n\n<!-- sitta {os.environ['GITHUB_SHA']} -->\n"
elif tool == "gh" and args[:2] == ["release", "upload"]:
	for asset in args[4:]:
		assert Path(asset).is_file()
elif tool == "cosign" and args[0] == "sign-blob":
	assert Path(args[-1]).is_file()
	Path(args[args.index("--bundle") + 1]).write_text("bundle")
elif tool == "cosign" and args[0] == "sign":
	if (root / "sign-failure").exists():
		sys.exit(1)
elif tool == "docker" and args[:2] == ["buildx", "build"]:
	assert args[args.index("--platform") + 1] == "linux/amd64,linux/arm64"
	assert args[args.index("--tag") + 1] == "ghcr.io/nikoano/sitta:1.0.0"
	Path(args[args.index("--metadata-file") + 1]).write_text(json.dumps({"containerimage.digest": "sha256:" + "a" * 64}))
elif tool == "docker" and args[:3] == ["buildx", "imagetools", "inspect"]:
	print("sha256:" + "a" * 64)
'''


def verify(work):
	script = Path(".github/release.sh").resolve()
	(work / "Cargo.toml").write_text('[package]\nversion = "1.0.0"\n')
	(work / "install.sh").write_bytes(Path("install.sh").read_bytes())
	(work / "dist").mkdir()
	for arch in ("amd64", "arm64"):
		(work / "dist" / ("sitta-linux-" + arch)).write_text(arch)
	for command in ("git", "gh", "docker", "cosign"):
		(work / command).write_text(STUB)
		(work / command).chmod(0o755)
	summary = work / "summary"
	env = dict(PATH=f"{work}:/usr/bin:/bin", GITHUB_REPOSITORY="nikoano/sitta", GITHUB_SHA="b"*40,
		GITHUB_SERVER_URL="https://github.com", GITHUB_STEP_SUMMARY=str(summary),
		GITHUB_ACTOR="test", GITHUB_EVENT_NAME="push", GH_TOKEN="test", TMPDIR=str(work))

	def run(releases=(), tag="v1.0.0", fail=False, dispatch=False, **variables):
		(work / "releases").write_text(json.dumps(releases))
		(work / "log").write_text("")
		summary.write_text("")
		command = ["bash", script]
		params = dict(env, GITHUB_REF_TYPE="tag", GITHUB_REF_NAME=tag, GITHUB_REF="refs/tags/" + tag)
		if dispatch:
			command.append("--dispatch")
			params.update(GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_REF_TYPE="branch",
				GITHUB_REF_NAME="main", GITHUB_REF="refs/heads/main")
		params.update(variables)
		result = subprocess.run(command, cwd=work, env=params, text=True, timeout=15, capture_output=True)
		log = (work / "log").read_text()
		assert (result.returncode != 0) == fail, (log, result.stderr)
		if dispatch:
			assert all(tool not in log for tool in ("gh release", "docker", "cosign"))
			if not fail:
				assert "https://github.com/nikoano/sitta/actions/runs/123" in summary.read_text()
		return log

	for event in ("push", "workflow_dispatch"):
		assert not run(GITHUB_EVENT_NAME=event, GITHUB_REF_TYPE="branch", GITHUB_REF="refs/heads/v1.0.0", fail=True)
	assert not run(dispatch=True, GITHUB_EVENT_NAME="push", fail=True)
	assert not run(dispatch=True, GITHUB_REF_TYPE="tag", GITHUB_REF_NAME="v1.0.0", GITHUB_REF="refs/tags/v1.0.0", fail=True)
	for invalid in ("1.0", "01.0.0", "1.0.0-rc.1"):
		(work / "Cargo.toml").write_text(f'[package]\nversion = "{invalid}"\n')
		assert not run(dispatch=True, fail=True)
	(work / "Cargo.toml").write_text('[package]\nversion = "1.0.0"\n')
	(work / "branch").touch()
	assert "gh api" not in run(dispatch=True, fail=True)
	(work / "branch").unlink()
	(work / "api-failure").touch()
	log = run(dispatch=True, fail=True)
	assert "/git/refs" in log and "/dispatches" not in log
	(work / "api-failure").unlink()
	log = run(dispatch=True)
	assert log.index("/git/refs") < log.index("/dispatches")
	log = run(dispatch=True)
	assert "git rev-parse" in log and "/git/refs" not in log and "/dispatches" in log
	assert "gh api" not in run(dispatch=True, GITHUB_SHA="c"*40, fail=True)
	(work / "dispatch-failure").touch()
	assert "/dispatches" in run(dispatch=True, fail=True) and not summary.read_text()
	(work / "dispatch-failure").unlink()

	assert "gh release edit" in run(GITHUB_EVENT_NAME="workflow_dispatch")
	assert not run(tag="v1.0.1", fail=True)
	assert not run(tag="v1.0.0-rc.1", fail=True)
	(work / "api-failure").touch()
	assert "docker" not in run(fail=True)
	(work / "api-failure").unlink()
	(work / "sign-failure").touch()
	log = run(fail=True)
	assert "cosign sign --yes" in log and "gh release edit" not in log and ":latest" not in log
	(work / "sign-failure").unlink()
	log = run()
	assert log.count("cosign sign-blob") == 4
	assert log.index("gh release create") < log.index("gh release upload") < log.index("docker buildx build")
	assert log.index("cosign sign --yes") < log.index("gh release edit") < log.index("imagetools create")
	assert "ghcr.io/nikoano/sitta@sha256:" + "a" * 64 in log
	sums = (work / "dist/SHA256SUMS").read_text().splitlines()
	assert len(sums) == 3
	for line in sums:
		value, name = line.split()
		assert value == hashlib.sha256((work / "dist" / name).read_bytes()).hexdigest()

	existing = dict(tag_name="v1.0.0", prerelease=False, draft=True, body="external")
	assert "docker" not in run([existing], fail=True)
	existing["body"] = "<!-- sitta " + env["GITHUB_SHA"] + " -->"
	log = run([existing])
	assert "gh release create" not in log and "gh release upload" in log
	existing["draft"] = False
	log = run([existing])
	assert "cosign verify" in log and "imagetools create" in log
	assert "gh release upload" not in log and "docker buildx build" not in log
	existing["tag_name"] = "v2.0.0"
	log = run([existing])
	assert "--latest=false" in log and "imagetools create" not in log


if __name__ == "__main__":
	with tempfile.TemporaryDirectory() as work:
		verify(Path(work))
	print("Выпуск OK · запуск по кнопке и тегу, подписи, суммы, черновик, повторный запуск и latest")
