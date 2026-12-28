use crate::management::Manager;
use anyhow::{Result, anyhow, ensure};
use chrono::DateTime;
use chrono_tz::Europe::Moscow;
use reqwest::{Client, Proxy, redirect};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::time::{Instant, MissedTickBehavior, interval, sleep};
use tracing::warn;
use url::Url;
use uuid::Uuid;

pub(crate) struct Settings {
	token: String,
	pub admin_id: i64,
	pub name: String,
	proxy: Option<Proxy>,
}

impl Settings {
	pub fn new(token: String, admin_id: i64, proxy: Option<String>, name: String) -> Result<Self> {
		ensure!(
			admin_id > 0,
			"telegram.admin_id должен быть положительным числом"
		);
		ensure!(
			token.split_once(':').is_some_and(|(id, key)| {
				!id.is_empty()
					&& id.bytes().all(|c| c.is_ascii_digit())
					&& !key.is_empty()
					&& key
						.bytes()
						.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
			}),
			"Некорректный telegram.token"
		);
		ensure!(
			!name.trim().is_empty() && name.len() <= 255 && !name.chars().any(char::is_control),
			"Некорректный telegram.name"
		);
		let proxy = proxy
			.filter(|s| !s.is_empty())
			.map(|value| {
				let invalid =
					|| anyhow!("Для telegram.proxy нужен socks5://[user:password@]host:port");
				let mut url = Url::parse(&value).map_err(|_| invalid())?;
				ensure!(
					matches!(url.scheme(), "socks5" | "socks5h")
						&& url.host().is_some()
						&& url.port().is_some_and(|p| p > 0)
						&& matches!(url.path(), "" | "/")
						&& url.query().is_none()
						&& url.fragment().is_none()
						&& !value.chars().any(|c| c.is_whitespace() || c.is_control())
						&& match url.password() {
							None => url.username().is_empty(),
							Some(password) => !url.username().is_empty() && !password.is_empty(),
						},
					invalid()
				);
				// DNS-запрос к Telegram тоже должен идти через SOCKS5.
				url.set_scheme("socks5h").map_err(|_| invalid())?;
				url.as_str()
					.parse::<axum::http::Uri>()
					.map_err(|_| invalid())?;
				Proxy::all(url).map_err(|_| invalid())
			})
			.transpose()?;
		Ok(Self {
			token,
			admin_id,
			name,
			proxy,
		})
	}
}

struct Api {
	client: Client,
	endpoint: String,
	admin_id: i64,
	name: String,
}

impl Api {
	fn new(settings: Settings) -> Result<Self> {
		let mut builder = Client::builder()
			.no_proxy()
			.redirect(redirect::Policy::none())
			.connect_timeout(Duration::from_secs(8));
		if let Some(proxy) = settings.proxy {
			builder = builder.proxy(proxy);
		}
		Ok(Self {
			client: builder
				.build()
				.map_err(|_| anyhow!("Не удалось создать клиент Telegram"))?,
			endpoint: format!("https://api.telegram.org/bot{}", settings.token),
			admin_id: settings.admin_id,
			name: settings.name,
		})
	}

	// Ошибки reqwest содержат URL с токеном. Наружу отдаём только задержку перед повтором.
	async fn call(&self, method: &str, body: &Value) -> Result<Value, u64> {
		let timeout = if method == "getUpdates" { 40 } else { 10 };
		let response = self
			.client
			.post(format!("{}/{method}", self.endpoint))
			.timeout(Duration::from_secs(timeout))
			.json(body)
			.send()
			.await
			.map_err(|_| 5u64)?;
		let success = response.status().is_success();
		let mut value = response.json::<Value>().await.map_err(|_| 5u64)?;
		if !success || value["ok"] != true {
			return Err(value["parameters"]["retry_after"]
				.as_u64()
				.unwrap_or(5)
				.clamp(1, 300));
		}
		Ok(value["result"].take())
	}

	fn message(&self, text: &str) -> Value {
		json!({"chat_id": self.admin_id, "text": format!("{}\n\n{text}", self.name)})
	}

	async fn test_message(&self) -> Result<()> {
		let body = self.message("Проверка отправки уведомлений Sitta.");
		self.call("sendMessage", &body)
			.await
			.map_err(|_| anyhow!("Не удалось отправить сообщение в Telegram"))?;
		Ok(())
	}

