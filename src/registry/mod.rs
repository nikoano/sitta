mod blobs;
mod files;
mod manifests;
pub(crate) mod maven;
mod npm;
mod objects;
mod pypi;
pub(crate) use blobs::UploadHashes;
pub(crate) use files::valid_path;
pub(crate) use manifests::{referrer, stored_references as references};
pub(crate) use npm::valid_name as npm_name;
pub(crate) use pypi::project_name;

use crate::{App, config::Registries};
use axum::{
	Json, Router,
	extract::{Request, State},
	http::{Method, StatusCode, header},
	response::{IntoResponse, Response},
	routing::get,
};
use regex::Regex;
use serde_json::json;
use std::sync::{Arc, LazyLock};
use url::form_urlencoded;

type Result<T> = std::result::Result<T, Error>;

struct Error(Box<Response>);

impl From<anyhow::Error> for Error {
	fn from(err: anyhow::Error) -> Self {
		let full = err.downcast_ref::<std::io::Error>().is_some_and(|io| {
			matches!(
				io.kind(),
				std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
			)
		}) || err
			.downcast_ref::<rusqlite::Error>()
			.and_then(|db| db.sqlite_error_code())
			== Some(rusqlite::ErrorCode::DiskFull);
		if full {
			return fail(
				StatusCode::INSUFFICIENT_STORAGE,
				"UNKNOWN",
				"Недостаточно места в хранилище",
			);
		}
		tracing::error!(error = ?err, "Ошибка обработки запроса");
		fail(
			StatusCode::INTERNAL_SERVER_ERROR,
			"UNKNOWN",
			"Внутренняя ошибка реестра",
		)
	}
}

impl From<std::io::Error> for Error {
	fn from(err: std::io::Error) -> Self {
		anyhow::Error::from(err).into()
	}
}

async fn read_timeout<T>(read: impl Future<Output = T>) -> Result<T> {
	tokio::time::timeout(std::time::Duration::from_secs(60), read)
		.await
		.map_err(|_| {
			fail(
				StatusCode::REQUEST_TIMEOUT,
				"UNKNOWN",
				"Истекло время ожидания данных",
			)
		})
}

fn fail(status: StatusCode, code: &'static str, message: &'static str) -> Error {
	Error(Box::new(
		(
			status,
			Json(json!({"errors":[{"code":code,"message":message}]})),
		)
			.into_response(),
	))
}

fn created(path: String, digest: &str) -> Response {
	(
		StatusCode::CREATED,
		[
			("location", path.as_str()),
			("docker-content-digest", digest),
		],
	)
		.into_response()
}

pub(crate) fn repository(name: &str) -> bool {
	static NAME: LazyLock<Regex> =
		LazyLock::new(|| Regex::new(r"^[a-z0-9]+(?:(?:[._/]|__|-+)[a-z0-9]+)*$").unwrap());
	name.len() <= 255 && NAME.is_match(name)
}

pub(crate) fn tag(name: &str) -> bool {
	static TAG: LazyLock<Regex> =
		LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,127}$").unwrap());
	TAG.is_match(name)
}

fn digest(value: &str) -> bool {
	value.strip_prefix("sha256:").is_some_and(|hex| {
		hex.len() == 64
			&& hex
				.bytes()
				.all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
	})
}

fn parameter(req: &Request, key: &str) -> Result<Option<String>> {
	let mut values = form_urlencoded::parse(req.uri().query().unwrap_or("").as_bytes())
		.filter(|(k, _)| k == key);
	let value = values.next().map(|(_, v)| v.into_owned());
	if values.next().is_some() {
		return Err(fail(
			StatusCode::BAD_REQUEST,
			"UNSUPPORTED",
			"Параметр задан несколько раз",
		));
	}
	Ok(value)
}

