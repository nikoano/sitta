use super::{Result, created, digest, fail};
use crate::storage::{Manifest, Reference, Referrer, Store};
use anyhow::{bail, ensure};
use axum::{
	body::{Body, to_bytes},
	extract::Request,
	http::{Method, StatusCode, header},
	response::Response,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const LIMIT: usize = 8 * 1024 * 1024;
const OCI_IMAGE: &str = "application/vnd.oci.image.manifest.v1+json";
const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
const DOCKER_IMAGE: &str = "application/vnd.docker.distribution.manifest.v2+json";
const DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Document {
	schema_version: u32,
	media_type: Option<String>,
	config: Option<Descriptor>,
	layers: Option<Vec<Descriptor>>,
	manifests: Option<Vec<Descriptor>>,
	subject: Option<Descriptor>,
	artifact_type: Option<String>,
	annotations: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Descriptor {
	media_type: String,
	digest: String,
	size: u64,
}

fn invalid() -> super::Error {
	fail(
		StatusCode::BAD_REQUEST,
		"MANIFEST_INVALID",
		"Некорректный манифест",
	)
}

impl Descriptor {
	fn reference(self, manifest: bool) -> anyhow::Result<Reference> {
		ensure!(
			digest(&self.digest) && self.media_type.contains('/') && self.size <= i64::MAX as u64,
			"Некорректный дескриптор"
		);
		Ok(Reference {
			digest: self.digest,
			size: self.size,
			manifest,
		})
	}
}

fn references(media: &str, body: &[u8]) -> anyhow::Result<(Vec<Reference>, Option<Referrer>)> {
	parse_document(media, serde_json::from_slice(body)?)
}

fn parse_document(
	media: &str,
	doc: Document,
) -> anyhow::Result<(Vec<Reference>, Option<Referrer>)> {
	ensure!(
		doc.schema_version == 2 && doc.media_type.as_deref().is_none_or(|t| t == media),
		"Неверная версия или тип манифеста"
	);
	let referrer = if let Some(subject) = doc.subject {
		// OCI разрешает загружать подпись раньше подписанного образа.
		Some(Referrer {
			subject: subject.reference(true)?.digest,
			artifact_type: doc
				.artifact_type
				.filter(|t| !t.is_empty())
				.or_else(|| doc.config.as_ref().map(|config| config.media_type.clone())),
			annotations: doc.annotations,
		})
	} else {
		None
	};
	let refs = match (media, doc.config, doc.layers, doc.manifests) {
		(OCI_IMAGE | DOCKER_IMAGE, Some(config), Some(layers), None) => std::iter::once(config)
			.chain(layers)
			.map(|d| d.reference(false))
			.collect::<anyhow::Result<_>>()?,
		(OCI_INDEX | DOCKER_LIST, None, None, Some(children)) => children
			.into_iter()
			.map(|d| d.reference(true))
			.collect::<anyhow::Result<_>>()?,
		_ => bail!("Структура манифеста не соответствует его типу"),
	};
	Ok((refs, referrer))
}

pub(crate) fn referrer(media: &str, body: &[u8]) -> anyhow::Result<Option<Referrer>> {
	Ok(stored_references(media, body)?.1)
}

pub(crate) fn stored_references(
	media: &str,
	body: &[u8],
) -> anyhow::Result<(Vec<Reference>, Option<Referrer>)> {
	// Версия 0.1.0 принимала и нестроковые метаданные. Для индекса нужны только
	// строки OCI, при этом исходные байты манифеста должны сохраниться.
	let doc = match serde_json::from_slice::<Document>(body) {
		Ok(doc) => doc,
		Err(_) => {
			let mut value: serde_json::Value = serde_json::from_slice(body)?;
			if let Some(fields) = value.as_object_mut() {
				if !fields.get("artifactType").is_some_and(|v| v.is_string()) {
					fields.remove("artifactType");
				}
				if let Some(map) = fields
					.get_mut("annotations")
					.and_then(|v| v.as_object_mut())
				{
					map.retain(|_, v| v.is_string());
				} else {
					fields.remove("annotations");
				}
			}
			serde_json::from_value(value)?
		}
	};
	parse_document(media, doc)
}

pub(super) async fn handle(
	store: &Store,
	repo: &str,
	reference: &str,
	req: Request,
) -> Result<Response> {
	if req.method() != Method::PUT {
		let value = store.manifest(repo, reference).await?.ok_or_else(|| {
			fail(
				StatusCode::NOT_FOUND,
				"MANIFEST_UNKNOWN",
				"Манифест не найден",
			)
		})?;
		let response = Response::builder()
			.header(header::CONTENT_TYPE, value.media_type)
			.header(header::CONTENT_LENGTH, value.body.len())
			.header("Docker-Content-Digest", value.digest);
		let body = if req.method() == Method::HEAD {
			Body::empty()
		} else {
			Body::from(value.body)
		};
		return Ok(response.body(body).map_err(anyhow::Error::from)?);
	}

	let (parts, body) = req.into_parts();
	let media = parts
		.headers
		.get(header::CONTENT_TYPE)
		.and_then(|v| v.to_str().ok())
		.and_then(|v| v.split(';').next())
		.map(str::trim)
		.ok_or_else(invalid)?;
	if !matches!(media, OCI_IMAGE | OCI_INDEX | DOCKER_IMAGE | DOCKER_LIST) {
		return Err(fail(
			StatusCode::UNSUPPORTED_MEDIA_TYPE,
			"MANIFEST_INVALID",
			"Тип манифеста не поддерживается",
		));
	}
	let body = super::read_timeout(to_bytes(body, LIMIT))
		.await?
		.map_err(|_| {
			fail(
				StatusCode::PAYLOAD_TOO_LARGE,
				"MANIFEST_INVALID",
				"Размер манифеста превышает 8 МиБ",
			)
		})?;
	let sha = format!("sha256:{}", hex::encode(Sha256::digest(&body)));
	let tag = if digest(reference) {
		if reference != sha {
			return Err(fail(
				StatusCode::BAD_REQUEST,
				"DIGEST_INVALID",
				"Digest манифеста не совпадает",
			));
		}
		None
	} else {
		Some(reference)
	};
	let (refs, referrer) = references(media, &body).map_err(|_| invalid())?;
	let mut response = created(format!("/v2/{repo}/manifests/{sha}"), &sha);
	if let Some(link) = &referrer {
		response
			.headers_mut()
			.insert("oci-subject", link.subject.parse().map_err(|_| invalid())?);
	}
	let value = Manifest {
		digest: sha,
		media_type: media.to_owned(),
		body: body.to_vec(),
	};
	if !store.publish(repo, tag, value, refs, referrer).await? {
		return Err(fail(
			StatusCode::BAD_REQUEST,
			"MANIFEST_BLOB_UNKNOWN",
			"Зависимость не найдена или её размер не совпадает",
		));
	}
	Ok(response)
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	fn descriptor() -> serde_json::Value {
		json!({"mediaType": "application/octet-stream", "digest": format!("sha256:{}", "a".repeat(64)), "size": 6})
	}

	#[test]
	fn image_and_index_dependencies() {
		for media in [OCI_IMAGE, DOCKER_IMAGE] {
			let doc = json!({"schemaVersion": 2, "mediaType": media, "config": descriptor(), "layers": [descriptor()]});
			let (refs, link) = references(media, doc.to_string().as_bytes()).unwrap();
			assert!(link.is_none());
			assert_eq!(refs.len(), 2);
			assert!(refs.iter().all(|r| !r.manifest && r.size == 6));
		}
		for media in [OCI_INDEX, DOCKER_LIST] {
			let mut child = descriptor();
			child["mediaType"] = json!(OCI_IMAGE);
			let doc = json!({"schemaVersion": 2, "manifests": [child], "subject": descriptor()});
			let (refs, link) = references(media, doc.to_string().as_bytes()).unwrap();
			assert!(link.unwrap().artifact_type.is_none());
			assert_eq!(refs.len(), 1);
			assert!(refs[0].manifest);
		}
	}

	#[test]
	fn referrer_artifact_type_and_annotations() {
		let subject = descriptor();
		for (media, mut doc, fallback) in [
			(
				OCI_IMAGE,
				json!({"config": descriptor(), "layers": []}),
				Some("application/octet-stream"),
			),
			(OCI_INDEX, json!({"manifests": []}), None),
		] {
			doc["schemaVersion"] = json!(2);
			doc["subject"] = subject.clone();
			doc["annotations"] = json!({"org.example.name": "подпись", "org.example.version": "1"});
			for (artifact, expected) in [
				(None, fallback),
				(Some(""), fallback),
				(Some("application/example"), Some("application/example")),
			] {
				if let Some(value) = artifact {
					doc["artifactType"] = json!(value);
				}
				let link = referrer(media, doc.to_string().as_bytes())
					.unwrap()
					.unwrap();
				assert_eq!(link.subject, subject["digest"].as_str().unwrap());
				assert_eq!(link.artifact_type.as_deref(), expected);
				assert_eq!(json!(link.annotations), doc["annotations"]);
			}
			doc["subject"]["digest"] = json!("sha256:bad");
			assert!(referrer(media, doc.to_string().as_bytes()).is_err());
		}
	}

	#[test]
	fn legacy_annotations_do_not_prevent_upgrade() {
		let body = json!({"schemaVersion": 2, "manifests": [], "subject": descriptor(),
			"annotations": {"test": 1, "other": "abc"}, "artifactType": false})
		.to_string();
		assert!(references(OCI_INDEX, body.as_bytes()).is_err());
		let link = referrer(OCI_INDEX, body.as_bytes()).unwrap().unwrap();
		assert!(link.artifact_type.is_none());
		assert_eq!(json!(link.annotations), json!({"other": "abc"}));
	}

	#[tokio::test]
	async fn subject_can_arrive_after_referrer() {
		let dir = tempfile::tempdir().unwrap();
		let store = Store::open(dir.path()).unwrap();
		let subject = descriptor();
		let body = json!({"schemaVersion": 2, "manifests": [], "subject": subject}).to_string();
		let req = axum::http::Request::put("/")
			.header(header::CONTENT_TYPE, OCI_INDEX)
			.body(Body::from(body))
			.unwrap();
		let res = handle(&store, "repo", "signature", req)
			.await
			.unwrap_or_else(|e| *e.0);
		assert_eq!(res.status(), StatusCode::CREATED);
		assert_eq!(
			res.headers()["oci-subject"],
			subject["digest"].as_str().unwrap()
		);
	}

	#[test]
	fn invalid_document_or_descriptor() {
		let doc = json!({"schemaVersion": 2, "mediaType": OCI_IMAGE, "config": descriptor(), "layers": []});
		assert!(references(DOCKER_IMAGE, doc.to_string().as_bytes()).is_err());
		for (path, value) in [
			("/schemaVersion", json!(1)),
			("/config/size", json!(-1)),
			("/config/digest", json!("sha256:bad")),
			("/config/mediaType", json!(null)),
			("/layers", json!({})),
			("/config", json!(null)),
		] {
			let mut invalid = doc.clone();
			*invalid.pointer_mut(path).unwrap() = value;
			assert!(
				references(OCI_IMAGE, invalid.to_string().as_bytes()).is_err(),
				"{path}"
			);
		}
	}

	#[tokio::test]
	async fn publish_checks_digest_and_dependencies_before_moving_tag() {
		let dir = tempfile::tempdir().unwrap();
		let store = Store::open(dir.path()).unwrap();
		let put = |body: String| {
			axum::http::Request::put("/")
				.header(header::CONTENT_TYPE, OCI_INDEX)
				.body(Body::from(body))
				.unwrap()
		};
		let body = json!({"schemaVersion": 2, "manifests": []}).to_string();
		let sha = format!("sha256:{}", hex::encode(Sha256::digest(&body)));
		let wrong = format!("sha256:{}", "0".repeat(64));
		assert!(
			handle(&store, "repo", &wrong, put(body.clone()))
				.await
				.is_err()
		);
		assert!(store.manifest("repo", &sha).await.unwrap().is_none());
		let res = handle(&store, "repo", &sha, put(body.clone()))
			.await
			.unwrap_or_else(|e| *e.0);
		assert_eq!(res.status(), StatusCode::CREATED);
		assert!(!res.headers().contains_key("oci-subject"));
		let index = |size| {
			json!({"schemaVersion": 2, "manifests": [
				{"digest": sha, "mediaType": OCI_INDEX, "size": size}
			]})
			.to_string()
		};
		let valid = index(body.len());
		assert!(
			handle(&store, "other", "tag", put(valid.clone()))
				.await
				.is_err()
		);
		assert!(
			handle(&store, "repo", "tag", put(valid.clone()))
				.await
				.is_ok()
		);
		assert!(handle(&store, "repo", "tag", put(index(0))).await.is_err());
		assert_eq!(
			store.manifest("repo", "tag").await.unwrap().unwrap().body,
			valid.as_bytes()
		);
	}
}