	async fn send(&self, text: &str, keys: Option<Value>) -> bool {
		let mut body = self.message(text);
		if let Some(keys) = keys {
			body["reply_markup"] = json!({"inline_keyboard": keys});
		}
		if let Err(delay) = self.call("sendMessage", &body).await {
			sleep(Duration::from_secs(delay)).await;
			if self.call("sendMessage", &body).await.is_err() {
				warn!("Не удалось отправить сообщение в Telegram");
				return false;
			}
		}
		true
	}

	async fn poll(&self, manager: &Manager) {
		let mut pending = None;
		let mut offset = 0;
		loop {
			let body = json!({"offset": offset, "timeout": 30, "allowed_updates": ["message", "callback_query"]});
			let updates = match self.call("getUpdates", &body).await {
				Ok(Value::Array(updates)) => updates,
				result => {
					warn!("Ошибка получения команд Telegram, повтор подключения");
					sleep(Duration::from_secs(result.err().unwrap_or(5))).await;
					continue;
				}
			};
			for update in updates {
				let Some(id) = update["update_id"].as_i64() else {
					continue;
				};
				offset = id.saturating_add(1);
				let Some((command, callback)) = command(&update, self.admin_id) else {
					continue;
				};
				if let Some(id) = callback {
					let _ = self
						.call("answerCallbackQuery", &json!({"callback_query_id": id}))
						.await;
				}
				let mut keys = menu();
				let text = match command {
					"/status" | "/lastgc" => match manager.status().await {
						Ok(status) if command == "/lastgc" => operation(&status["gc"]),
						Ok(status) => format!(
							"Sitta {}\nВремя работы — {}\n\n{}",
							status["version"].as_str().unwrap_or_default(),
							duration(&status["uptime_seconds"]),
							operation(&status["gc"])
						),
						Err(_) => "Не удалось получить состояние реестра.".into(),
					},
					"/storage" => match manager.storage().await {
						Ok(disk) => storage(&disk),
						Err(_) => "Не удалось проверить хранилище.".into(),
					},
					"/gc" | "/dryrun" => {
						let dry_run = command == "/dryrun";
						let confirmation = Confirmation::new(dry_run);
						keys = confirmation.buttons();
						pending = Some(confirmation);
						if dry_run {
							"Проверить хранилище без удаления данных?".into()
						} else {
							"Удалить неиспользуемые данные? На время очистки запись приостановится.".into()
						}
					}
					data if data.starts_with("confirm:") || data.starts_with("cancel:") => {
						match Confirmation::take(&mut pending, data, callback.is_some()) {
							Choice::Run(dry_run) => match manager.start_gc(dry_run, false).await {
								Ok(job) => operation(&job),
								Err(_) => {
									"Не удалось запустить операцию. Состояние реестра доступно по /status."
										.into()
								}
							},
							Choice::Cancel => "Операция отменена.".into(),
							Choice::Expired => "Подтверждение устарело.".into(),
						}
					}
					_ => "Управление реестром".into(),
				};
				self.send(&text, Some(keys)).await;
			}
		}
	}
}

fn command(update: &Value, admin_id: i64) -> Option<(&str, Option<&str>)> {
	let (actor, message, text, callback) = if let Some(q) = update.get("callback_query") {
		(
			&q["from"],
			&q["message"],
			q["data"].as_str()?,
			Some(q["id"].as_str()?),
		)
	} else {
		let message = &update["message"];
		(
			&message["from"],
			message,
			message["text"].as_str()?.trim(),
			None,
		)
	};
	if actor["id"] != admin_id
		|| message["chat"]["id"] != admin_id
		|| message["chat"]["type"] != "private"
	{
		return None;
	}
	Some((text, callback))
}

fn menu() -> Value {
	json!([
		[{"text":"Состояние", "callback_data":"/status"}, {"text":"Хранилище", "callback_data":"/storage"}],
		[{"text":"Последняя операция", "callback_data":"/lastgc"}],
		[{"text":"Проверить", "callback_data":"/dryrun"}, {"text":"Очистить", "callback_data":"/gc"}]
	])
}