pub fn router(app: Arc<App>, registries: Registries) -> Router {
	let mut router = Router::new();
	if registries.oci {
		router = router
			.route("/auth", get(token).post(token))
			.route("/v2", axum::routing::any(dispatch))
			.route("/v2/", axum::routing::any(dispatch))
			.route("/v2/{*path}", axum::routing::any(dispatch));
	}
	if registries.generic {
		router = router.route("/generic/{*path}", axum::routing::any(files::generic));
	}
	if registries.maven {
		router = router
			.route("/maven/releases/{*path}", axum::routing::any(files::maven))
			.route("/maven/snapshots/{*path}", axum::routing::any(files::maven));
	}
	if registries.npm {
		router = router
			.route("/npm", axum::routing::any(npm::dispatch))
			.route("/npm/", axum::routing::any(npm::dispatch))
			.route("/npm/{*path}", axum::routing::any(npm::dispatch));
	}
	if registries.pypi {
		router = router
			.route("/pypi", axum::routing::any(pypi::dispatch))
			.route("/pypi/", axum::routing::any(pypi::dispatch))
			.route("/pypi/{*path}", axum::routing::any(pypi::dispatch));
	}
	router.with_state(app)
}

async fn token(State(app): State<Arc<App>>, req: Request) -> Response {
	app.auth.token(req).await
}

async fn dispatch(State(app): State<Arc<App>>, req: Request) -> Response {
	let mut response = handle(&app, req).await.unwrap_or_else(|e| *e.0);
	response.headers_mut().insert(
		"docker-distribution-api-version",
		"registry/2.0".parse().unwrap(),
	);
	response
		.headers_mut()
		.insert("x-content-type-options", "nosniff".parse().unwrap());
	response
}

async fn handle(app: &Arc<App>, req: Request) -> Result<Response> {
	let uri = req.uri().clone();
	let path = uri.path().strip_prefix("/v2/").unwrap_or("");
	let reading = matches!(*req.method(), Method::GET | Method::HEAD);
	if path.is_empty() && reading {
		app.auth.authorize(req.headers(), None).map_err(Error)?;
		return Ok(Json(json!({})).into_response());
	}
	let unknown = || fail(StatusCode::NOT_FOUND, "NAME_UNKNOWN", "Неизвестный путь");
	let (prefix, reference) = path.rsplit_once('/').ok_or_else(unknown)?;
	let (repo, kind) = if let Some(repo) = prefix.strip_suffix("/blobs/uploads") {
		(repo, "blobs/uploads")
	} else {
		prefix.rsplit_once('/').ok_or_else(unknown)?
	};
	if !repository(repo) {
		return Err(fail(
			StatusCode::BAD_REQUEST,
			"NAME_INVALID",
			"Недопустимое имя репозитория",
		));
	}
	let action = if reading && kind != "blobs/uploads" {
		"pull"
	} else {
		"push"
	};
	app.auth
		.authorize(req.headers(), Some((repo, action)))
		.map_err(Error)?;
	if action == "push" {
		let state = app.clone();
		let (kind, repo, reference) = (kind.to_owned(), repo.to_owned(), reference.to_owned());
		return with_write(app, async move {
			process(&state, &kind, &repo, &reference, req).await
		})
		.await;
	}
	process(app, kind, repo, reference, req).await
}

async fn with_write(
	app: &App,
	operation: impl Future<Output = Result<Response>> + Send + 'static,
) -> Result<Response> {
	let guard = app.writes.clone().try_read_owned().map_err(|_| {
		fail(
			StatusCode::SERVICE_UNAVAILABLE,
			"UNAVAILABLE",
			"Идёт очистка хранилища",
		)
	})?;
	// Блокировка сохраняется до завершения записи даже при разрыве HTTP-соединения.
	tokio::spawn(async move {
		let _guard = guard;
		operation.await
	})
	.await
	.map_err(anyhow::Error::from)?
}

