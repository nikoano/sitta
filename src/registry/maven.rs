mod delete;
pub(crate) use delete::delete_plan;

use super::{Error, Result, fail, files, read_timeout};
use crate::storage::{MavenChecksums, Store};
use axum::{
	body::to_bytes,
	extract::Request,
	http::{Method, StatusCode, header},
	response::{IntoResponse, Response},
};
use md5::Md5;
use regex::Regex;
use sha1::Sha1;
use sha2::{Digest, Sha512};
use std::sync::LazyLock;

fn invalid() -> Error {
	fail(
		StatusCode::BAD_REQUEST,
		"INVALID_PATH",
		"Неверный путь артефакта Maven",
	)
}

pub(super) fn overwrite(path: &str) -> Result<bool> {
	let (repository, relative) = path.split_once('/').ok_or_else(invalid)?;
	let snapshots = match repository {
		"releases" => false,
		"snapshots" => true,
		_ => return Err(invalid()),
	};
	let (dir, filename) = relative.rsplit_once('/').ok_or_else(invalid)?;
	if matches!(filename, "maven-metadata.xml" | "maven-metadata.xml.asc") {
		if !snapshots && dir.ends_with("-SNAPSHOT") {
			return Err(invalid());
		}
		return Ok(true);
	}
	let (module, version) = dir.rsplit_once('/').ok_or_else(invalid)?;
	let (_, artifact) = module.rsplit_once('/').ok_or_else(invalid)?;
	let suffix = filename
		.strip_prefix(artifact)
		.and_then(|s| s.strip_prefix('-'))
		.ok_or_else(invalid)?;
	let snapshot = version.strip_suffix("-SNAPSHOT");
	if snapshot.is_some() != snapshots {
		return Err(invalid());
	}
	if let Some(rest) = suffix.strip_prefix(version)
		&& (rest.starts_with('.') || rest.starts_with('-') && rest.contains('.'))
		&& !rest.ends_with('.')
	{
		return Ok(snapshots);
	}
	if let Some(base) = snapshot
		&& let Some(stamp) = suffix.strip_prefix(base).and_then(|s| s.strip_prefix('-'))
		&& timestamp(stamp).is_some()
	{
		return Ok(true);
	}
	Err(invalid())
}

fn timestamp(suffix: &str) -> Option<&str> {
	// В удалённом репозитории каталог сохраняет SNAPSHOT, а имя файла содержит дату и номер сборки.
	static TIMESTAMP: LazyLock<Regex> =
		LazyLock::new(|| Regex::new(r"^([0-9]{8}\.[0-9]{6}-[0-9]+)(?:-.+)?\..+$").unwrap());
	Some(TIMESTAMP.captures(suffix)?.get(1)?.as_str())
}

pub(crate) fn snapshot_build(path: &str) -> Option<&str> {
	let (dir, filename) = path.strip_prefix("snapshots/")?.rsplit_once('/')?;
	let (module, version) = dir.rsplit_once('/')?;
	let (_, artifact) = module.rsplit_once('/')?;
	let base = version.strip_suffix("-SNAPSHOT")?;
	timestamp(
		filename
			.strip_prefix(artifact)?
			.strip_prefix('-')?
			.strip_prefix(base)?
			.strip_prefix('-')?,
	)
}

#[derive(Default)]
pub(crate) struct Checksums {
	md5: Md5,
	sha1: Sha1,
	sha512: Sha512,
}

impl Checksums {
	pub(crate) fn update(&mut self, data: &[u8]) {
		self.md5.update(data);
		self.sha1.update(data);
		self.sha512.update(data);
	}

	pub(crate) fn finalize(self) -> MavenChecksums {
		MavenChecksums {
			md5: hex::encode(self.md5.finalize()),
			sha1: hex::encode(self.sha1.finalize()),
			sha512: hex::encode(self.sha512.finalize()),
		}
	}
}

pub(super) fn is_checksum(path: &str) -> bool {
	matches!(
		path.rsplit_once('.'),
		Some((_, "md5" | "sha1" | "sha256" | "sha512"))
	)
}

pub(super) async fn checksum_request(store: &Store, path: &str, req: Request) -> Result<Response> {
	let (file, algorithm) = path.rsplit_once('.').ok_or_else(invalid)?;
	let head = req.method() == Method::HEAD;
	let supplied = if req.method() == Method::PUT {
		Some(
			read_timeout(to_bytes(req.into_body(), 1024))
				.await?
				.map_err(|_| {
					fail(
						StatusCode::BAD_REQUEST,
						"DIGEST_INVALID",
						"Некорректная контрольная сумма",
					)
				})?,
		)
	} else {
		None
	};
	let (digest, hashes) = store
		.maven_checksums(file.to_owned())
		.await?
		.ok_or_else(files::not_found)?;
	let expected = match algorithm {
		"md5" => hashes.md5.as_str(),
		"sha1" => hashes.sha1.as_str(),
		"sha256" => digest.strip_prefix("sha256:").ok_or_else(invalid)?,
		"sha512" => hashes.sha512.as_str(),
		_ => return Err(invalid()),
	};
	if let Some(body) = supplied {
		if !body.trim_ascii().eq_ignore_ascii_case(expected.as_bytes()) {
			return Err(fail(
				StatusCode::BAD_REQUEST,
				"DIGEST_INVALID",
				"Контрольная сумма не совпадает",
			));
		}
		return Ok(StatusCode::NO_CONTENT.into_response());
	}
	let headers = [
		(header::CONTENT_TYPE, "text/plain".to_owned()),
		(header::CONTENT_LENGTH, expected.len().to_string()),
	];
	Ok((
		headers,
		if head {
			String::new()
		} else {
			expected.to_owned()
		},
	)
		.into_response())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn repository_layout_and_redeployment() {
		for path in [
			"releases/com/example/lib/1.0/lib-1.0.jar",
			"releases/com/example/lib/1.0/lib-1.0-linux.tar.gz",
			"releases/org/example/project/1.0-rc1/project-1.0-rc1.pom.asc",
		] {
			assert!(matches!(overwrite(path), Ok(false)), "{path}");
		}
		for path in [
			"snapshots/org/example/lib/2.0-SNAPSHOT/lib-2.0-SNAPSHOT.pom",
			"snapshots/org/example/lib/2.0-SNAPSHOT/lib-2.0-20261229.180000-12-sources.jar",
			"snapshots/org/example/lib/2.0-SNAPSHOT/maven-metadata.xml",
			"releases/org/example/maven-metadata.xml",
			"releases/org/example/lib/maven-metadata.xml",
		] {
			assert!(matches!(overwrite(path), Ok(true)), "{path}");
		}
		for path in [
			"releases/app.jar",
			"releases/com/example/lib/1.0/wrong-1.0.jar",
			"releases/com/example/lib/1.0/lib-2.0.jar",
			"snapshots/com/example/lib/1.0/lib-1.0.jar",
			"releases/com/example/lib/1.0-SNAPSHOT/maven-metadata.xml",
			"snapshots/com/example/lib/1.0-SNAPSHOT/lib-1.0-bad-1.jar",
		] {
			assert!(overwrite(path).is_err(), "{path}");
		}
	}
}
