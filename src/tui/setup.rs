use crate::{
	config::{
		Role, User,
		edit::{self, Editor},
	},
	telegram,
};
use anyhow::{Context, Result, ensure};
use crossterm::event::{KeyCode::*, KeyEvent, KeyModifiers};
use futures_util::FutureExt;
use ratatui::{
	Frame,
	layout::{Constraint::*, Layout, Position, Rect},
	style::{Color::*, Stylize},
	text::Line,
	widgets::{Block, List, ListState, Padding, Paragraph, Wrap},
};
use std::path::Path;
use tokio_util::task::AbortOnDropHandle;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
	Server,
	Users,
	Schedule,
	Telegram,
	Review,
}
use Step::*;

const STEPS: [(Step, &str); 5] = [
	(Server, "Сервер"),
	(Users, "Пользователи"),
	(Schedule, "Очистка"),
	(Telegram, "Telegram"),
	(Review, "Проверка"),
];

pub(super) enum Outcome {
	Stay,
	Back,
	Saved(String),
}

#[derive(Clone, Copy)]
enum Confirm {
	Save,
	Discard,
	Rollback,
	Delete,
	Generate,
	Test(i64),
}

struct Input {
	text: String,
	pos: usize,
	clear: bool,
}

impl Input {
	fn new(text: &str) -> Self {
		Self {
			text: text.into(),
			pos: text.len(),
			clear: false,
		}
	}

	fn insert(&mut self, text: &str) {
		if !text.chars().any(char::is_control) {
			self.text.insert_str(self.pos, text);
			self.pos += text.len();
		}
	}

	fn key(&mut self, key: KeyEvent) {
		let left = self.text[..self.pos]
			.char_indices()
			.next_back()
			.map_or(0, |(p, _)| p);
		let right = self.pos
			+ self.text[self.pos..]
				.chars()
				.next()
				.map_or(0, char::len_utf8);
		match key.code {
			Home => self.pos = 0,
			End => self.pos = self.text.len(),
			Left => self.pos = left,
			Right => self.pos = right,
			Backspace => {
				self.text.replace_range(left..self.pos, "");
				self.pos = left;
			}
			Delete => self.text.replace_range(self.pos..right, ""),
			Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
				*self = Self::new("");
				self.clear = true;
			}
			Char(c)
				if !key
					.modifiers
					.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
			{
				self.insert(&c.to_string())
			}
			_ => (),
		}
	}

	fn draw(&self, frame: &mut Frame, area: Rect, masked: bool) {
		let display = |s: &str| {
			if masked {
				"•".repeat(s.chars().count())
			} else {
				clean(s)
			}
		};
		let before = display(&self.text[..self.pos]);
		let after = display(&self.text[self.pos..]);
		let start = before
			.char_indices()
			.rev()
			.nth(area.width as usize)
			.map_or(0, |(p, _)| p);
		let mut visible = &before[start..];
		let mut width = visible.width();
		while width >= area.width as usize && !visible.is_empty() {
			let next = &visible[visible.chars().next().unwrap().len_utf8()..];
			width = next.width();
			visible = next;
		}
		frame.render_widget(
			Paragraph::new(format!("{visible}{after}"))
				.black()
				.on_cyan(),
			area,
		);
		frame.set_cursor_position(Position::new(area.x + width as u16, area.y));
	}
}

struct Field<'a> {
	key: &'static str,
	label: &'static str,
	value: Option<&'a str>,
	default: &'static str,
	hint: &'static str,
}

