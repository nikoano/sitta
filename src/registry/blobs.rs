use super::{Error, Result, created, digest, fail, objects, parameter, repository};
use crate::{App, storage::Store};
use axum::{
	extract::Request,
	http::{Method, StatusCode, header},
	response::{IntoResponse, Response},
};
use lru::LruCache;
use sha2::{Digest, Sha256};
use std::{
	fs::Metadata,
	io::ErrorKind,
	num::NonZeroUsize,
	os::unix::fs::MetadataExt,
	path::{Path, PathBuf},
	sync::Mutex,
};
use tokio::{
	fs::{self, File},
	io::AsyncReadExt,
};
use uuid::Uuid;

pub(crate) struct UploadHashes(Mutex<LruCache<PathBuf, (Metadata, Sha256)>>);

impl UploadHashes {
	pub(crate) fn new() -> Self {
		Self(Mutex::new(LruCache::new(NonZeroUsize::new(1024).unwrap())))
	}

	fn take(&self, path: &Path, file: &Metadata) -> Option<Sha256> {
		let (saved, hash) = self.0.lock().unwrap().pop(path)?;
		(saved.dev() == file.dev()
			&& saved.ino() == file.ino()
			&& saved.len() == file.len()
			&& saved.mtime() == file.mtime()
			&& saved.mtime_nsec() == file.mtime_nsec()
			&& saved.ctime() == file.ctime()
			&& saved.ctime_nsec() == file.ctime_nsec())
		.then_some(hash)
	}
}

async fn hash_prefix(file: &mut File, mut length: u64) -> Result<Sha256> {
	let mut hash = Sha256::new();
	let mut buf = vec![0; 128 * 1024];
	while length > 0 {
		let n = length.min(buf.len() as u64) as usize;
		file.read_exact(&mut buf[..n]).await?;
		hash.update(&buf[..n]);
		length -= n as u64;
	}
	Ok(hash)
}

pub(super) async fn download(
	store: &Store,
	repo: &str,
	hash: &str,
	req: Request,
) -> Result<Response> {
	if !store.linked(repo, hash).await? {
		return Err(fail(
			StatusCode::NOT_FOUND,
			"BLOB_UNKNOWN",
			"Объект не найден",
		));
	}
	let file = match File::open(store.blob_path(hash)).await {
		Ok(file) => file,
		Err(e) if e.kind() == ErrorKind::NotFound && !store.linked(repo, hash).await? => {
			return Err(fail(
				StatusCode::NOT_FOUND,
				"BLOB_UNKNOWN",
				"Объект не найден",
			));
		}
		Err(e) => return Err(e.into()),
	};
	let mut response = objects::download(file, req).await?;
	if response.status().is_success() {
		response
			.headers_mut()
			.insert("docker-content-digest", hash.parse().unwrap());
	}
	Ok(response)
}

fn invalid_digest() -> Error {
	fail(
		StatusCode::BAD_REQUEST,
		"DIGEST_INVALID",
		"Неверный digest объекта",
	)
}

fn upload_status(repo: &str, id: Uuid, offset: u64, status: StatusCode) -> Response {
	(
		status,
		[
			("location", format!("/v2/{repo}/blobs/uploads/{id}")),
			("docker-upload-uuid", id.to_string()),
			("range", format!("0-{}", offset.saturating_sub(1))),
		],
	)
		.into_response()
}

fn unknown_upload() -> Error {
	fail(
		StatusCode::NOT_FOUND,
		"BLOB_UPLOAD_UNKNOWN",
		"Сессия загрузки не найдена",
	)
}

