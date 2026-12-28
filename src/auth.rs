use crate::config::{Role, User};
use anyhow::{anyhow, ensure};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use axum::{
	Json,
	body::to_bytes,
	extract::Request,
	http::{HeaderMap, Method, StatusCode, header},
	response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use jsonwebtoken::{
	Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode, get_current_timestamp,
};
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Sha256;
use std::{
	collections::HashMap,
	sync::{Arc, Mutex},
	time::{Duration, Instant},
};
use tokio::{sync::Semaphore, time::timeout};
use url::form_urlencoded;

const SERVICE: &str = "registry";
const ISSUER: &str = "sitta";
const TTL: u64 = 900;
const MAX_CHECKS: usize = 4;
const MAX_WAITING: usize = 100;
const QUEUE_TIMEOUT: Duration = Duration::from_secs(5);

const CACHE_TTL: Duration = Duration::from_secs(300);

struct Account {
	hash: String,
	role: Role,
	verified: Mutex<Option<(Instant, [u8; 32])>>,
}

impl Account {
	fn cached(&self, mac: &Hmac<Sha256>) -> bool {
		let mut entry = self.verified.lock().unwrap();
		if let Some((at, tag)) = *entry {
			if at.elapsed() < CACHE_TTL {
				return mac.clone().verify_slice(&tag).is_ok();
			}
			*entry = None;
		}
		false
	}
}

pub(crate) struct Auth {
	realm: String,
	users: HashMap<String, Account>,
	cache_key: [u8; 32],
	signing_key: EncodingKey,
	verification_key: DecodingKey,
	validation: Validation,
	checks: Arc<Semaphore>,
	waiting: Semaphore,
}

#[derive(Serialize, Deserialize)]
struct Claims {
	iss: String,
	aud: String,
	sub: String,
	iat: u64,
	exp: u64,
	access: Vec<Grant>,
}

#[derive(Serialize, Deserialize)]
struct Grant {
	#[serde(rename = "type")]
	kind: String,
	name: String,
	actions: Vec<String>,
}

fn allowed(role: Role, action: &str) -> bool {
	action == "pull" || (action == "push" && matches!(role, Role::Admin | Role::Writer))
}

fn credentials<'a>(headers: &'a HeaderMap, scheme: &str) -> Option<&'a str> {
	let mut values = headers.get_all(header::AUTHORIZATION).iter();
	let (kind, value) = values.next()?.to_str().ok()?.split_once(' ')?;
	(values.next().is_none() && kind.eq_ignore_ascii_case(scheme)).then(|| value.trim_start())
}

fn basic(headers: &HeaderMap) -> Option<(String, String)> {
	let bytes = STANDARD.decode(credentials(headers, "Basic")?).ok()?;
	let text = std::str::from_utf8(&bytes).ok()?;
	let (name, password) = text.split_once(':')?;
	Some((name.to_owned(), password.to_owned()))
}