#[derive(Debug, Eq, PartialEq)]
enum Choice {
	Run(bool),
	Cancel,
	Expired,
}

struct Confirmation {
	id: String,
	dry_run: bool,
	expires: Instant,
}

impl Confirmation {
	fn new(dry_run: bool) -> Self {
		Self {
			id: Uuid::new_v4().to_string(),
			dry_run,
			expires: Instant::now() + Duration::from_secs(120),
		}
	}

	fn buttons(&self) -> Value {
		json!([[
			{"text":"Подтвердить", "callback_data": format!("confirm:{}", self.id)},
			{"text":"Отмена", "callback_data": format!("cancel:{}", self.id)}
		]])
	}

	fn take(pending: &mut Option<Self>, data: &str, callback: bool) -> Choice {
		let (Some((kind, id)), Some(current)) = (data.split_once(':'), pending.as_ref()) else {
			return Choice::Expired;
		};
		if !callback || id != current.id || Instant::now() >= current.expires {
			return Choice::Expired;
		}
		let result = match kind {
			"confirm" => Choice::Run(current.dry_run),
			"cancel" => Choice::Cancel,
			_ => return Choice::Expired,
		};
		*pending = None;
		result
	}
}

fn duration(seconds: &Value) -> String {
	humantime::format_duration(Duration::from_secs(seconds.as_u64().unwrap_or_default()))
		.to_string()
}

fn size(bytes: &Value) -> String {
	let bytes = bytes.as_f64().unwrap_or_default();
	if bytes < 1024.0 * 1024.0 {
		format!("{:.1} КиБ", bytes / 1024.0)
	} else if bytes < 1024.0 * 1024.0 * 1024.0 {
		format!("{:.1} МиБ", bytes / 1024.0 / 1024.0)
	} else {
		format!("{:.2} ГиБ", bytes / 1024.0 / 1024.0 / 1024.0)
	}
}

fn storage(disk: &Value) -> String {
	let mut text = format!(
		"Хранилище заполнено на {:.1}%\nЗанято {} из {}\nДоступно {}\nУникальных объектов {} · {}",
		disk["used_percent"].as_f64().unwrap_or_default(),
		size(&disk["used_bytes"]),
		size(&disk["total_bytes"]),
		size(&disk["available_bytes"]),
		disk["blobs"],
		size(&disk["blob_bytes"])
	);
	if disk["registries"]["oci"] != false {
		text.push_str(&format!(
			"\nOCI · репозиториев {} · тегов {} · манифестов {}",
			disk["repositories"], disk["tags"], disk["manifests"]
		));
	}
	if disk["registries"]["generic"] == true {
		text.push_str(&format!(
			"\nGeneric · файлов {} · {}",
			disk["generic_files"],
			size(&disk["generic_bytes"])
		));
	}
	if disk["registries"]["maven"] == true {
		text.push_str(&format!(
			"\nMaven · файлов {} · {}",
			disk["maven_files"],
			size(&disk["maven_bytes"])
		));
	}
	if disk["registries"]["pypi"] == true {
		text.push_str(&format!(
			"\nPyPI · файлов {} · {}",
			disk["pypi_files"],
			size(&disk["pypi_bytes"])
		));
	}
	if disk["registries"]["npm"] == true {
		text.push_str(&format!(
			"\nnpm · файлов {} · {}",
			disk["npm_files"],
			size(&disk["npm_bytes"])
		));
	}
	text
}

fn operation(job: &Value) -> String {
	if job.is_null() {
		return "Операций ещё не было.".into();
	}
	let dry_run = job["dry_run"] == true;
	let action = if dry_run {
		"Проверка без удаления"
	} else {
		"Очистка"
	};
	let scheduled = if job["scheduled"] == true {
		" по расписанию"
	} else {
		""
	};
	let mut text = format!("{action}{scheduled}");
	if let Some(time) = job["started"]
		.as_i64()
		.and_then(|t| DateTime::from_timestamp(t, 0))
	{
		text.push_str(&format!(
			" от {}",
			time.with_timezone(&Moscow).format("%d.%m.%Y %H:%M МСК")
		));
	}
	match job["status"].as_str() {
		Some("running") => return format!("{text} выполняется."),
		Some("success") => text.push_str(" завершена."),
		_ => return format!("{text} завершилась с ошибкой. Подробности в журнале реестра."),
	}
	let report = &job["report"];
	if !report.is_null() {
		let summary = if dry_run {
			"Можно освободить"
		} else {
			"Освобождено"
		};
		text.push_str(&format!(
			"\n{summary} {}\nМанифестов {} · объектов {} · загрузок {}",
			size(&report["bytes"]),
			report["manifests"],
			report["blobs"],
			report["uploads"]
		));
	}
	text
}