fn field<'a>(key: &'static str, value: Option<&'a str>) -> Field<'a> {
	let (label, default, hint) = match key {
		"server.listen" => (
			"Адрес и порт",
			"127.0.0.1:5000",
			"Внутренний HTTP-адрес. Для внешнего доступа нужен обратный прокси с HTTPS.",
		),
		"server.public_url" => (
			"Внешний URL",
			"обязателен",
			"Адрес без пути, например https://registry.example.org. HTTP допустим только локально.",
		),
		"storage.path" => (
			"Каталог данных",
			"/var/lib/sitta",
			"Смена пути не переносит данные. Для службы systemd запись разрешена в /var/lib/sitta.",
		),
		"registries.oci" => (
			"Образы OCI",
			"true",
			"Пробел переключает доступ через Docker и другие клиенты OCI. При отключении образы сохраняются.",
		),
		"registries.generic" => (
			"Файлы Generic",
			"false",
			"Пробел переключает доступ к файлам через /generic/. При отключении файлы сохраняются.",
		),
		"registries.maven" => (
			"Maven / Gradle",
			"false",
			"Пробел переключает доступ к релизам и снапшотам Maven. При отключении артефакты сохраняются.",
		),
		"registries.npm" => (
			"npm",
			"false",
			"Пробел переключает доступ к пакетам npm через /npm/. При отключении пакеты сохраняются.",
		),
		"registries.pypi" => (
			"PyPI",
			"false",
			"Пробел переключает доступ к пакетам Python. При отключении пакеты сохраняются.",
		),
		"gc.enabled" => (
			"Автоочистка",
			"false",
			"Пробел переключает true/false. Enter позволяет задать ссылку на переменную.",
		),
		"gc.schedule" => (
			"Расписание",
			"0 4 * * 0",
			"Пять полей cron. По умолчанию каждое воскресенье в 04:00.",
		),
		"gc.timezone" => (
			"Часовой пояс",
			"UTC",
			"Часовой пояс расписания, например Europe/Moscow.",
		),
		"gc.grace_period" => (
			"Срок защиты",
			"24h",
			"Время защиты объектов и загрузок при любой очистке. 0s отключает защиту.",
		),
		"telegram.enabled" => (
			"Telegram-бот",
			"false",
			"Пробел переключает true/false. Для бота нужны токен и ID администратора.",
		),
		"telegram.token" => (
			"Токен",
			"не задан",
			"Токен отдельного бота. Значение скрыто.",
		),
		"telegram.admin_id" => (
			"ID администратора",
			"не задан",
			"Положительный числовой ID личного чата с ботом.",
		),
		"telegram.proxy" => (
			"Прокси",
			"без прокси",
			"socks5://[user:password@]host:port. Значение скрыто.",
		),
		"telegram.name" => (
			"Имя реестра",
			"хост из URL",
			"Подпись уведомлений. Клавиша t отправляет пробное сообщение с текущими настройками.",
		),
		"name" => ("Имя", "", "Уникальное имя без пробелов и двоеточий."),
		"role" => (
			"Роль",
			"",
			"Enter меняет роль. reader — чтение, writer и admin — публикация. Удалять файлы Generic может только admin.",
		),
		"password" => (
			"Пароль",
			"",
			"Enter — замена, g — новый случайный пароль, F2 — показать значение из YAML.",
		),
		_ => unreachable!(),
	};
	Field {
		key,
		label,
		value,
		default,
		hint,
	}
}

impl Field<'_> {
	fn secret(&self) -> bool {
		matches!(self.key, "password" | "telegram.token" | "telegram.proxy")
	}

	fn line(&self) -> Line<'static> {
		let text = match self.value {
			Some(s) if self.secret() && !s.is_empty() => "••••••••".to_string().into(),
			Some(s) => clean(s).into(),
			None => format!("{} · по умолчанию", self.default).dark_gray(),
		};
		Line::from(vec![format!("{:<21}", self.label).into(), text])
	}
}

fn clean(s: &str) -> String {
	s.chars()
		.map(|c| if c.is_control() { '�' } else { c })
		.collect()
}

fn role(role: Role) -> &'static str {
	match role {
		Role::Reader => "reader",
		Role::Writer => "writer",
		Role::Admin => "admin",
	}
}

pub(super) struct Form {
	editor: Editor,
	system: bool,
	standalone: bool,
	step: Step,
	selected: usize,
	user: Option<(usize, User)>,
	input: Option<Input>,
	reveal: bool,
	confirm: Option<Confirm>,
	message: Option<(String, bool)>,
	test: Option<AbortOnDropHandle<Result<()>>>,
}

impl Form {
	pub(super) fn open(path: &Path, step: Step, standalone: bool) -> Result<Self> {
		Ok(Self {
			editor: Editor::open(path)?,
			system: path == Path::new(super::CONFIG),
			standalone,
			step,
			selected: 0,
			user: None,
			input: None,
			reveal: false,
			confirm: None,
			message: None,
			test: None,
		})
	}