async fn process(
	app: &App,
	kind: &str,
	repo: &str,
	reference: &str,
	req: Request,
) -> Result<Response> {
	let reading = matches!(*req.method(), Method::GET | Method::HEAD);
	match kind {
		"manifests" if reading || req.method() == Method::PUT => {
			if !reading && !tag(reference) && !digest(reference) {
				return Err(fail(
					StatusCode::BAD_REQUEST,
					"DIGEST_INVALID",
					"Недопустимый тег или digest",
				));
			}
			manifests::handle(&app.store, repo, reference, req).await
		}
		"blobs" if reading && digest(reference) => {
			blobs::download(&app.store, repo, reference, req).await
		}
		"blobs/uploads" => blobs::upload(app, repo, reference, req).await,
		"tags" if reading && reference == "list" => {
			let last = parameter(&req, "last")?.unwrap_or_default();
			let limit = page_size(&req)?;
			let mut tags = app.store.tags(repo, last, limit + 1).await?;
			let more = limit > 0 && tags.len() > limit as usize;
			tags.truncate(limit as usize);
			let mut res = Json(json!({"name":repo,"tags":tags})).into_response();
			if more {
				let last = tags.last().unwrap();
				let link = format!(r#"</v2/{repo}/tags/list?n={limit}&last={last}>; rel="next""#);
				res.headers_mut()
					.insert(header::LINK, link.parse().unwrap());
			}
			Ok(res)
		}
		"referrers" if reading => list_referrers(app, repo, reference, req).await,
		_ => Err(fail(
			StatusCode::METHOD_NOT_ALLOWED,
			"UNSUPPORTED",
			"Операция не поддерживается",
		)),
	}
}

fn page_size(req: &Request) -> Result<u32> {
	Ok(parameter(req, "n")?
		.map(|value| value.parse::<u32>())
		.transpose()
		.map_err(|_| {
			fail(
				StatusCode::BAD_REQUEST,
				"PAGINATION_NUMBER_INVALID",
				"Ожидается неотрицательное n",
			)
		})?
		.unwrap_or(1000)
		.min(1000))
}

async fn list_referrers(app: &App, repo: &str, subject: &str, req: Request) -> Result<Response> {
	const INDEX: &str = "application/vnd.oci.image.index.v1+json";
	let last = parameter(&req, "last")?.unwrap_or_default();
	if !digest(subject) || (!last.is_empty() && !digest(&last)) {
		return Err(fail(
			StatusCode::BAD_REQUEST,
			"DIGEST_INVALID",
			"Недопустимый digest",
		));
	}
	let filter = parameter(&req, "artifactType")?;
	let limit = page_size(&req)?;
	if limit == 0 {
		return Err(fail(
			StatusCode::BAD_REQUEST,
			"PAGINATION_NUMBER_INVALID",
			"Для списка ссылок требуется положительное n",
		));
	}
	let (entries, more) = app
		.store
		.referrers(repo, subject, filter.clone(), last, limit)
		.await?;
	let mut response = Response::builder().header(header::CONTENT_TYPE, INDEX);
	if filter.is_some() {
		response = response.header("oci-filters-applied", "artifactType");
	}
	if more && let Some(entry) = entries.last() {
		let mut query = form_urlencoded::Serializer::new(String::new());
		query
			.append_pair("n", &limit.to_string())
			.append_pair("last", &entry.digest);
		if let Some(filter) = filter {
			query.append_pair("artifactType", &filter);
		}
		let link = format!(
			r#"</v2/{repo}/referrers/{subject}?{}>; rel="next""#,
			query.finish()
		);
		response = response.header(header::LINK, link);
	}
	#[derive(serde::Serialize)]
	#[serde(rename_all = "camelCase")]
	struct Index {
		schema_version: u32,
		media_type: &'static str,
		manifests: Vec<crate::storage::ReferrerDescriptor>,
	}
	let body = serde_json::to_vec(&Index {
		schema_version: 2,
		media_type: INDEX,
		manifests: entries,
	})
	.map_err(anyhow::Error::from)?;
	Ok(response
		.body(axum::body::Body::from(body))
		.map_err(anyhow::Error::from)?)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn sqlite_disk_full_returns_insufficient_storage() {
		let err = rusqlite::Error::SqliteFailure(
			rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
			None,
		);
		let response = Error::from(anyhow::Error::from(err).context("Запись метаданных"));
		assert_eq!(response.0.status(), StatusCode::INSUFFICIENT_STORAGE);
	}

	#[test]
	fn validate_identifiers() {
		for bad in [
			"/test",
			"repo/..",
			"repo//sub",
			"a%2fb",
			"a:b",
			"a\nb",
			"team/_app",
			"Test",
		] {
			assert!(!repository(bad));
		}
		assert!(repository("team/sub-group/app__name.v2"));
		assert!(tag("_Release-1.0"));
		assert!(!tag(".."));
		assert!(!tag("a/b"));
		assert!(digest(&format!("sha256:{}", "a".repeat(64))));
		assert!(!digest(&format!("sha256:{}", "/".repeat(64))));
	}
}