#[derive(Default)]
struct Alerts {
	level: u8,
	last_id: Option<i64>,
	initialized: bool,
	failures: u8,
	down: bool,
}

impl Alerts {
	async fn check(&mut self, api: &Api, status: Result<Value>, disk: Result<Value>) {
		if let Ok(status) = &status {
			let job = &status["gc"];
			if let Some(id) = job["id"].as_i64()
				&& job["status"] != "running"
				&& self.last_id != Some(id)
				&& (!self.initialized || api.send(&operation(job), None).await)
			{
				self.last_id = Some(id);
			}
			self.initialized = true;
		}
		if let Ok(disk) = &disk {
			let used = disk["used_percent"].as_f64().unwrap_or_default();
			let level = [95u8, 90, 80]
				.into_iter()
				.find(|&n| used >= f64::from(n))
				.unwrap_or_default();
			if level <= self.level || api.send(&storage(disk), None).await {
				self.level = level;
			}
		}
		if status.is_err() || disk.is_err() {
			self.failures = self.failures.saturating_add(1);
			if self.failures >= 3 && !self.down {
				self.down = api
					.send("Трижды не удалось проверить состояние реестра.", None)
					.await;
			}
		} else {
			self.failures = 0;
			if self.down && api.send("Проверки реестра снова проходят.", None).await
			{
				self.down = false;
			}
		}
	}
}

async fn monitor(api: &Api, manager: &Manager) {
	let mut alerts = Alerts::default();
	let mut timer = interval(Duration::from_secs(60));
	timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
	loop {
		timer.tick().await;
		alerts
			.check(api, manager.status().await, manager.storage().await)
			.await;
	}
}

pub async fn run(settings: Settings, manager: Arc<Manager>) {
	let Ok(api) = Api::new(settings) else {
		warn!("Не удалось создать клиент Telegram, бот отключён");
		return;
	};
	tokio::join!(api.poll(&manager), monitor(&api, &manager));
}

pub async fn test_message(settings: Settings) -> Result<()> {
	Api::new(settings)?.test_message().await
}

#[cfg(test)]
mod tests {
	use super::*;
	use axum::{Json, Router, routing::post};
	use tokio::{net::TcpListener, sync::mpsc, time::timeout};

	fn settings(proxy: Option<String>) -> Result<Settings> {
		Settings::new("123:fixture".into(), 42, proxy, "Дом".into())
	}

	#[test]
	fn only_the_private_admin_chat() {
		let mut message = json!({"message": {"chat":{"id":42, "type":"private"}, "from":{"id":42}, "text":" /gc "}});
		assert_eq!(command(&message, 42), Some(("/gc", None)));
		let mut callback = json!({"callback_query": {"id":"query", "from":{"id":42}, "message":message["message"], "data":"/gc"}});
		assert_eq!(command(&callback, 42), Some(("/gc", Some("query"))));
		callback["callback_query"]["from"]["id"] = json!(7);
		assert!(command(&callback, 42).is_none());
		callback["callback_query"]["from"]["id"] = json!(42);
		callback["callback_query"]["message"]["chat"]["id"] = json!(7);
		assert!(command(&callback, 42).is_none());
		message["message"]["chat"]["type"] = json!("group");
		assert!(command(&message, 42).is_none());
		message["message"]["chat"]["type"] = json!("private");
		message["message"]["from"]["id"] = json!(7);
		assert!(command(&message, 42).is_none());
	}

