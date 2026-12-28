use super::{Config, Document, document, environment};
use anyhow::{Context, Result, anyhow, ensure};
use nix::{
	fcntl::OFlag,
	unistd::{Gid, Group, Uid, fchown},
};
use rand::{RngCore, rngs::OsRng};
use std::{
	fs::{self, File, Metadata, OpenOptions, Permissions},
	io::{ErrorKind, Read, Write},
	os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
	path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub fn password() -> String {
	let mut bytes = [0; 32];
	OsRng.fill_bytes(&mut bytes);
	hex::encode(bytes)
}

fn editable(text: Option<&str>) -> Result<(Document, bool)> {
	let mut doc = document(text)?;
	let implicit = doc.auth == super::Auth::default();
	if implicit {
		for user in &mut doc.auth.users {
			user.password = format!("${{SITTA_{}_PASSWORD}}", user.name.to_ascii_uppercase());
		}
	}
	Ok((doc, implicit))
}

pub struct Editor {
	path: PathBuf,
	original: Option<String>,
	saved: Document,
	implicit_auth: bool,
	pub doc: Document,
}

impl Editor {
	pub fn open(path: &Path) -> Result<Self> {
		let path = std::path::absolute(path)?;
		let original = read(&path)?.map(|(text, _)| text);
		let (saved, implicit_auth) = editable(original.as_deref())?;
		let mut doc = saved.clone();
		if original.is_none() {
			doc.server.public_url = Some("http://127.0.0.1:5000".into());
			for user in &mut doc.auth.users {
				user.password = password();
			}
		}
		Ok(Self {
			path,
			original,
			saved,
			implicit_auth,
			doc,
		})
	}

	pub fn is_new(&self) -> bool {
		self.original.is_none()
	}

	pub fn dirty(&self) -> bool {
		self.is_new() || self.doc != self.saved
	}

	pub fn changes(&self) -> Vec<String> {
		let mut lines = Vec::new();
		if self.is_new() {
			lines.push("Создание файла конфигурации".into());
		}
		for ((key, before), (_, after)) in fields(&self.saved).into_iter().zip(fields(&self.doc)) {
			if before == after {
				continue;
			}
			let show = |value: &Option<String>| match value {
				None => "—".into(),
				Some(_) if matches!(key, "telegram.token" | "telegram.proxy") => "••••".into(),
				Some(s) => format!("{s:?}"),
			};
			lines.push(format!("{key}   {} → {}", show(before), show(after)));
		}
		let mut old = self
			.saved
			.auth
			.users
			.iter()
			.filter(|_| !self.is_new())
			.map(|user| (&user.name, user))
			.collect::<std::collections::BTreeMap<_, _>>();
		for user in &self.doc.auth.users {
			let name = &user.name;
			let Some(before) = old.remove(name) else {
				lines.push(format!(
					"Добавление пользователя {name:?} ({:?})",
					user.role
				));
				continue;
			};
			if before.role != user.role {
				lines.push(format!(
					"Роль {name:?}   {:?} → {:?}",
					before.role, user.role
				));
			}
			if before.password != user.password {
				lines.push(format!("Изменение пароля {name:?}"));
			}
		}
		for name in old.keys() {
			lines.push(format!("Удаление пользователя {name:?}"));
		}
		if lines.is_empty() && self.dirty() {
			lines.push("Порядок пользователей".into());
		}
		lines
	}

	fn service_config(&self) -> bool {
		self.path.file_name().is_some_and(|p| p == "config.yaml")
			&& self.path.parent().is_some_and(|dir| {
				dir == Path::new("/etc/sitta")
					|| dir
						.canonicalize()
						.is_ok_and(|p| p == Path::new("/etc/sitta"))
			})
	}

	fn check(&self, yaml: &str) -> Result<Config> {
		// Установленная служба не наследует переменные из сеанса администратора.
		if self.service_config() {
			Config::resolve(Some(yaml), None, None, None, &|_| Ok(None))
		} else {
			Config::resolve(Some(yaml), None, None, None, &environment)
		}
	}

	fn yaml(&self) -> Result<String> {
		let mut doc = self.doc.clone();
		if self.implicit_auth && doc.auth == self.saved.auth {
			doc.auth = super::Auth::default();
		}
		let text =
			serde_saphyr::to_string(&doc).map_err(|_| anyhow!("Не удалось сформировать YAML"))?;
		ensure!(
			document(Some(&text))? == doc,
			"При записи YAML изменились значения полей"
		);
		Ok(text)
	}

	pub fn validate(&self) -> Result<Config> {
		self.check(&self.yaml()?)
	}

	pub fn save(&mut self) -> Result<()> {
		let text = self.yaml()?;
		self.check(&text)?;
		if self.dirty() {
			self.write(text)?;
		}
		Ok(())
	}

	fn backup(&self) -> PathBuf {
		self.path.with_added_extension("bak")
	}

	pub fn has_backup(&self) -> bool {
		!self.is_new() && self.backup().symlink_metadata().is_ok_and(|m| m.is_file())
	}

	pub fn rollback(&mut self) -> Result<()> {
		ensure!(
			!self.dirty(),
			"Сначала нужно отменить или сохранить изменения"
		);
		let (text, _) = read(&self.backup())?.context("Нет резервной копии")?;
		self.check(&text)?;
		self.write(text)
	}

	fn write(&mut self, text: String) -> Result<()> {
		let dir = self.path.parent().context("Не задан путь к конфигурации")?;
		if self.is_new() {
			fs::DirBuilder::new()
				.recursive(true)
				.mode(0o700)
				.create(dir)?;
		}
		let lock = File::open(dir)?;
		lock.try_lock().context("Каталог конфигурации занят")?;
		let current = read(&self.path)?;
		ensure!(
			current.as_ref().map(|(yaml, _)| yaml) == self.original.as_ref(),
			"Файл конфигурации изменён извне, требуется повторное открытие"
		);
		let mut next = NamedTempFile::new_in(dir)?;
		next.write_all(text.as_bytes())?;
		let mode = if let Some((_, meta)) = &current {
			fchown(
				next.as_file(),
				Some(Uid::from_raw(meta.uid())),
				Some(Gid::from_raw(meta.gid())),
			)?;
			meta.mode() & 0o640
		} else if self.service_config()
			&& let Some(group) = Group::from_name("sitta")?
		{
			fchown(next.as_file(), Some(Uid::from_raw(0)), Some(group.gid))?;
			0o640
		} else {
			0o600
		};
		next.as_file()
			.set_permissions(Permissions::from_mode(mode))?;
		next.as_file().sync_all()?;
		if let Some((yaml, _)) = current {
			let backup = self.backup();
			ensure!(
				!backup.symlink_metadata().is_ok_and(|m| !m.is_file()),
				"Путь резервной копии занят"
			);
			let mut previous = NamedTempFile::new_in(dir)?;
			previous.write_all(yaml.as_bytes())?;
			previous.as_file().sync_all()?;
			previous
				.persist(backup)
				.context("Не удалось сохранить резервную копию")?;
			lock.sync_all()?;
			next.persist(&self.path)
				.context("Не удалось заменить конфигурацию")?;
		} else {
			next.persist_noclobber(&self.path)
				.context("Не удалось создать конфигурацию")?;
		}
		(self.saved, self.implicit_auth) = editable(Some(&text))?;
		self.doc = self.saved.clone();
		self.original = Some(text);
		lock.sync_all()?;
		Ok(())
	}
}

macro_rules! settings {
	($($group:ident.$field:ident),+ $(,)?) => {
		pub(crate) fn fields(doc: &Document) -> [(&'static str, &Option<String>); 17] {
			[$((concat!(stringify!($group), ".", stringify!($field)), &doc.$group.$field)),+]
		}

		pub(crate) fn set_field(doc: &mut Document, key: &str, value: Option<String>) {
			match key {
				$(concat!(stringify!($group), ".", stringify!($field)) => doc.$group.$field = value,)+
				_ => unreachable!("Неизвестный параметр {key}"),
			}
		}
	};
}

settings!(
	server.listen,
	server.public_url,
	storage.path,
	registries.oci,
	registries.generic,
	registries.maven,
	registries.npm,
	registries.pypi,
	gc.enabled,
	gc.schedule,
	gc.timezone,
	gc.grace_period,
	telegram.enabled,
	telegram.token,
	telegram.admin_id,
	telegram.proxy,
	telegram.name,
);

fn read(path: &Path) -> Result<Option<(String, Metadata)>> {
	let mut file = match OpenOptions::new()
		.read(true)
		.custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
		.open(path)
	{
		Ok(file) => file,
		Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
		Err(e) => return Err(e).context("Не удалось открыть файл конфигурации"),
	};
	let meta = file.metadata()?;
	ensure!(meta.is_file(), "Для конфигурации нужен обычный файл");
	let mut text = String::new();
	file.read_to_string(&mut text)?;
	Ok(Some((text, meta)))
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::os::unix::fs::symlink;
	use tempfile::tempdir;

	#[test]
	fn new_config_is_a_private_draft_until_saved() -> Result<()> {
		let dir = tempdir()?;
		let path = dir.path().join("settings/config.yaml");
		let mut editor = Editor::open(&path)?;
		assert!(editor.is_new() && editor.dirty());
		assert!(!editor.has_backup());
		assert!(!path.parent().unwrap().exists());
		let preview = editor.changes().join("\n");
		let users = &editor.doc.auth.users;
		assert_eq!(users.len(), 2);
		assert_ne!(users[0].password, users[1].password);
		for user in users {
			assert_eq!(user.password.len(), 64);
			assert!(!preview.contains(&user.password));
		}
		assert_eq!(editor.validate()?.public_url, "http://127.0.0.1:5000");
		editor.save()?;
		assert!(!editor.is_new() && !editor.dirty());
		assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
		assert_eq!(path.parent().unwrap().metadata()?.mode() & 0o777, 0o700);
		editor.save()?;
		assert!(!editor.has_backup());
		assert!(Editor::open(&path)?.doc == editor.doc);
		Ok(())
	}

	#[test]
	fn save_keeps_references_and_owner_and_rollback_restores_exact_yaml() -> Result<()> {
		let dir = tempdir()?;
		let path = dir.path().join("config.yaml");
		let original = r#"# Исходное оформление
server: {public_url: https://registry.example.org}
auth: {users: [{name: ci, role: writer, password: '${PATH}'}]}
"#;
		fs::write(&path, original)?;
		fs::set_permissions(&path, Permissions::from_mode(0o640))?;
		let before = path.metadata()?;
		let mut editor = Editor::open(&path)?;
		editor.doc.server.listen = Some("127.0.0.1:5050".into());
		editor.doc.storage.path = Some("data: #1".into());
		editor.doc.gc.enabled = Some("true".into());
		editor.doc.gc.schedule = Some("0 4 * * 0".into());
		editor.doc.gc.timezone = Some("Europe/Moscow".into());
		editor.doc.gc.grace_period = Some("6h".into());
		editor.doc.telegram.enabled = Some("true".into());
		editor.doc.telegram.token = Some("123:private_token".into());
		editor.doc.telegram.proxy = Some("socks5://u:private_proxy@proxy:1080".into());
		editor.doc.telegram.admin_id = Some("7".into());
		editor.doc.telegram.name = Some("Мой реестр".into());
		let preview = editor.changes().join("\n");
		assert!(!preview.contains("private"));
		assert!(preview.contains("telegram.token") && preview.contains("telegram.proxy"));
		let expected = editor.doc.clone();
		let cfg = editor.validate()?;
		assert_eq!(cfg.users[0].password, std::env::var("PATH")?);
		assert_eq!(cfg.telegram.unwrap().admin_id, 7);
		assert!(cfg.gc.enabled);
		editor.save()?;
		let after = path.metadata()?;
		assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
		assert_eq!(after.mode() & 0o777, 0o640);
		assert!(editor.has_backup());
		assert_eq!(editor.backup().metadata()?.mode() & 0o777, 0o600);
		assert_eq!(fs::read_to_string(editor.backup())?, original);
		let saved = fs::read_to_string(&path)?;
		assert!(saved.contains("${PATH}"));
		assert!(!saved.contains(&std::env::var("PATH")?));
		let mut reopened = Editor::open(&path)?;
		assert!(reopened.doc == expected);
		reopened.rollback()?;
		assert_eq!(fs::read_to_string(&path)?, original);
		assert_eq!(fs::read_to_string(reopened.backup())?, saved);
		assert!(!reopened.dirty());
		assert!(!reopened.validate()?.gc.enabled);
		Ok(())
	}

	#[test]
	fn implicit_accounts_and_field_references_survive_serialization() -> Result<()> {
		let dir = tempdir()?;
		let path = dir.path().join("config.yaml");
		fs::write(&path, "server: {public_url: https://registry.example.org}")?;
		let mut editor = Editor::open(&path)?;
		assert_eq!(editor.doc.auth.users[0].password, "${SITTA_ADMIN_PASSWORD}");
		assert_eq!(
			editor.doc.auth.users[1].password,
			"${SITTA_READER_PASSWORD}"
		);
		let text = editor.yaml()?;
		let err = Config::resolve(Some(&text), None, None, None, &|_| Ok(None))
			.err()
			.unwrap();
		assert_eq!(
			err.to_string(),
			"Задайте пароли пользователей через auth.users или SITTA_ADMIN_PASSWORD и SITTA_READER_PASSWORD"
		);
		for (key, _) in fields(&editor.saved) {
			set_field(&mut editor.doc, key, Some(format!("value-{key}")));
		}
		let text = editor.yaml()?;
		assert!(!text.contains("auth:"));
		for (key, value) in fields(&document(Some(&text))?) {
			assert_eq!(value.as_ref().unwrap(), &format!("value-{key}"));
		}
		Ok(())
	}

	#[test]
	fn registry_references_survive_draft_changes() -> Result<()> {
		let dir = tempdir()?;
		let path = dir.path().join("config.yaml");
		fs::write(
			&path,
			"registries: {oci: '${IMAGES}', generic: '${FILES}', maven: '${MAVEN}', npm: '${NPM}', pypi: '${PYPI}'}",
		)?;
		let mut editor = Editor::open(&path)?;
		editor.doc.storage.path = Some("data".into());
		let text = editor.yaml()?;
		assert!(
			text.contains("${IMAGES}")
				&& text.contains("${FILES}")
				&& text.contains("${MAVEN}")
				&& text.contains("${NPM}")
				&& text.contains("${PYPI}")
		);
		assert_eq!(editor.changes().len(), 1);
		Ok(())
	}

	#[test]
	fn removing_one_account_does_not_list_other_users_as_modified() -> Result<()> {
		let dir = tempdir()?;
		let mut editor = Editor::open(&dir.path().join("config.yaml"))?;
		editor.save()?;
		editor.doc.auth.users.remove(0);
		let preview = editor.changes();
		assert_eq!(preview.len(), 1);
		assert!(preview[0].contains("admin") && !preview[0].contains("reader"));
		Ok(())
	}

	#[test]
	fn installed_config_does_not_inherit_the_editors_environment() -> Result<()> {
		let dir = tempdir()?;
		let mut editor = Editor::open(&dir.path().join("config.yaml"))?;
		editor.path = "/etc/sitta/config.yaml".into();
		editor.doc.auth.users[0].password = "${PATH}".into();
		assert!(editor.validate().is_err());
		Ok(())
	}

	#[test]
	fn invalid_or_stale_edits_and_broken_backup_leave_config_unchanged() -> Result<()> {
		let dir = tempdir()?;
		let path = dir.path().join("config.yaml");
		let mut editor = Editor::open(&path)?;
		editor.save()?;
		let original = fs::read_to_string(&path)?;
		let mut other = Editor::open(&path)?;
		editor.doc.auth.users[0].password = editor.doc.auth.users[1].password.clone();
		assert!(editor.save().is_err());
		assert_eq!(fs::read_to_string(&path)?, original);
		assert!(!editor.has_backup());
		editor.doc.auth.users[0].password = "new: #private".into();
		assert!(!editor.changes().join("\n").contains("private"));
		editor.save()?;
		let saved = fs::read_to_string(&path)?;
		other.doc.gc.enabled = Some("true".into());
		assert!(other.save().is_err());
		assert_eq!(fs::read_to_string(&path)?, saved);
		assert_eq!(fs::read_to_string(editor.backup())?, original);
		fs::write(editor.backup(), "auth: {users: []}")?;
		assert!(editor.rollback().is_err());
		assert_eq!(fs::read_to_string(&path)?, saved);
		Ok(())
	}

	#[test]
	fn symlinks_are_not_followed() -> Result<()> {
		let dir = tempdir()?;
		let path = dir.path().join("config.yaml");
		let mut editor = Editor::open(&path)?;
		editor.save()?;
		symlink(&path, editor.backup())?;
		assert!(Editor::open(&editor.backup()).is_err());
		assert!(!editor.has_backup());
		assert!(editor.rollback().is_err());
		editor.doc.gc.enabled = Some("true".into());
		assert!(editor.save().is_err());
		assert!(!Editor::open(&path)?.validate()?.gc.enabled);
		Ok(())
	}
}