fn unauthorized() -> Response {
	(
		StatusCode::UNAUTHORIZED,
		[(header::WWW_AUTHENTICATE, r#"Basic realm="Sitta""#)],
		Json(json!({"error":"invalid_grant","error_description":"Неверный логин или пароль"})),
	)
		.into_response()
}

fn grants(scopes: &[String], role: Role) -> Vec<Grant> {
	let mut access = Vec::new();
	for scope in scopes.iter().flat_map(|s| s.split_ascii_whitespace()) {
		let Some((name, actions)) = scope
			.strip_prefix("repository:")
			.and_then(|s| s.split_once(':'))
		else {
			continue;
		};
		let actions: Vec<_> = actions
			.split(',')
			.filter(|a| allowed(role, a))
			.map(str::to_owned)
			.collect();
		if !name.is_empty() && !actions.is_empty() {
			access.push(Grant {
				kind: "repository".into(),
				name: name.into(),
				actions,
			});
		}
	}
	access
}

impl Auth {
	pub(crate) fn new(public_url: &str, users: Vec<User>) -> anyhow::Result<Self> {
		let mut accounts = HashMap::new();
		ensure!(!users.is_empty(), "Нужен хотя бы один пользователь");
		for user in users {
			ensure!(
				!user.name.is_empty() && !user.password.is_empty(),
				"Пустой логин или пароль"
			);
			let salt = SaltString::generate(&mut OsRng);
			let hash = Argon2::default()
				.hash_password(user.password.as_bytes(), &salt)
				.map_err(|e| anyhow!("Не удалось вычислить хеш пароля: {e}"))?
				.to_string();
			ensure!(
				accounts
					.insert(
						user.name,
						Account {
							hash,
							role: user.role,
							verified: Mutex::new(None)
						}
					)
					.is_none(),
				"Повторяется логин"
			);
		}
		let mut key = [0; 32];
		OsRng.fill_bytes(&mut key);
		let mut validation = Validation::new(Algorithm::HS256);
		validation.set_audience(&[SERVICE]);
		validation.set_issuer(&[ISSUER]);
		validation.set_required_spec_claims(&["sub", "exp", "iss", "aud"]);
		validation.leeway = 0;
		Ok(Self {
			realm: format!("{public_url}/auth"),
			users: accounts,
			cache_key: rand::random(),
			signing_key: EncodingKey::from_secret(&key),
			verification_key: DecodingKey::from_secret(&key),
			validation,
			checks: Arc::new(Semaphore::new(MAX_CHECKS)),
			waiting: Semaphore::new(MAX_WAITING),
		})
	}

	async fn verify(&self, name: &str, password: String) -> Result<Role, StatusCode> {
		let account = self.users.get(name);
		let mut mac = Hmac::<Sha256>::new_from_slice(&self.cache_key).unwrap();
		mac.update(name.as_bytes());
		mac.update(&[0]);
		mac.update(password.as_bytes());
		if let Some(account) = account
			&& account.cached(&mac)
		{
			return Ok(account.role);
		}
		let permit = if let Ok(permit) = self.checks.clone().try_acquire_owned() {
			permit
		} else {
			let _place = self
				.waiting
				.try_acquire()
				.map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
			timeout(QUEUE_TIMEOUT, self.checks.clone().acquire_owned())
				.await
				.map_err(|_| StatusCode::TOO_MANY_REQUESTS)?
				.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
		};
		// Другой запрос мог завершить проверку, пока этот ждал в очереди.
		if let Some(account) = account
			&& account.cached(&mac)
		{
			return Ok(account.role);
		}
		// Для неизвестного логина выполняем ту же дорогую проверку.
		let hash = account
			.or_else(|| self.users.values().next())
			.ok_or(StatusCode::UNAUTHORIZED)?
			.hash
			.clone();
		let valid = tokio::task::spawn_blocking(move || {
			let _permit = permit;
			PasswordHash::new(&hash).is_ok_and(|hash| {
				Argon2::default()
					.verify_password(password.as_bytes(), &hash)
					.is_ok()
			})
		})
		.await
		.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
		let account = account.filter(|_| valid).ok_or(StatusCode::UNAUTHORIZED)?;
		let mut entry = account.verified.lock().unwrap();
		if entry.is_none_or(|(at, _)| at.elapsed() >= CACHE_TTL) {
			*entry = Some((Instant::now(), mac.finalize().into_bytes().into()));
		}
		Ok(account.role)
	}

	pub(crate) async fn authenticate_basic(&self, headers: &HeaderMap) -> Result<Role, Response> {
		let Some((name, password)) = basic(headers) else {
			return Err(unauthorized());
		};
		self.verify(&name, password)
			.await
			.map_err(|status| match status {
				StatusCode::UNAUTHORIZED => unauthorized(),
				_ => status.into_response(),
			})
	}

	pub(crate) async fn token(&self, req: Request) -> Response {
		let (parts, body) = req.into_parts();
		let mut scopes = Vec::new();
		let mut grant_type = None;
		let mut username = None;
		let mut password = None;
		let form = if parts.method == Method::POST {
			let Ok(bytes) = to_bytes(body, 16 * 1024).await else {
				return StatusCode::PAYLOAD_TOO_LARGE.into_response();
			};
			bytes
		} else {
			Default::default()
		};
		let query = parts.uri.query().unwrap_or("").as_bytes();
		for (is_form, bytes) in [(false, query), (true, form.as_ref())] {
			for (key, value) in form_urlencoded::parse(bytes) {
				match key.as_ref() {
					"service" if value != SERVICE => {
						return StatusCode::BAD_REQUEST.into_response();
					}
					"scope" => scopes.push(value.into_owned()),
					"grant_type" if is_form && grant_type.is_none() => grant_type = Some(value),
					"username" if is_form && username.is_none() => username = Some(value),
					"password" if is_form && password.is_none() => password = Some(value),
					"grant_type" | "username" | "password" => {
						return StatusCode::BAD_REQUEST.into_response();
					}
					_ => {}
				}
			}
		}
		let (name, password) = match (grant_type.as_deref(), username, password) {
			(Some("password"), Some(name), Some(password)) => {
				(name.into_owned(), password.into_owned())
			}
			(None, None, None) => {
				let Some(pair) = basic(&parts.headers) else {
					return unauthorized();
				};
				pair
			}
			_ => return StatusCode::BAD_REQUEST.into_response(),
		};
		let role = match self.verify(&name, password).await {
			Ok(role) => role,
			Err(StatusCode::UNAUTHORIZED) => return unauthorized(),
			Err(status) => return status.into_response(),
		};
		let now = get_current_timestamp();
		let claims = Claims {
			iss: ISSUER.into(),
			aud: SERVICE.into(),
			sub: name,
			iat: now,
			exp: now + TTL,
			access: grants(&scopes, role),
		};
		let Ok(token) = encode(&Header::new(Algorithm::HS256), &claims, &self.signing_key) else {
			return StatusCode::INTERNAL_SERVER_ERROR.into_response();
		};
		(
			[(header::CACHE_CONTROL, "no-store")],
			Json(
				json!({"token":token, "access_token":token, "token_type":"Bearer", "expires_in":TTL}),
			),
		)
			.into_response()
	}

	pub(crate) fn authorize(
		&self,
		headers: &HeaderMap,
		scope: Option<(&str, &str)>,
	) -> Result<(), Box<Response>> {
		let claims = credentials(headers, "Bearer")
			.and_then(|jwt| decode::<Claims>(jwt, &self.verification_key, &self.validation).ok())
			.map(|token| token.claims);
		let mut challenge = format!(r#"Bearer realm="{}",service="{SERVICE}""#, self.realm);
		let mut status = StatusCode::UNAUTHORIZED;
		if let Some((repo, action)) = scope {
			let actions = if action == "push" {
				"pull,push"
			} else {
				action
			};
			challenge.push_str(&format!(r#",scope="repository:{repo}:{actions}""#));
		}
		if let Some(claims) = claims
			&& let Some(account) = self.users.get(&claims.sub)
		{
			let Some((repo, action)) = scope else {
				return Ok(());
			};
			if !allowed(account.role, action) {
				status = StatusCode::FORBIDDEN;
			} else if claims.access.iter().any(|grant| {
				grant.kind == "repository"
					&& grant.name == repo
					&& grant.actions.iter().any(|a| a == action)
			}) {
				return Ok(());
			}
			challenge.push_str(r#",error="insufficient_scope""#);
		}
		let (code, message) = if status == StatusCode::FORBIDDEN {
			("DENIED", "Недостаточно прав")
		} else {
			("UNAUTHORIZED", "Требуется авторизация")
		};
		Err(Box::new(
			(
				status,
				[(header::WWW_AUTHENTICATE, challenge)],
				Json(json!({"errors":[{"code":code,"message":message}]})),
			)
				.into_response(),
		))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use axum::body::Body;
	use std::sync::LazyLock;

	static AUTH: LazyLock<Auth> = LazyLock::new(test_auth);

	fn test_auth() -> Auth {
		Auth::new(
			"https://images.example",
			[
				("ci", "a:b+", Role::Writer),
				("node", "secret", Role::Reader),
			]
			.into_iter()
			.map(|(name, password, role)| User {
				name: name.into(),
				password: password.into(),
				role,
			})
			.collect(),
		)
		.unwrap()
	}

	fn basic_request(path: &str, text: &str) -> Request {
		Request::get(path)
			.header(
				header::AUTHORIZATION,
				format!("Basic {}", STANDARD.encode(text)),
			)
			.body(Body::empty())
			.unwrap()
	}

	fn bearer(token: &str) -> HeaderMap {
		let mut headers = HeaderMap::new();
		headers.insert(
			header::AUTHORIZATION,
			format!("Bearer {token}").parse().unwrap(),
		);
		headers
	}

	async fn issue(req: Request) -> HeaderMap {
		let response = AUTH.token(req).await;
		assert_eq!(response.status(), StatusCode::OK);
		assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
		let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
		let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
		assert_eq!(body["token"], body["access_token"]);
		assert_eq!(body["expires_in"], 900);
		bearer(body["token"].as_str().unwrap())
	}

	#[tokio::test]
	async fn successful_checks_are_cached_per_user_for_a_fixed_interval() {
		let mut auth = test_auth();
		let login = || basic_request("/auth", "node:secret");
		assert_eq!(
			auth.verify("node", "bad".into()).await,
			Err(StatusCode::UNAUTHORIZED)
		);
		assert!(auth.users["node"].verified.lock().unwrap().is_none());
		assert_eq!(auth.token(login()).await.status(), StatusCode::OK);
		let saved = auth.users["node"].verified.lock().unwrap().unwrap();
		auth.users.get_mut("node").unwrap().role = Role::Writer;
		let held = auth.checks.acquire_many(MAX_CHECKS as u32).await.unwrap();
		let queue = auth.waiting.acquire_many(MAX_WAITING as u32).await.unwrap();
		assert_eq!(
			auth.authenticate_basic(login().headers()).await.unwrap(),
			Role::Writer
		);
		assert_eq!(auth.users["node"].verified.lock().unwrap().unwrap(), saved);
		for (user, password) in [("node", "bad"), ("ci", "secret"), ("unknown", "secret")] {
			assert_eq!(
				auth.verify(user, password.into()).await,
				Err(StatusCode::TOO_MANY_REQUESTS)
			);
		}
		*auth.users["node"].verified.lock().unwrap() = Some((Instant::now() - CACHE_TTL, saved.1));
		assert_eq!(
			auth.token(login()).await.status(),
			StatusCode::TOO_MANY_REQUESTS
		);
		drop((held, queue));
		assert_eq!(auth.token(login()).await.status(), StatusCode::OK);
		assert_eq!(
			auth.verify("node", "bad".into()).await,
			Err(StatusCode::UNAUTHORIZED)
		);
		let restarted = test_auth();
		assert!(restarted.users["node"].verified.lock().unwrap().is_none());
		assert_eq!(restarted.token(login()).await.status(), StatusCode::OK);
		assert_ne!(
			restarted.users["node"].verified.lock().unwrap().unwrap().1,
			saved.1
		);
	}

	#[tokio::test]
	async fn password_checks_wait_in_a_bounded_queue() {
		let auth = test_auth();
		let active = auth.checks.acquire_many(MAX_CHECKS as u32).await.unwrap();
		let login = || auth.token(basic_request("/auth", "node:secret"));
		let mut queue = Vec::new();
		for _ in 0..MAX_WAITING {
			let mut request = Box::pin(login());
			assert!(futures_util::poll!(&mut request).is_pending());
			queue.push(request);
		}
		assert_eq!(login().await.status(), StatusCode::TOO_MANY_REQUESTS);
		queue.truncate(1);
		assert_eq!(auth.waiting.available_permits(), MAX_WAITING - 1);
		drop(active);
		assert_eq!(queue.pop().unwrap().await.status(), StatusCode::OK);
		assert_eq!(auth.waiting.available_permits(), MAX_WAITING);
		assert_eq!(auth.checks.available_permits(), MAX_CHECKS);
	}

	#[tokio::test]
	async fn timeout_releases_queue_place_without_starting_a_check() {
		let auth = test_auth();
		let _active = auth.checks.acquire_many(MAX_CHECKS as u32).await.unwrap();
		let started = tokio::time::Instant::now();
		let response = auth.token(basic_request("/auth", "node:secret")).await;
		assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
		assert!(started.elapsed() >= QUEUE_TIMEOUT);
		assert_eq!(auth.waiting.available_permits(), MAX_WAITING);
	}

	#[tokio::test]
	async fn login_does_not_grant_repository_access() {
		let req = basic_request("/auth?service=registry&offline_token=true", "ci:a:b+");
		let err = AUTH.authorize(req.headers(), None).unwrap_err();
		assert_eq!(err.status(), StatusCode::UNAUTHORIZED);
		assert_eq!(
			err.headers()[header::WWW_AUTHENTICATE],
			r#"Bearer realm="https://images.example/auth",service="registry""#
		);
		let headers = issue(req).await;
		AUTH.authorize(&headers, None).unwrap();
		let err = AUTH
			.authorize(&headers, Some(("team/app", "pull")))
			.unwrap_err();
		assert_eq!(err.status(), StatusCode::UNAUTHORIZED);
		assert!(
			err.headers()[header::WWW_AUTHENTICATE]
				.to_str()
				.unwrap()
				.contains(r#"scope="repository:team/app:pull""#)
		);
	}

	#[tokio::test]
	async fn reader_cannot_elevate_via_account_or_scope() {
		let headers = issue(basic_request(
			"/auth?account=ci&scope=repository:app:pull,push,delete",
			"node:secret",
		))
		.await;
		AUTH.authorize(&headers, Some(("app", "pull"))).unwrap();
		for action in ["push", "delete"] {
			let err = AUTH.authorize(&headers, Some(("app", action))).unwrap_err();
			assert_eq!(err.status(), StatusCode::FORBIDDEN);
			assert!(
				err.headers()[header::WWW_AUTHENTICATE]
					.to_str()
					.unwrap()
					.contains("insufficient_scope")
			);
		}
	}

	#[tokio::test]
	async fn oauth_respects_each_requested_scope() {
		let req = Request::post("/auth")
			.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
			.body(Body::from("service=registry&grant_type=password&username=ci&password=a%3Ab%2B&scope=repository:team/app:pull,push+repository:base:pull&scope=repository:tools:pull"))
			.unwrap();
		let headers = issue(req).await;
		AUTH.authorize(&headers, Some(("team/app", "push")))
			.unwrap();
		AUTH.authorize(&headers, Some(("base", "pull"))).unwrap();
		AUTH.authorize(&headers, Some(("tools", "pull"))).unwrap();
		assert!(AUTH.authorize(&headers, Some(("base", "push"))).is_err());
		assert!(AUTH.authorize(&headers, Some(("app", "pull"))).is_err());
		assert!(allowed(Role::Admin, "push"));
		assert!(!allowed(Role::Admin, "delete"));
	}

	#[tokio::test]
	async fn rejects_invalid_credentials_and_foreign_service() {
		for text in ["node:wrong", "unknown:secret", "unknown:a:b+"] {
			assert_eq!(
				AUTH.token(basic_request("/auth", text)).await.status(),
				StatusCode::UNAUTHORIZED
			);
		}
		assert_eq!(
			AUTH.token(basic_request("/auth?service=foreign", "ci:a:b+"))
				.await
				.status(),
			StatusCode::BAD_REQUEST
		);
	}

	#[test]
	fn checks_signature_expiry_issuer_and_audience() {
		let now = get_current_timestamp();
		let mut claims = Claims {
			iss: ISSUER.into(),
			aud: SERVICE.into(),
			sub: "ci".into(),
			iat: now,
			exp: now + TTL,
			access: Vec::new(),
		};
		let valid = |claims: &Claims, key: &EncodingKey| {
			let token = encode(&Header::new(Algorithm::HS256), claims, key).unwrap();
			AUTH.authorize(&bearer(&token), None).is_ok()
		};
		assert!(valid(&claims, &AUTH.signing_key));
		assert!(!valid(&claims, &EncodingKey::from_secret(&[1; 32])));
		claims.iss = "other".into();
		assert!(!valid(&claims, &AUTH.signing_key));
		claims.iss = ISSUER.into();
		claims.aud = "other".into();
		assert!(!valid(&claims, &AUTH.signing_key));
		claims.aud = SERVICE.into();
		claims.exp = now - 1;
		assert!(!valid(&claims, &AUTH.signing_key));
	}
}