	#[test]
	fn both_operations_require_fresh_single_use_buttons() {
		for dry in [true, false] {
			let mut ticket = Confirmation::new(dry);
			let keys = ticket.buttons();
			let confirm = keys[0][0]["callback_data"].as_str().unwrap();
			let cancel = keys[0][1]["callback_data"].as_str().unwrap();
			let old = Confirmation::new(!dry);
			let stale = format!("confirm:{}", old.id);
			let mut pending = Some(ticket);
			assert_eq!(
				Confirmation::take(&mut pending, &stale, true),
				Choice::Expired
			);
			assert_eq!(
				Confirmation::take(&mut pending, confirm, false),
				Choice::Expired
			);
			assert_eq!(
				Confirmation::take(&mut pending, confirm, true),
				Choice::Run(dry)
			);
			assert_eq!(
				Confirmation::take(&mut pending, confirm, true),
				Choice::Expired
			);
			ticket = Confirmation::new(dry);
			let current = format!("cancel:{}", ticket.id);
			pending = Some(ticket);
			assert_eq!(
				Confirmation::take(&mut pending, cancel, true),
				Choice::Expired
			);
			assert_eq!(
				Confirmation::take(&mut pending, &current, true),
				Choice::Cancel
			);
			assert!(pending.is_none());
			let mut expired = Confirmation::new(dry);
			expired.expires = Instant::now();
			let data = format!("confirm:{}", expired.id);
			assert_eq!(
				Confirmation::take(&mut Some(expired), &data, true),
				Choice::Expired
			);
		}
	}

	#[test]
	fn invalid_settings_do_not_echo_credentials() {
		for input in [
			"http://name:secret@localhost:1080",
			"socks5://name:secret@localhost",
			"socks5://name:secret@localhost:0",
			"socks5://localhost:1080?secret",
			"socks5://secret@localhost:1080",
			"socks5://localhost:1080/secret",
		] {
			let err = settings(Some(input.into())).err().unwrap();
			assert!(!format!("{err:#}").contains("secret"));
		}
		let err = Settings::new("123:secret/url".into(), 42, None, "test".into())
			.err()
			.unwrap();
		assert!(!format!("{err:#}").contains("secret"));
	}

	#[tokio::test]
	async fn broken_socks_never_connects_directly() -> Result<()> {
		let proxy = TcpListener::bind("127.0.0.1:0").await?;
		let target = TcpListener::bind("127.0.0.1:0").await?;
		let mut api = Api::new(settings(Some(format!(
			"socks5://user:p%40ss@{}",
			proxy.local_addr()?
		)))?)?;
		api.endpoint = format!("http://{}/fixture", target.local_addr()?);
		let (result, listener) = timeout(Duration::from_secs(3), async {
			tokio::join!(api.call("sendMessage", &Value::Null), async {
				let (connection, _) = proxy.accept().await.unwrap();
				drop(connection);
				target
			})
		})
		.await?;
		assert!(result.is_err());
		assert!(
			timeout(Duration::from_millis(50), listener.accept())
				.await
				.is_err()
		);
		Ok(())
	}