pub(super) async fn upload(
	app: &App,
	repo: &str,
	reference: &str,
	req: Request,
) -> Result<Response> {
	let store = &app.store;
	let new = reference.is_empty();
	let method = req.method().clone();
	if (new && method != Method::POST)
		|| (!new
			&& !matches!(
				method,
				Method::PATCH | Method::PUT | Method::GET | Method::DELETE
			)) {
		return Err(fail(
			StatusCode::METHOD_NOT_ALLOWED,
			"UNSUPPORTED",
			"Метод не поддерживается",
		));
	}
	if new
		&& let (Some(source), Some(hash)) = (parameter(&req, "from")?, parameter(&req, "mount")?)
		&& repository(&source)
		&& digest(&hash)
		&& app
			.auth
			.authorize(req.headers(), Some((&source, "pull")))
			.is_ok()
		&& store.linked(&source, &hash).await?
	{
		let size = fs::metadata(store.blob_path(&hash)).await?.len();
		store.link_blob(repo, &hash, size).await?;
		return Ok(created(format!("/v2/{repo}/blobs/{hash}"), &hash));
	}
	let expected = parameter(&req, "digest")?;
	if (method == Method::PUT && expected.is_none())
		|| expected
			.as_deref()
			.is_some_and(|h| !digest(h) || !matches!(method, Method::POST | Method::PUT))
	{
		return Err(invalid_digest());
	}
	let id = if new {
		Uuid::new_v4()
	} else {
		Uuid::parse_str(reference).map_err(|_| unknown_upload())?
	};
	let path = store.upload_path(repo, id);
	let raw = File::options()
		.read(true)
		.append(true)
		.create_new(new)
		.open(&path)
		.await
		.map_err(|err| {
			if err.kind() == ErrorKind::NotFound {
				unknown_upload()
			} else {
				err.into()
			}
		})?
		.into_std()
		.await;
	if raw.try_lock().is_err() {
		return Err(fail(
			StatusCode::CONFLICT,
			"BLOB_UPLOAD_INVALID",
			"Загрузка уже обрабатывается",
		));
	}
	if !fs::try_exists(&path).await? {
		return Err(unknown_upload());
	}
	if method == Method::DELETE {
		app.upload_hashes.0.lock().unwrap().pop(&path);
		fs::remove_file(path).await?;
		return Ok(StatusCode::NO_CONTENT.into_response());
	}
	let mut file = File::from_std(raw);
	let metadata = file.metadata().await?;
	let offset = metadata.len();
	if method == Method::GET {
		return Ok(upload_status(repo, id, offset, StatusCode::NO_CONTENT));
	}
	let incorrect_range = || {
		Error(Box::new(upload_status(
			repo,
			id,
			offset,
			StatusCode::RANGE_NOT_SATISFIABLE,
		)))
	};
	let mut expected_end = None;
	if let Some(value) = req.headers().get(header::CONTENT_RANGE) {
		let (start, end) = value
			.to_str()
			.ok()
			.and_then(|v| v.split_once('-'))
			.ok_or_else(incorrect_range)?;
		if start.parse::<u64>().ok() != Some(offset) {
			return Err(incorrect_range());
		}
		let end = end
			.parse::<u64>()
			.ok()
			.filter(|v| *v >= offset)
			.and_then(|v| v.checked_add(1))
			.ok_or_else(incorrect_range)?;
		expected_end = Some(end);
	}
	// После перезапуска или вытеснения читаем префикс один раз, только на завершающем PUT.
	let mut sha256 = if offset == 0 {
		Some(Sha256::new())
	} else if let Some(hash) = app.upload_hashes.take(&path, &metadata) {
		Some(hash)
	} else if expected.is_some() {
		Some(hash_prefix(&mut file, offset).await?)
	} else {
		None
	};
	let written = objects::append(&mut file, req.into_body(), offset, |chunk| {
		if let Some(hash) = &mut sha256 {
			hash.update(chunk);
		}
	})
	.await;
	let size = match written {
		Ok(n) => n,
		Err(err) => {
			// Сохраняем подтверждённые части при нехватке места или обрыве запроса.
			if new {
				fs::remove_file(&path).await?;
			} else {
				file.set_len(offset).await?;
			}
			return Err(err);
		}
	};
	if expected_end.is_some_and(|end| end != size) {
		file.set_len(offset).await?;
		return Err(incorrect_range());
	}
	let metadata = file.metadata().await?;
	if metadata.len() != size {
		return Err(anyhow::anyhow!("Размер временного файла изменился при загрузке").into());
	}
	let Some(hash) = expected else {
		if size > 0
			&& let Some(state) = sha256
		{
			app.upload_hashes
				.0
				.lock()
				.unwrap()
				.put(path, (metadata, state));
		}
		return Ok(upload_status(repo, id, size, StatusCode::ACCEPTED));
	};
	if sha256.is_none_or(|state| objects::checksum(state) != hash) {
		fs::remove_file(path).await?;
		return Err(invalid_digest());
	}
	file.sync_all().await?;
	let destination = store.blob_path(&hash);
	tokio::task::spawn_blocking(move || crate::storage::place_blob(&path, &destination))
		.await
		.map_err(anyhow::Error::from)??;
	store.link_blob(repo, &hash, size).await?;
	Ok(created(format!("/v2/{repo}/blobs/{hash}"), &hash))
}
