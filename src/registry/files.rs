use super::{Error, Result, fail, maven, objects, parameter, with_write};
use crate::{
	App,
	config::Role,
	storage::{FileRegistry, FileUpload, Publication, Store},
};
use axum::{
	extract::{Request, State},
	http::{Method, StatusCode, header},
	response::{IntoResponse, Response},
};
use percent_encoding::percent_decode_str;
use sha2::{Digest, Sha256};
use std::{io::ErrorKind, sync::Arc};
use tokio::fs::File;

const CHECKSUM: &str = "x-checksum-sha256";

fn invalid_path() -> Error {
	fail(
		StatusCode::BAD_REQUEST,
		"INVALID_PATH",
		"Недопустимый путь к файлу",
	)
}

pub(super) fn file_path(raw: &str) -> Result<String> {
	for part in raw.split('%').skip(1) {
		let code = part.get(..2).ok_or_else(invalid_path)?;
		if !code.bytes().all(|b| b.is_ascii_hexdigit()) || code.eq_ignore_ascii_case("2f") {
			return Err(invalid_path());
		}
	}
	let path = percent_decode_str(raw)
		.decode_utf8()
		.map_err(|_| invalid_path())?;
	if !valid_path(&path) {
		return Err(invalid_path());
	}
	Ok(path.into_owned())
}

pub(crate) fn valid_path(path: &str) -> bool {
	path.len() <= 4096
		&& !path.contains('\\')
		&& !path.chars().any(char::is_control)
		&& !path.split('/').any(|name| matches!(name, "" | "." | ".."))
}

pub(super) async fn generic(State(app): State<Arc<App>>, req: Request) -> Response {
	dispatch(&app, FileRegistry::Generic, req).await
}

pub(super) async fn maven(State(app): State<Arc<App>>, req: Request) -> Response {
	dispatch(&app, FileRegistry::Maven, req).await
}

async fn dispatch(app: &App, registry: FileRegistry, req: Request) -> Response {
	let mut response = handle(app, registry, req).await.unwrap_or_else(|e| *e.0);
	response
		.headers_mut()
		.insert("x-content-type-options", "nosniff".parse().unwrap());
	response
}

async fn handle(app: &App, registry: FileRegistry, req: Request) -> Result<Response> {
	let role = app
		.auth
		.authenticate_basic(req.headers())
		.await
		.map_err(|r| Error(Box::new(r)))?;
	let path = file_path(
		req.uri()
			.path()
			.splitn(3, '/')
			.nth(2)
			.ok_or_else(invalid_path)?,
	)?;
	let store = app.store.clone();
	let sums = registry == FileRegistry::Maven && maven::is_checksum(&path);
	match *req.method() {
		Method::GET | Method::HEAD if sums => maven::checksum_request(&store, &path, req).await,
		Method::GET | Method::HEAD => download(&store, registry, path, req).await,
		Method::PUT if matches!(role, Role::Admin | Role::Writer) => {
			with_write(app, async move {
				if req.headers().contains_key(header::CONTENT_RANGE) {
					return Err(fail(
						StatusCode::BAD_REQUEST,
						"UNSUPPORTED",
						"PUT принимает только целый файл",
					));
				}
				if sums {
					return maven::checksum_request(&store, &path, req).await;
				}
				let overwrite = if registry == FileRegistry::Maven {
					maven::overwrite(&path)?
				} else {
					generic_overwrite(&req)?
				};
				upload(&store, registry, path, overwrite, req).await
			})
			.await
		}
		Method::DELETE if registry == FileRegistry::Generic => {
			if role != Role::Admin {
				return Err(denied());
			}
			with_write(app, async move {
				if !store.delete_generic_file(path).await? {
					return Err(not_found());
				}
				Ok(StatusCode::NO_CONTENT.into_response())
			})
			.await
		}
		Method::PUT => Err(denied()),
		_ => Ok((
			StatusCode::METHOD_NOT_ALLOWED,
			[(
				header::ALLOW,
				if registry == FileRegistry::Generic {
					"GET, HEAD, PUT, DELETE"
				} else {
					"GET, HEAD, PUT"
				},
			)],
		)
			.into_response()),
	}
}