	#[tokio::test]
	async fn polling_runs_only_confirmed_commands() -> Result<()> {
		use crate::{config::Gc, storage::Store};
		use tokio::sync::{Mutex, RwLock};
		use tokio_util::sync::CancellationToken;

		let dir = tempfile::tempdir()?;
		let manager = Manager::new(
			Arc::new(Store::open(dir.path())?),
			crate::config::Registries::default(),
			Gc {
				enabled: false,
				schedule: "0 4 * * 0".parse()?,
				timezone: chrono_tz::UTC,
				grace: Duration::ZERO,
			},
			Arc::new(RwLock::new(())),
			CancellationToken::new(),
		)
		.await?;
		let listener = TcpListener::bind("127.0.0.1:0").await?;
		let mut api = Api::new(settings(None)?)?;
		api.endpoint = format!("http://{}/fixture", listener.local_addr()?);
		let (inbox, messages) = mpsc::unbounded_channel::<Value>();
		let messages = Arc::new(Mutex::new(messages));
		let (outbox, mut replies) = mpsc::unbounded_channel();
		let router = Router::new()
			.route(
				"/fixture/getUpdates",
				post(move || {
					let messages = messages.clone();
					async move {
						let update = messages.lock().await.recv().await;
						Json(json!({"ok":true, "result":[update]}))
					}
				}),
			)
			.route(
				"/fixture/answerCallbackQuery",
				post(|| async { Json(json!({"ok":true,"result":true})) }),
			)
			.route(
				"/fixture/sendMessage",
				post(move |Json(body): Json<Value>| async move {
					outbox.send(body).unwrap();
					Json(json!({"ok":true,"result":{}}))
				}),
			);
		let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
		let bot = manager.clone();
		let polling = tokio::spawn(async move { api.poll(&bot).await });
		let message =
			json!({"chat":{"type":"private", "id":42}, "from":{"id":42}, "text":"/dryrun"});
		inbox.send(json!({"update_id":1, "message":message}))?;
		let reply = timeout(Duration::from_secs(3), replies.recv())
			.await?
			.unwrap();
		let button = &reply["reply_markup"]["inline_keyboard"][0][0]["callback_data"];
		assert!(manager.last().await?.is_null());
		for id in [2, 3] {
			inbox.send(json!({"update_id":id, "callback_query":{"id":"query", "from":{"id":42}, "message":message, "data":button}}))?;
			let reply = timeout(Duration::from_secs(3), replies.recv())
				.await?
				.unwrap();
			let expected = if id == 2 {
				"выполняется"
			} else {
				"устарело"
			};
			assert!(reply["text"].as_str().unwrap().contains(expected));
		}
		polling.abort();
		server.abort();
		manager.drain().await;
		let operations = manager.history(10).await?;
		assert_eq!(operations.as_array().unwrap().len(), 1);
		assert_eq!(operations[0]["dry_run"], true);
		assert_eq!(operations[0]["scheduled"], false);
		assert_eq!(operations[0]["status"], "success");
		Ok(())
	}

	#[tokio::test]
	async fn mock_telegram_notifications_and_rate_limit() -> Result<()> {
		let listener = TcpListener::bind("127.0.0.1:0").await?;
		let mut api = Api::new(settings(None)?)?;
		api.endpoint = format!("http://{}/bot123:fixture", listener.local_addr()?);
		let (tx, mut rx) = mpsc::unbounded_channel();
		let router = Router::new()
			.route(
				"/bot123:fixture/sendMessage",
				post(move |Json(body): Json<Value>| async move {
					tx.send(body).unwrap();
					Json(json!({"ok":true, "result":{}}))
				}),
			)
			.route(
				"/bot123:fixture/getUpdates",
				post(|| async { Json(json!({"ok": false, "parameters": {"retry_after": 15}})) }),
			);
		let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
		api.test_message().await?;
		let sent = rx.try_recv()?;
		assert_eq!(sent["chat_id"], 42);
		assert_eq!(sent["text"], "Дом\n\nПроверка отправки уведомлений Sitta.");
		assert_eq!(api.call("getUpdates", &json!({})).await, Err(15));
		let mut alerts = Alerts::default();
		let status = |id, state| {
			Ok(json!({"gc": {"id":id, "status":state, "scheduled":true, "error":"secret"}}))
		};
		let disk = |percent| Ok(json!({"used_percent": percent}));
		alerts.check(&api, status(1, "success"), disk(79)).await;
		assert!(rx.try_recv().is_err());
		for percent in [80, 80, 82, 90, 95, 96, 93, 95] {
			alerts
				.check(&api, status(2, "running"), disk(percent))
				.await;
		}
		for expected in ["80.0%", "90.0%", "95.0%", "95.0%"] {
			let sent = rx.try_recv()?;
			assert_eq!(sent["chat_id"], 42);
			assert!(sent["text"].as_str().unwrap().contains(expected));
		}
		for _ in 0..2 {
			alerts.check(&api, status(2, "failed"), disk(95)).await;
		}
		let sent = rx.try_recv()?;
		let text = sent["text"].as_str().unwrap();
		assert!(
			text.contains("по расписанию") && text.contains("ошибкой") && !text.contains("secret")
		);
		assert!(rx.try_recv().is_err());
		for _ in 0..4 {
			alerts.check(&api, Err(anyhow!("secret")), disk(95)).await;
		}
		alerts.check(&api, status(2, "failed"), disk(95)).await;
		assert!(rx.try_recv()?["text"].as_str().unwrap().contains("Трижды"));
		assert!(rx.try_recv()?["text"].as_str().unwrap().contains("снова"));
		assert!(rx.try_recv().is_err());
		server.abort();
		Ok(())
	}
}