	fn users(&self) -> &[User] {
		&self.editor.doc.auth.users
	}

	fn fields(&self) -> Vec<Field<'_>> {
		if let Some((_, user)) = &self.user {
			return vec![
				field("name", Some(&user.name)),
				field("role", Some(role(user.role))),
				field("password", Some(&user.password)),
			];
		}
		edit::fields(&self.editor.doc)
			.into_iter()
			.filter(|(key, _)| match self.step {
				Server => {
					key.starts_with("server.")
						|| key.starts_with("storage.")
						|| key.starts_with("registries.")
				}
				Schedule => key.starts_with("gc."),
				Telegram => key.starts_with("telegram."),
				_ => false,
			})
			.map(|(key, value)| field(key, value.as_deref()))
			.collect()
	}

	fn set(&mut self, key: &'static str, text: String) {
		match &mut self.user {
			Some((_, user)) => match key {
				"name" => user.name = text,
				"password" => user.password = text,
				_ => unreachable!(),
			},
			None => edit::set_field(
				&mut self.editor.doc,
				key,
				(!text.is_empty()).then_some(text),
			),
		}
	}

	fn go(&mut self, step: Step) {
		self.step = step;
		self.selected = 0;
		if self.step == Review {
			self.message = Some(match self.editor.validate() {
				Ok(config) => {
					let note = if self.system && !config.storage_path.starts_with("/var/lib/sitta")
					{
						"Вне /var/lib/sitta службе systemd понадобится разрешение на запись. Данные не переносятся."
					} else if self.system {
						"Настройки корректны. Для службы проверяется только YAML."
					} else {
						"Настройки корректны. При проверке переменные окружения имеют приоритет над YAML."
					};
					(note.into(), false)
				}
				Err(e) => (format!("{e:#}"), true),
			});
		}
	}

	fn edit_user(&mut self) {
		let index = self.selected;
		let user = self.users().get(index).cloned().unwrap_or_else(|| User {
			name: String::new(),
			role: Role::Reader,
			password: edit::password(),
		});
		self.user = Some((index, user));
		self.selected = 0;
	}

	fn finish_user(&mut self, apply: bool) {
		let (index, user) = self.user.take().unwrap();
		self.selected = index;
		if apply {
			let users = &mut self.editor.doc.auth.users;
			if index == users.len() {
				users.push(user);
			} else {
				users[index] = user;
			}
		}
	}

	fn finish(&mut self, rollback: bool) -> Result<Outcome> {
		let changed = self.editor.dirty() || rollback;
		if rollback {
			self.editor.rollback()?;
		} else {
			self.editor.save()?;
		}
		let config = self.editor.validate()?;
		let status = match (changed, rollback) {
			(false, _) => "Настройки корректны, изменений нет.",
			(_, true) => "Предыдущая конфигурация восстановлена.",
			_ => "Настройки сохранены.",
		};
		let note = if changed {
			"\nДля применения изменений работающему реестру нужен перезапуск."
		} else {
			""
		};
		let mut message = format!("{status}{note}");
		let active = config.registries;
		if !(active.oci || active.generic || active.maven || active.npm || active.pypi) {
			message.push_str("\n\nВсе реестры отключены. Доступно локальное управление.");
			return Ok(Outcome::Saved(message));
		}
		if !self.standalone {
			// В узкой панели меню общий адрес помещается один раз.
			message.push_str(&format!("\n{}", config.public_url));
			for (enabled, paths) in [
				(active.oci, "\nOCI     /v2/"),
				(active.generic, "\nGeneric /generic/"),
				(
					active.maven,
					"\nMaven   /maven/releases/\n        /maven/snapshots/",
				),
				(active.npm, "\nnpm     /npm/"),
				(
					active.pypi,
					"\nPyPI    /pypi/simple/\n        /pypi/upload/",
				),
			] {
				if enabled {
					message.push_str(paths);
				}
			}
			return Ok(Outcome::Saved(message));
		}
		if config.registries.oci {
			let host = config
				.public_url
				.split_once("://")
				.context("В URL отсутствует схема")?
				.1;
			message.push_str(&format!(
				"\n\ndocker login {host}\ndocker push {host}/team/my-app:latest\ndocker pull {host}/team/my-app:latest"
			));
		}
		if config.registries.generic {
			message.push_str(&format!(
				"\n\nПример адреса файла Generic — {}/generic/builds/app.zip",
				config.public_url
			));
		}
		if config.registries.maven {
			message.push_str(&format!(
				"\n\nMaven / Gradle\nРелизы — {0}/maven/releases/\nСнапшоты — {0}/maven/snapshots/",
				config.public_url
			));
		}
		if config.registries.npm {
			message.push_str(&format!("\n\nnpm — {}/npm/", config.public_url));
		}
		if config.registries.pypi {
			message.push_str(&format!(
				"\n\nPyPI\nИндекс — {0}/pypi/simple/\nПубликация — {0}/pypi/upload/",
				config.public_url
			));
		}
		Ok(Outcome::Saved(message))
	}

	fn confirm(&mut self, action: Confirm) -> Result<Outcome> {
		match action {
			Confirm::Discard => return Ok(Outcome::Back),
			Confirm::Save => return self.finish(false),
			Confirm::Rollback => return self.finish(true),
			Confirm::Delete => {
				self.editor.doc.auth.users.remove(self.selected);
			}
			Confirm::Generate => {
				self.set("password", edit::password());
				self.message = Some((
					"Создан новый пароль. F2 показывает его до следующего нажатия.".into(),
					false,
				));
			}
			Confirm::Test(_) => {
				let settings = self.editor.validate()?.telegram.context("Бот отключён")?;
				self.test = Some(AbortOnDropHandle::new(tokio::spawn(
					telegram::test_message(settings),
				)));
			}
		}
		Ok(Outcome::Stay)
	}

	pub(super) fn poll(&mut self) -> bool {
		let Some(result) = self.test.as_mut().and_then(|task| task.now_or_never()) else {
			return false;
		};
		self.test = None;
		self.message = Some(match result.context("Проверка прервана").and_then(|r| r)
		{
			Ok(()) => ("Telegram принял пробное сообщение.".into(), false),
			Err(e) => (e.to_string(), true),
		});
		true
	}

	pub(super) fn paste(&mut self, text: &str) {
		if let Some(input) = &mut self.input {
			input.insert(text.trim_end_matches(['\n', '\r']));
		}
	}

	pub(super) fn key(&mut self, key: KeyEvent) -> Outcome {
		self.message = None;
		self.handle(key).unwrap_or_else(|e| {
			self.message = Some((format!("{e:#}"), true));
			Outcome::Stay
		})
	}

	fn handle(&mut self, key: KeyEvent) -> Result<Outcome> {
		if self.reveal {
			self.reveal = false;
			return Ok(Outcome::Stay);
		}
		if let Some(action) = self.confirm {
			match key.code {
				Char('y' | 'д' | 'Y' | 'Д') => {
					self.confirm = None;
					return self.confirm(action);
				}
				Esc | Char('n' | 'н' | 'q') => self.confirm = None,
				_ => (),
			}
			return Ok(Outcome::Stay);
		}
		if let Some(mut input) = self.input.take() {
			match key.code {
				Esc => (),
				Enter => {
					let fields = self.fields();
					let item = &fields[self.selected];
					if !item.secret() || !input.text.is_empty() || input.clear {
						self.set(item.key, input.text);
					}
				}
				_ => {
					input.key(key);
					self.input = Some(input);
				}
			}
			return Ok(Outcome::Stay);
		}
		let fields = self.fields();
		let current = fields.get(self.selected);
		let last = match self.step {
			Users if self.user.is_none() => self.users().len() + 1,
			Review => self.editor.changes().len().saturating_sub(1),
			_ => fields.len(),
		};
		match key.code {
			Up => self.selected = self.selected.saturating_sub(1),
			Down => self.selected = (self.selected + 1).min(last),
			Home => self.selected = 0,
			End => self.selected = last,
			Esc | Char('q') if self.user.is_some() => self.finish_user(false),
			Esc | Char('q') => {
				if !self.editor.dirty() {
					return Ok(Outcome::Back);
				}
				self.confirm = Some(Confirm::Discard);
			}
			Char('s') if self.user.is_some() => self.finish_user(true),
			Char('s') if self.step != Review => self.go(Review),
			Char('s') | Enter if self.step == Review => {
				self.editor.validate()?;
				self.confirm = Some(Confirm::Save);
			}
			Char('b') if self.step == Review => {
				ensure!(!self.editor.dirty(), "Для отката нужен чистый черновик");
				ensure!(self.editor.has_backup(), "Нет резервной копии");
				self.confirm = Some(Confirm::Rollback);
			}
			Tab | Right if self.user.is_none() && self.step != Review => {
				self.go(STEPS[self.step as usize + 1].0)
			}
			BackTab | Left if self.user.is_none() && self.step != Server => {
				self.go(STEPS[self.step as usize - 1].0)
			}
			Char('a') if self.step == Users && self.user.is_none() => {
				self.selected = self.users().len();
				self.edit_user();
			}
			Delete
				if self.step == Users
					&& self.user.is_none()
					&& self.selected < self.users().len() =>
			{
				self.confirm = Some(Confirm::Delete);
			}
			Char('t') if self.step == Telegram && self.test.is_none() => {
				let settings = self.editor.validate()?.telegram.context("Бот отключён")?;
				self.confirm = Some(Confirm::Test(settings.admin_id));
			}
			Char('g') if current.is_some_and(|f| f.key == "password") => {
				self.confirm = Some(Confirm::Generate)
			}
			F(2) if current.is_some_and(|f| f.key == "password") => self.reveal = true,
			Char(' ')
				if current.is_some_and(|f| {
					matches!(
						f.key,
						"registries.oci"
							| "registries.generic"
							| "registries.maven"
							| "registries.npm"
							| "registries.pypi"
							| "gc.enabled"
							| "telegram.enabled"
					)
				}) =>
			{
				let item = current.unwrap();
				self.set(
					item.key,
					(item.value.unwrap_or(item.default) != "true").to_string(),
				);
			}
			Enter if self.selected == last && self.user.is_some() => self.finish_user(true),
			Enter if self.selected == last => self.go(STEPS[self.step as usize + 1].0),
			Enter if self.step == Users && self.user.is_none() => self.edit_user(),
			Enter => {
				let item = current.unwrap();
				if item.key == "role" {
					let user = &mut self.user.as_mut().unwrap().1;
					user.role = match user.role {
						Role::Reader => Role::Writer,
						Role::Writer => Role::Admin,
						Role::Admin => Role::Reader,
					};
				} else {
					self.input = Some(Input::new(if item.secret() {
						""
					} else {
						item.value.unwrap_or_default()
					}));
				}
			}
			_ => (),
		}
		Ok(Outcome::Stay)
	}

	pub(super) fn help(&self) -> &'static str {
		if self.reveal {
			return "Любая клавиша скрывает пароль";
		}
		if self.confirm.is_some() {
			return "y/д Подтвердить   Esc Отмена";
		}
		if self.input.is_some() {
			return "Enter Принять   Ctrl+U Очистить   Esc Отмена";
		}
		if self.user.is_some() {
			return "↑↓ Поле   Enter Изменить   s Принять   Esc Отмена";
		}
		match self.step {
			Review => "↑↓ Список   ← Назад   Enter Сохранить   b Откат   Esc Выход",
			Users => "↑↓ Выбор  Enter Открыть  a Добавить  Del Удалить  ←→ Шаг  Esc",
			Telegram => "↑↓ Поле  Enter Правка  t Тест  ←→ Шаг  s Проверка  Esc Выход",
			_ => "↑↓ Поле   Enter Правка   ←→ Шаг   s Проверка   Esc Выход",
		}
	}

	fn prompt(&self, action: Confirm) -> String {
		match action {
			Confirm::Discard => "Выйти без сохранения изменений?".into(),
			Confirm::Save if !self.editor.dirty() => "Завершить настройку без изменений?".into(),
			Confirm::Save if self.editor.is_new() => "Создать файл конфигурации?".into(),
			Confirm::Save => "Сохранить YAML? Предыдущий файл останется в .bak. Комментарии и форматирование в новом файле не сохраняются.".into(),
			Confirm::Rollback => "Восстановить YAML из .bak? Текущий файл станет резервной копией.".into(),
			Confirm::Delete => format!("Убрать пользователя «{}» из черновика?", clean(&self.users()[self.selected].name)),
			Confirm::Generate => "Заменить пароль в черновике случайным?".into(),
			Confirm::Test(id) => format!("Отправить пробное сообщение в Telegram администратору {id}? Используются настройки черновика."),
		}
	}

	pub(super) fn draw(&self, frame: &mut Frame, area: Rect) {
		let index = self.step as usize;
		let title = format!(
			" Настройка · {} из 5 · {}{} ",
			index + 1,
			STEPS[index].1,
			if self.editor.dirty() { " *" } else { "" }
		);
		let block = Block::bordered()
			.border_style(Cyan)
			.title(title)
			.padding(Padding::horizontal(1));
		let inner = block.inner(area);
		frame.render_widget(block, area);
		let [tabs, body, info] = Layout::vertical([Length(2), Min(1), Length(4)]).areas(inner);
		frame.render_widget(
			Line::from(
				STEPS
					.iter()
					.map(|(step, title)| {
						let tab = format!(" {title} ");
						if *step == self.step {
							tab.black().on_cyan()
						} else {
							tab.dark_gray()
						}
					})
					.collect::<Vec<_>>(),
			),
			tabs,
		);
		let fields = self.fields();
		let current = fields.get(self.selected);
		let mut rows: Vec<Line> = fields.iter().map(Field::line).collect();
		if self.user.is_some() {
			rows.push("Принять в черновик →".green().into());
		} else if self.step == Review {
			rows.extend(self.editor.changes().into_iter().map(Line::raw));
			if rows.is_empty() {
				rows.push("Нет изменений".into());
			}
		} else {
			if self.step == Users {
				rows.extend(
					self.users()
						.iter()
						.map(|u| Line::raw(format!("{:<12} {}", role(u.role), clean(&u.name)))),
				);
				rows.push("+ Добавить пользователя".green().into());
			}
			rows.push(format!("Далее → {}", STEPS[index + 1].1).green().into());
		}
		let detail = rows
			.get(self.selected)
			.filter(|row| row.width() + 3 > body.width as usize)
			.map(ToString::to_string);
		let mut state = ListState::default().with_selected(Some(self.selected));
		frame.render_stateful_widget(
			List::new(rows)
				.highlight_symbol(" › ")
				.highlight_style((Black, Cyan)),
			body,
			&mut state,
		);

		let (color, msg) = if let Some(action) = self.confirm {
			(Yellow, self.prompt(action))
		} else if self.reveal {
			(Yellow, clean(current.unwrap().value.unwrap_or_default()))
		} else if let Some(input) = &self.input {
			let item = current.unwrap();
			let [label, line, tip] = Layout::vertical([Length(1), Length(1), Min(1)]).areas(info);
			frame.render_widget(Line::raw(item.key).cyan(), label);
			input.draw(frame, line, item.secret());
			let hint = if item.secret() {
				"Пустой ввод сохраняет прежнее значение. Ctrl+U и Enter очищают поле."
			} else {
				"Пустое поле убирает параметр из YAML. Допустимы ссылки вида ${ENV}."
			};
			frame.render_widget(Paragraph::new(hint).wrap(Wrap { trim: true }), tip);
			return;
		} else if let Some((msg, error)) = &self.message {
			(if *error { Red } else { Green }, msg.clone())
		} else if self.test.is_some() {
			(Yellow, "Отправка пробного сообщения…".into())
		} else if let Some(line) = detail {
			(White, line)
		} else if let Some(item) = current {
			(White, format!("{}\n{}", item.key, item.hint))
		} else if self.step == Review {
			(
				White,
				if self.system {
					"Служба не наследует переменные терминала. Смена каталога не переносит данные."
						.into()
				} else {
					"При проверке переменные окружения имеют приоритет над полями YAML.".into()
				},
			)
		} else if self.step == Users {
			(
				White,
				"Изменения учётных записей вступят в силу после сохранения и перезапуска.".into(),
			)
		} else {
			(
				White,
				"Настройки сохраняются только после проверки и подтверждения.".into(),
			)
		};
		frame.render_widget(
			Paragraph::new(msg).fg(color).wrap(Wrap { trim: false }),
			info,
		);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crossterm::event::KeyCode;
	use ratatui::{Terminal, backend::TestBackend};
	use std::fs;

	fn press(form: &mut Form, keys: &[KeyCode]) {
		for &key in keys {
			assert!(matches!(form.key(key.into()), Outcome::Stay));
		}
	}

	fn fill(form: &mut Form, value: &str) {
		press(form, &[Enter]);
		form.key(KeyEvent::new(Char('u'), KeyModifiers::CONTROL));
		form.paste(value);
		press(form, &[Enter]);
	}

	fn render(form: &Form) -> String {
		let mut term = Terminal::new(TestBackend::new(64, 14)).unwrap();
		term.draw(|frame| form.draw(frame, frame.area())).unwrap();
		term.backend()
			.buffer()
			.content()
			.iter()
			.map(|cell| cell.symbol())
			.collect()
	}

	#[test]
	fn wizard_edits_all_sections_and_masks_secrets_until_confirmed() -> Result<()> {
		let dir = tempfile::tempdir()?;
		let path = dir.path().join("config.yaml");
		let mut form = Form::open(&path, Server, true)?;
		fill(&mut form, "127.0.0.1:8080");
		press(&mut form, &[Down]);
		fill(&mut form, "https://registry.example.org");
		press(&mut form, &[Down]);
		fill(&mut form, "/var/lib/test");
		press(&mut form, &[Tab, Char('a')]);
		fill(&mut form, "build");
		press(&mut form, &[Down, Enter, Down]);
		fill(&mut form, "test-password");
		assert!(!render(&form).contains("test-password"));
		press(&mut form, &[F(2)]);
		assert!(render(&form).contains("test-password"));
		press(&mut form, &[Esc, Enter, Enter, Char('s')]);
		assert_eq!(form.users()[2].password, "test-password");
		assert_eq!(form.users()[2].role, Role::Writer);
		press(&mut form, &[Right, Char(' '), Down]);
		fill(&mut form, "0 1 * * *");
		press(&mut form, &[Down]);
		fill(&mut form, "Europe/Moscow");
		press(&mut form, &[Down]);
		fill(&mut form, "12h");
		press(&mut form, &[Right, Char(' '), Down]);
		fill(&mut form, "123:test_token");
		press(&mut form, &[Down]);
		fill(&mut form, "42");
		press(&mut form, &[Down]);
		fill(&mut form, "socks5://u:test_proxy@localhost:1080");
		press(&mut form, &[Down]);
		fill(&mut form, "Реестр");
		press(&mut form, &[Char('t')]);
		assert!(render(&form).contains("42"));
		press(&mut form, &[Esc, Char('s'), End]);
		assert!(form.test.is_none());
		assert!(!form.editor.changes().join(" ").contains("test_"));
		assert!(!render(&form).contains("test_proxy"));
		press(&mut form, &[Enter, Esc, Enter]);
		assert!(!path.exists());
		let Outcome::Saved(msg) = form.key(Char('д').into()) else {
			panic!("Ошибка сохранения")
		};
		assert!(msg.contains("docker login registry.example.org"));
		assert!(!msg.contains("test-password"));
		let cfg = Editor::open(&path)?.validate()?;
		assert_eq!(cfg.listen.port(), 8080);
		assert_eq!(cfg.storage_path, Path::new("/var/lib/test"));
		assert_eq!(cfg.users[2].name, "build");
		assert_eq!(cfg.gc.grace.as_secs(), 12 * 3600);
		assert!(cfg.gc.enabled);
		assert_eq!(cfg.telegram.unwrap().name, "Реестр");
		Ok(())
	}

	#[test]
	fn registry_switches_use_defaults_and_survive_save() -> Result<()> {
		let dir = tempfile::tempdir()?;
		let path = dir.path().join("config.yaml");
		let mut form = Form::open(&path, Server, true)?;
		let text = render(&form);
		assert!(
			text.contains("Образы OCI")
				&& text.contains("Файлы Generic")
				&& text.contains("Maven / Gradle")
		);
		press(
			&mut form,
			&[
				Down,
				Down,
				Down,
				Char(' '),
				Down,
				Char(' '),
				Down,
				Char(' '),
				Down,
				Char(' '),
			],
		);
		assert!(render(&form).contains("registries.npm"));
		press(&mut form, &[Down, Char(' ')]);
		assert!(render(&form).contains("registries.pypi"));
		press(&mut form, &[Char('s')]);
		let preview = form.editor.changes().join("\n");
		assert!(
			preview.contains("registries.oci")
				&& preview.contains("registries.generic")
				&& preview.contains("registries.maven")
				&& preview.contains("registries.npm")
				&& preview.contains("registries.pypi")
		);
		press(&mut form, &[Enter]);
		let Outcome::Saved(message) = form.key(Char('y').into()) else {
			panic!("Ошибка сохранения")
		};
		assert!(message.contains("/generic/builds/app.zip") && !message.contains("docker login"));
		assert!(message.contains("/maven/releases/") && message.contains("/maven/snapshots/"));
		assert!(message.contains("/npm/"));
		assert!(message.contains("/pypi/simple/") && message.contains("/pypi/upload/"));
		let mut form = Form::open(&path, Server, true)?;
		let registries = form.editor.validate()?.registries;
		assert!(
			!registries.oci
				&& registries.generic
				&& registries.maven
				&& registries.npm
				&& registries.pypi
		);
		press(
			&mut form,
			&[
				End,
				Up,
				Char(' '),
				Up,
				Char(' '),
				Up,
				Char(' '),
				Up,
				Char(' '),
				Char('s'),
				Enter,
			],
		);
		let Outcome::Saved(message) = form.key(Char('y').into()) else {
			panic!("Ошибка сохранения")
		};
		assert!(message.contains("Все реестры отключены"));
		let registries = Editor::open(&path)?.validate()?.registries;
		assert!(
			!registries.oci
				&& !registries.generic
				&& !registries.maven
				&& !registries.npm
				&& !registries.pypi
		);
		Ok(())
	}

	#[test]
	fn draft_validation_discard_and_rollback() -> Result<()> {
		let dir = tempfile::tempdir()?;
		let path = dir.path().join("config.yaml");
		let mut form = Form::open(&path, Users, true)?;
		press(
			&mut form,
			&[Delete, Esc, Enter, Down, Down, Char('g'), Char('y'), Esc],
		);
		assert_eq!(form.users().len(), 2);
		press(
			&mut form,
			&[Delete, Char('y'), Delete, Char('y'), Char('s'), Enter],
		);
		assert!(form.confirm.is_none() && render(&form).contains("хотя бы один"));
		press(&mut form, &[Esc]);
		assert!(matches!(form.key(Char('y').into()), Outcome::Back));
		assert!(!path.exists());
		Editor::open(&path)?.save()?;
		let original = fs::read(&path)?;
		let mut form = Form::open(&path, Schedule, true)?;
		press(&mut form, &[Char(' '), Char('s'), Enter]);
		assert!(matches!(form.key(Char('y').into()), Outcome::Saved(_)));
		assert_ne!(fs::read(&path)?, original);
		press(&mut form, &[Char('b'), Esc, Char('b')]);
		assert!(matches!(form.key(Char('y').into()), Outcome::Saved(_)));
		assert_eq!(fs::read(&path)?, original);
		Ok(())
	}

	#[test]
	fn editing_unicode_and_cancelling_secret_replacement() -> Result<()> {
		let dir = tempfile::tempdir()?;
		let mut form = Form::open(&dir.path().join("config.yaml"), Telegram, true)?;
		press(&mut form, &[Down]);
		fill(&mut form, "123:secret_value");
		press(&mut form, &[Enter, Char('x'), Esc, Enter, Enter]);
		assert!(!render(&form).contains("secret_value"));
		assert_eq!(
			form.editor.doc.telegram.token.as_deref(),
			Some("123:secret_value")
		);
		fill(&mut form, "");
		assert!(form.editor.doc.telegram.token.is_none());
		press(&mut form, &[End, Up, Enter]);
		form.paste("Восток🚀");
		press(
			&mut form,
			&[
				Left,
				Backspace,
				Char('к'),
				Delete,
				Home,
				Char('日'),
				End,
				Enter,
			],
		);
		assert_eq!(form.editor.doc.telegram.name.as_deref(), Some("日Восток"));
		Ok(())
	}
}