fn denied() -> Error {
	fail(StatusCode::FORBIDDEN, "DENIED", "Недостаточно прав")
}

pub(super) fn not_found() -> Error {
	fail(StatusCode::NOT_FOUND, "FILE_UNKNOWN", "Файл не найден")
}

fn headers(response: &mut Response, digest: &str) {
	response
		.headers_mut()
		.insert(header::ETAG, format!("\"{digest}\"").parse().unwrap());
	response
		.headers_mut()
		.insert(CHECKSUM, digest["sha256:".len()..].parse().unwrap());
}

pub(super) async fn download(
	store: &Store,
	registry: FileRegistry,
	path: String,
	mut req: Request,
) -> Result<Response> {
	let digest = store
		.file_digest(registry, path.clone())
		.await?
		.ok_or_else(not_found)?;
	if !super::digest(&digest) {
		return Err(anyhow::anyhow!("Неверный digest файла в хранилище").into());
	}
	let file = match File::open(store.blob_path(&digest)).await {
		Ok(file) => file,
		Err(err)
			if err.kind() == ErrorKind::NotFound
				&& store.file_digest(registry, path).await?.as_ref() != Some(&digest) =>
		{
			return Err(not_found());
		}
		Err(err) => return Err(err.into()),
	};
	if let Some(value) = req.headers().get(header::IF_RANGE)
		&& *value != format!("\"{digest}\"")
	{
		req.headers_mut().remove(header::RANGE);
	}
	let mut response = objects::download(file, req).await?;
	headers(&mut response, &digest);
	Ok(response)
}

fn generic_overwrite(req: &Request) -> Result<bool> {
	Ok(match parameter(req, "overwrite")?.as_deref() {
		Some("true") => true,
		Some("false") | None => false,
		_ => {
			return Err(fail(
				StatusCode::BAD_REQUEST,
				"INVALID_PARAMETER",
				"overwrite принимает true или false",
			));
		}
	})
}

async fn upload(
	store: &Store,
	registry: FileRegistry,
	path: String,
	overwrite: bool,
	req: Request,
) -> Result<Response> {
	let checksum = req.headers().get(CHECKSUM).cloned();
	if req.headers().get_all(CHECKSUM).iter().count() > 1 {
		return Err(fail(
			StatusCode::BAD_REQUEST,
			"DIGEST_INVALID",
			"Повторный заголовок SHA-256",
		));
	}
	let (temp, mut file) = objects::temporary(store, registry).await?;
	let mut sha256 = Sha256::new();
	let mut sums = (registry == FileRegistry::Maven).then(maven::Checksums::default);
	let size = objects::append(&mut file, req.into_body(), 0, |chunk| {
		sha256.update(chunk);
		if let Some(sums) = &mut sums {
			sums.update(chunk);
		}
	})
	.await?;
	let digest = objects::checksum(sha256);
	if let Some(expected) = checksum
		&& !expected
			.as_bytes()
			.eq_ignore_ascii_case(&digest.as_bytes()["sha256:".len()..])
	{
		return Err(fail(
			StatusCode::BAD_REQUEST,
			"DIGEST_INVALID",
			"SHA-256 не совпадает",
		));
	}
	file.sync_all().await?;
	let status = match store
		.put_file(
			registry,
			path,
			FileUpload {
				temp,
				digest: digest.clone(),
				size,
				maven: sums.map(maven::Checksums::finalize),
			},
			overwrite,
		)
		.await?
	{
		Publication::Created => StatusCode::CREATED,
		Publication::Updated => StatusCode::NO_CONTENT,
		Publication::Conflict => {
			return Err(fail(
				StatusCode::CONFLICT,
				"PATH_CONFLICT",
				"Путь уже занят",
			));
		}
	};
	let mut response = status.into_response();
	headers(&mut response, &digest);
	Ok(response)
}
