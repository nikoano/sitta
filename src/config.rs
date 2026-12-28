use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
	collections::HashSet,
	env, fs,
	net::SocketAddr,
	path::{Path, PathBuf},
};
use url::{Host, Url};

pub(crate) mod edit;

pub(crate) struct Config {
	pub listen: SocketAddr,
	pub public_url: String,
	pub storage_path: PathBuf,
	pub registries: Registries,
	pub users: Vec<User>,
	pub gc: Gc,
	pub telegram: Option<crate::telegram::Settings>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Registries {
	pub oci: bool,
	pub generic: bool,
	pub maven: bool,
	pub npm: bool,
	pub pypi: bool,
}

impl Default for Registries {
	fn default() -> Self {
		Self {
			oci: true,
			generic: false,
			maven: false,
			npm: false,
			pypi: false,
		}
	}
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RegistryOptions {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub oci: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub generic: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub maven: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub npm: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub pypi: Option<String>,
}

pub struct Gc {
	pub enabled: bool,
	pub schedule: croner::Cron,
	pub timezone: chrono_tz::Tz,
	pub grace: std::time::Duration,
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GcOptions {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub enabled: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub schedule: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub timezone: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub grace_period: Option<String>,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct User {
	pub name: String,
	pub password: String,
	pub role: Role,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Role {
	Admin,
	Reader,
	Writer,
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Document {
	#[serde(skip_serializing_if = "is_default")]
	pub server: Server,
	#[serde(skip_serializing_if = "is_default")]
	pub storage: Storage,
	#[serde(skip_serializing_if = "is_default")]
	pub registries: RegistryOptions,
	#[serde(skip_serializing_if = "is_default")]
	pub auth: Auth,
	#[serde(skip_serializing_if = "is_default")]
	pub gc: GcOptions,
	#[serde(skip_serializing_if = "is_default")]
	pub telegram: Telegram,
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Telegram {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub enabled: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub token: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub admin_id: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub proxy: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub name: Option<String>,
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Server {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub listen: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub public_url: Option<String>,
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Storage {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub path: Option<String>,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Auth {
	pub users: Vec<User>,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
	value == &T::default()
}

impl Default for Auth {
	fn default() -> Self {
		let users = [("admin", Role::Admin), ("reader", Role::Reader)]
			.into_iter()
			.map(|(name, role)| User {
				name: name.into(),
				password: String::new(),
				role,
			})
			.collect();
		Self { users }
	}
}

fn environment(key: &str) -> Result<Option<String>> {
	match env::var(key) {
		Ok(value) => Ok(Some(value)),
		Err(env::VarError::NotPresent) => Ok(None),
		Err(env::VarError::NotUnicode(_)) => bail!("{key} должна содержать UTF-8"),
	}
}

type Lookup<'a> = &'a dyn Fn(&str) -> Result<Option<String>>;

fn expand(mut text: &str, get: Lookup<'_>) -> Result<String> {
	let mut out = String::new();
	while let Some((prefix, tail)) = text.split_once("${") {
		let (key, rest) = tail.split_once('}').context("Незакрытая подстановка ENV")?;
		ensure!(
			key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
				&& key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'),
			"Некорректное имя переменной ENV"
		);
		out.push_str(prefix);
		out.push_str(&get(key)?.with_context(|| format!("Не задана переменная {key}"))?);
		text = rest;
	}
	out.push_str(text);
	Ok(out)
}

fn origin(value: &str) -> Result<String> {
	let url = Url::parse(value).map_err(|_| anyhow!("Некорректный server.public_url"))?;
	let authority = value
		.strip_suffix('/')
		.unwrap_or(value)
		.split_once("://")
		.context("В server.public_url нужна схема")?
		.1;
	ensure!(
		!authority.is_empty()
			&& !authority.contains(['/', '\\', '?', '#', '@'])
			&& !value.chars().any(|c| c.is_whitespace() || c.is_control())
			&& url.port() != Some(0),
		"server.public_url должен содержать только схему, хост и необязательный порт"
	);
	let local = match url.host().context("В server.public_url нужен хост")? {
		Host::Domain(name) => name == "localhost",
		Host::Ipv4(ip) => ip.is_loopback(),
		Host::Ipv6(ip) => ip.is_loopback(),
	};
	ensure!(
		url.scheme() == "https" || url.scheme() == "http" && local,
		"Для server.public_url нужен HTTPS, HTTP допустим только на loopback"
	);
	Ok(url.origin().ascii_serialization())
}

fn document(yaml: Option<&str>) -> Result<Document> {
	Ok(match yaml {
		None => Document::default(),
		// Ошибки serde-saphyr могут содержать строку с паролем.
		Some(text) => serde_saphyr::from_str(text).map_err(|err| match err.location() {
			Some(at) => anyhow!(
				"Некорректная конфигурация YAML, строка {}, столбец {}",
				at.line(),
				at.column()
			),
			None => anyhow!("Некорректная конфигурация YAML"),
		})?,
	})
}

fn storage_dir(cli: Option<PathBuf>, storage: Storage, get: Lookup<'_>) -> Result<PathBuf> {
	let path = if let Some(path) = cli {
		path
	} else if let Some(path) = get("SITTA_STORAGE_PATH")? {
		path.into()
	} else if let Some(path) = storage.path {
		expand(&path, get)?.into()
	} else {
		"/var/lib/sitta".into()
	};
	ensure!(!path.as_os_str().is_empty(), "Пустой storage.path");
	Ok(path)
}

// Локальному клиенту нужен только путь к сокету, без паролей реестра и Telegram.
pub fn client_dir(config: Option<&Path>, cli: Option<PathBuf>) -> Result<PathBuf> {
	let yaml = config
		.map(fs::read_to_string)
		.transpose()
		.context("Не удалось прочитать конфигурацию")?;
	storage_dir(cli, document(yaml.as_deref())?.storage, &environment)
}

impl Config {
	pub fn load(
		path: Option<&Path>,
		listen: Option<SocketAddr>,
		public_url: Option<String>,
		storage_path: Option<PathBuf>,
	) -> Result<Self> {
		let yaml = path
			.map(fs::read_to_string)
			.transpose()
			.context("Не удалось прочитать конфигурацию")?;
		Self::resolve(
			yaml.as_deref(),
			listen,
			public_url,
			storage_path,
			&environment,
		)
	}

	fn resolve(
		yaml: Option<&str>,
		listen: Option<SocketAddr>,
		public_url: Option<String>,
		storage_path: Option<PathBuf>,
		get: Lookup<'_>,
	) -> Result<Self> {
		let doc = document(yaml)?;
		let setting = |key: &str, field: Option<String>| match get(key)? {
			Some(value) => Ok(Some(value)),
			None => field.map(|value| expand(&value, get)).transpose(),
		};
		let listen = match listen {
			Some(addr) => addr,
			None => setting("SITTA_LISTEN", doc.server.listen)?
				.as_deref()
				.unwrap_or("127.0.0.1:5000")
				.parse()
				.context("Некорректный server.listen")?,
		};
		let public_url = match public_url {
			Some(value) => value,
			None => setting("SITTA_PUBLIC_URL", doc.server.public_url)?
				.context("Не задан server.public_url или SITTA_PUBLIC_URL")?,
		};
		let public_url = origin(&public_url)?;
		let mut registries = Registries::default();
		if let Some(value) = setting("SITTA_REGISTRIES_OCI", doc.registries.oci)? {
			registries.oci = value
				.parse()
				.context("registries.oci должен быть true или false")?;
		}
		if let Some(value) = setting("SITTA_REGISTRIES_GENERIC", doc.registries.generic)? {
			registries.generic = value
				.parse()
				.context("registries.generic должен быть true или false")?;
		}
		if let Some(value) = setting("SITTA_REGISTRIES_MAVEN", doc.registries.maven)? {
			registries.maven = value
				.parse()
				.context("registries.maven должен быть true или false")?;
		}
		if let Some(value) = setting("SITTA_REGISTRIES_NPM", doc.registries.npm)? {
			registries.npm = value
				.parse()
				.context("registries.npm должен быть true или false")?;
		}
		if let Some(value) = setting("SITTA_REGISTRIES_PYPI", doc.registries.pypi)? {
			registries.pypi = value
				.parse()
				.context("registries.pypi должен быть true или false")?;
		}
		let tg = doc.telegram;
		let telegram = if setting("SITTA_TELEGRAM_ENABLED", tg.enabled)?
			.as_deref()
			.unwrap_or("false")
			.parse::<bool>()
			.context("telegram.enabled должен быть true или false")?
		{
			let token =
				setting("SITTA_TELEGRAM_TOKEN", tg.token)?.context("Не задан telegram.token")?;
			let admin = setting("SITTA_TELEGRAM_ADMIN_ID", tg.admin_id)?
				.context("Не задан telegram.admin_id")?
				.parse::<i64>()
				.context("Некорректный telegram.admin_id")?;
			let proxy = setting("SITTA_TELEGRAM_PROXY", tg.proxy)?;
			let name = match setting("SITTA_TELEGRAM_NAME", tg.name)?.filter(|s| !s.is_empty()) {
				Some(name) => name,
				None => Url::parse(&public_url)?
					.host_str()
					.context("Не задан хост")?
					.to_owned(),
			};
			Some(crate::telegram::Settings::new(token, admin, proxy, name)?)
		} else {
			None
		};
		let storage_path = storage_dir(storage_path, doc.storage, get)?;
		let gc = doc.gc;
		let schedule =
			setting("SITTA_GC_SCHEDULE", gc.schedule)?.unwrap_or_else(|| "0 4 * * 0".into());
		ensure!(
			schedule.split_whitespace().count() == 5,
			"gc.schedule должен содержать пять полей cron"
		);
		let grace = humantime::parse_duration(
			&setting("SITTA_GC_GRACE_PERIOD", gc.grace_period)?.unwrap_or_else(|| "24h".into()),
		)
		.context("Некорректный gc.grace_period")?;
		ensure!(
			grace.subsec_nanos() == 0 && grace.as_secs() <= i64::MAX as u64,
			"gc.grace_period задаётся в целых секундах"
		);
		let gc = Gc {
			enabled: setting("SITTA_GC_ENABLED", gc.enabled)?
				.as_deref()
				.unwrap_or("false")
				.parse()
				.context("gc.enabled должен быть true или false")?,
			schedule: schedule.parse().context("Некорректный gc.schedule")?,
			timezone: setting("SITTA_GC_TIMEZONE", gc.timezone)?
				.as_deref()
				.unwrap_or("UTC")
				.parse()
				.context("Некорректный gc.timezone")?,
			grace,
		};

		let mut users = doc.auth.users;
		ensure!(
			!users.is_empty(),
			"Нужен хотя бы один пользователь auth.users"
		);
		for user in &mut users {
			user.name = expand(&user.name, get)?;
			ensure!(
				!user.name.is_empty()
					&& !user
						.name
						.chars()
						.any(|c| c == ':' || c.is_whitespace() || c.is_control()),
				"Недопустимое имя пользователя"
			);
			let override_password = match user.name.as_str() {
				"admin" => Some(("SITTA_ADMIN_PASSWORD", Role::Admin)),
				"reader" => Some(("SITTA_READER_PASSWORD", Role::Reader)),
				_ => None,
			};
			if let Some((key, role)) = override_password
				&& let Some(password) = get(key)?
			{
				ensure!(
					user.role == role,
					"Роль учётной записи не соответствует {key}"
				);
				user.password = password;
			} else {
				user.password = expand(&user.password, get)?;
			}
			let password = user.password.trim();
			ensure!(
				!password.is_empty() && !password.starts_with("REPLACE_"),
				"Задайте пароли пользователей через auth.users или SITTA_ADMIN_PASSWORD и SITTA_READER_PASSWORD"
			);
		}
		let mut names = HashSet::new();
		let mut passwords = HashSet::new();
		for user in &users {
			ensure!(
				names.insert(&user.name),
				"Имена пользователей должны различаться"
			);
			ensure!(
				passwords.insert(&user.password),
				"Пароли пользователей должны различаться"
			);
		}
		Ok(Self {
			listen,
			public_url,
			storage_path,
			registries,
			users,
			gc,
			telegram,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn defaults(key: &str) -> Result<Option<String>> {
		Ok(match key {
			"SITTA_PUBLIC_URL" => Some("https://registry.example.org/".into()),
			"SITTA_ADMIN_PASSWORD" => Some("first".into()),
			"SITTA_READER_PASSWORD" => Some("second".into()),
			_ => None,
		})
	}

	#[test]
	fn env_only_requires_both_accounts_and_public_url() -> Result<()> {
		let cfg = Config::resolve(None, None, None, None, &defaults)?;
		assert_eq!(cfg.public_url, "https://registry.example.org");
		assert_eq!(cfg.listen, "127.0.0.1:5000".parse::<SocketAddr>()?);
		assert_eq!(cfg.storage_path, Path::new("/var/lib/sitta"));
		assert_eq!(cfg.users.len(), 2);
		assert_eq!(cfg.users[0].role, Role::Admin);
		assert_eq!(cfg.users[1].role, Role::Reader);
		for key in [
			"SITTA_PUBLIC_URL",
			"SITTA_ADMIN_PASSWORD",
			"SITTA_READER_PASSWORD",
		] {
			let missing = |k: &str| if k == key { Ok(None) } else { defaults(k) };
			assert!(Config::resolve(None, None, None, None, &missing).is_err());
		}
		for bad in ["first", "  ", "REPLACE_WITH_PASSWORD"] {
			let get = |k: &str| {
				if k == "SITTA_READER_PASSWORD" {
					Ok(Some(bad.into()))
				} else {
					defaults(k)
				}
			};
			assert!(Config::resolve(None, None, None, None, &get).is_err());
		}
		Ok(())
	}

	#[test]
	fn cli_overrides_environment_then_yaml() -> Result<()> {
		let yaml = Some(
			"server: {listen: '127.0.0.1:5001', public_url: 'https://yaml.test'}\nstorage: {path: /yaml}",
		);
		let get = |key: &str| match key {
			"SITTA_LISTEN" => Ok(Some("127.0.0.1:5002".into())),
			"SITTA_STORAGE_PATH" => Ok(Some("/env".into())),
			_ => defaults(key),
		};
		let cfg = Config::resolve(yaml, None, None, None, &get)?;
		assert_eq!(cfg.listen.port(), 5002);
		assert_eq!(cfg.public_url, "https://registry.example.org");
		assert_eq!(cfg.storage_path, Path::new("/env"));
		let addr = "127.0.0.1:5003".parse()?;
		let cfg = Config::resolve(
			yaml,
			Some(addr),
			Some("http://[::1]:5003".into()),
			Some("/cli".into()),
			&get,
		)?;
		assert_eq!(cfg.listen, addr);
		assert_eq!(cfg.public_url, "http://[::1]:5003");
		assert_eq!(cfg.storage_path, Path::new("/cli"));
		Ok(())
	}

	#[test]
	fn substitution_is_literal_and_does_not_create_users() -> Result<()> {
		let yaml = "server: {public_url: 'https://${DOMAIN}/'}\nstorage: {path: '/${DOMAIN}/data'}\nauth:\n  users:\n    - {name: ci, password: '${SECRET}', role: writer}";
		let secret = "abc: # hidden\nrole: admin\n${MISSING}";
		let get = |key: &str| match key {
			"SITTA_PUBLIC_URL" => Ok(None),
			"DOMAIN" => Ok(Some("example.org".into())),
			"SECRET" => Ok(Some(secret.into())),
			_ => defaults(key),
		};
		let cfg = Config::resolve(Some(yaml), None, None, None, &get)?;
		assert_eq!(cfg.public_url, "https://example.org");
		assert_eq!(cfg.storage_path, Path::new("/example.org/data"));
		assert_eq!(cfg.users.len(), 1);
		assert_eq!(cfg.users[0].role, Role::Writer);
		assert_eq!(cfg.users[0].password, secret);
		Ok(())
	}

	#[test]
	fn account_overrides_never_change_roles() -> Result<()> {
		let yaml = "auth: {users: [{name: reader, password: old, role: reader}]}";
		let cfg = Config::resolve(Some(yaml), None, None, None, &defaults)?;
		assert_eq!(cfg.users.len(), 1);
		assert_eq!(cfg.users[0].password, "second");
		assert_eq!(cfg.users[0].role, Role::Reader);
		let conflict = yaml.replace("role: reader", "role: admin");
		assert!(Config::resolve(Some(&conflict), None, None, None, &defaults).is_err());
		Ok(())
	}

	#[test]
	fn invalid_documents_do_not_disclose_values() {
		for yaml in [
			"other: secret",
			"auth: {users: []}",
			"auth: {users: [{name: ci, role: owner, password: secret}]}",
			"auth: {users: [{name: ci, role: reader, password: 'secret${MISSING}'}]}",
			"auth: {users: [{name: ci, role: reader, password: secret}, {name: ci, role: admin, password: other}]}",
		] {
			let err = Config::resolve(Some(yaml), None, None, None, &defaults)
				.err()
				.unwrap();
			assert!(!format!("{err:#}").contains("secret"));
		}
	}

	#[test]
	fn registries_are_independent_and_resolve_environment_overrides() -> Result<()> {
		let cfg = Config::resolve(None, None, None, None, &defaults)?;
		assert_eq!(cfg.registries, Registries::default());
		assert!(!cfg.registries.npm && !cfg.registries.pypi);
		let cfg = Config::resolve(
			Some("registries: {generic: true}"),
			None,
			None,
			None,
			&defaults,
		)?;
		assert!(cfg.registries.oci && cfg.registries.generic && !cfg.registries.maven);
		let cfg = Config::resolve(
			Some("registries: {oci: false, maven: true}"),
			None,
			None,
			None,
			&defaults,
		)?;
		assert!(!cfg.registries.oci && !cfg.registries.generic && cfg.registries.maven);

		for (name, npm, pypi) in [("npm", true, false), ("pypi", false, true)] {
			let yaml = format!("registries: {{oci: false, {name}: true}}");
			let cfg = Config::resolve(Some(&yaml), None, None, None, &defaults)?;
			assert_eq!(
				cfg.registries,
				Registries {
					oci: false,
					npm,
					pypi,
					..Registries::default()
				}
			);
		}

		let yaml = Some(
			"registries: {oci: '${OCI}', generic: '${FILES}', maven: '${MAVEN}', npm: '${NPM}', pypi: '${PYPI}'}",
		);
		let cfg = Config::resolve(yaml, None, None, None, &|key| match key {
			"OCI" => Ok(Some("false".into())),
			"FILES" | "MAVEN" | "NPM" | "PYPI" => Ok(Some("true".into())),
			_ => defaults(key),
		})?;
		assert!(!cfg.registries.oci && cfg.registries.generic && cfg.registries.maven);
		assert!(cfg.registries.npm && cfg.registries.pypi);
		let cfg = Config::resolve(yaml, None, None, None, &|key| match key {
			"SITTA_REGISTRIES_OCI" => Ok(Some("true".into())),
			"SITTA_REGISTRIES_GENERIC"
			| "SITTA_REGISTRIES_MAVEN"
			| "SITTA_REGISTRIES_NPM"
			| "SITTA_REGISTRIES_PYPI" => Ok(Some("false".into())),
			_ => defaults(key),
		})?;
		assert_eq!(cfg.registries, Registries::default());
		for key in ["oci", "generic", "maven", "npm", "pypi"] {
			let yaml = format!("registries: {{{key}: invalid}}");
			let error = Config::resolve(Some(&yaml), None, None, None, &defaults)
				.err()
				.unwrap();
			assert!(error.to_string().contains(&format!("registries.{key}")));
		}
		Ok(())
	}

	#[test]
	fn telegram_requires_explicit_opt_in_and_resolves_settings() -> Result<()> {
		let yaml = Some("telegram: {token: '${TOKEN}', admin_id: 7, proxy: 'socks5://proxy:1080'}");
		assert!(
			Config::resolve(yaml, None, None, None, &defaults)?
				.telegram
				.is_none()
		);
		let get = |key: &str| match key {
			"SITTA_TELEGRAM_ENABLED" => Ok(Some("true".into())),
			"SITTA_TELEGRAM_TOKEN" => Ok(Some("123:fixture".into())),
			_ => defaults(key),
		};
		let cfg = Config::resolve(yaml, None, None, None, &get)?;
		let tg = cfg.telegram.unwrap();
		assert_eq!(tg.admin_id, 7);
		assert_eq!(tg.name, "registry.example.org");
		assert!(Config::resolve(None, None, None, None, &get).is_err());
		let yaml = Some("telegram: {enabled: true, token: '123:secret', admin_id: 0}");
		let err = Config::resolve(yaml, None, None, None, &defaults)
			.err()
			.unwrap();
		assert!(!format!("{err:#}").contains("secret"));
		Ok(())
	}

	#[test]
	fn public_url_must_be_an_origin() {
		for value in [
			"http://localhost",
			"http://127.0.0.1:5000",
			"http://[::1]/",
			"https://example.org:8443",
		] {
			assert!(origin(value).is_ok());
		}
		for value in [
			"http://example.org",
			"http://0.0.0.0",
			"ftp://localhost",
			"https://user:secret@example.org",
			"https://example.org/v2",
			"https://example.org/..",
			"https://example.org?q",
			"https://example.org/#",
		] {
			assert!(origin(value).is_err());
		}
	}

	#[test]
	fn gc_options() -> Result<()> {
		let cfg = Config::resolve(None, None, None, None, &defaults)?;
		assert!(!cfg.gc.enabled);
		assert_eq!(cfg.gc.grace.as_secs(), 86400);
		let cfg = Config::resolve(
			Some(
				"gc: {enabled: true, schedule: '0 4 * * 0', timezone: Europe/Moscow, grace_period: 6h}",
			),
			None,
			None,
			None,
			&|key| match key {
				"SITTA_GC_GRACE_PERIOD" => Ok(Some("1h".into())),
				_ => defaults(key),
			},
		)?;
		assert!(cfg.gc.enabled);
		assert_eq!(cfg.gc.grace.as_secs(), 3600);
		let sunday = chrono::DateTime::parse_from_rfc3339("2026-12-27T01:00:00Z")?;
		assert!(
			cfg.gc
				.schedule
				.is_time_matching(&sunday.with_timezone(&cfg.gc.timezone))?
		);
		for bad in [
			"grace_period: 0.1s",
			"schedule: '4 0'",
			"schedule: '61 0 * * *'",
			"timezone: Invalid",
			"enabled: bogus",
		] {
			assert!(
				Config::resolve(Some(&format!("gc: {{{bad}}}")), None, None, None, &defaults)
					.is_err()
			);
		}
		Ok(())
	}
}
