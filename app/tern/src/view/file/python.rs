//! Python interpreter choice on file blocks: the toolbar chip, its picker
//! menu, workspace persistence and the LSP restart when the choice changes.

use std::path::{Path, PathBuf};

use stencil_editor::file::PythonStatus;
use stencil_hash::HashMap;
use stencil_i18n::tr;
use stencil_kit::{MenuItem, ToastLevel, toast_level};
use stencil_math::Vec2;
use stencil_notebook::python::Interpreter;
use stencil_ui::{Document as UiDocument, NodeId};
use stencil_window::system::FileFilter;

use super::*;
use crate::{
	python as py,
	session::{
		Session,
		file::FileBlock,
		hosts::{HostId, on_this_machine},
	},
	settings::python::PythonSettings,
	view::{
		Tern, menus, pathask,
		pathask::{PathAsk, PathKind},
	},
};

/// Window-side state for interpreter pickers on file blocks.
#[derive(Default)]
pub(in crate::view) struct ViewState {
	/// Pickers waiting for their host's interpreter list, by file block.
	pickers:  HashMap<u64, Picker>,
	/// Local interpreter discovery workers, by file block.
	listings: HashMap<u64, flume::Receiver<Vec<Interpreter>>>,
	/// A remote choice waiting for its host to save before LSP restarts.
	restart:  Option<PendingRestart>,
}

struct Picker {
	at:     Vec2,
	anchor: Option<NodeId>,
}

struct PendingRestart {
	host:   HostId,
	root:   PathBuf,
	rev:    u64,
}

/// The Python chip for `block`, when its file is Python.
pub(super) fn file_status(session: &Session, block: &FileBlock) -> Option<PythonStatus> {
	if block.is_note() || !py::is_python_file(&block.file.path) {
		return None;
	}
	let host = block.file.host;
	let settings = settings_for(session, host);
	let chosen = settings.and_then(|s| s.chosen_for(&block.file.path));
	if let Some(path) = chosen {
		return Some(PythonStatus {
			label:     py::label_for(path),
			path:      path.to_string_lossy().into_owned(),
			automatic: false,
		});
	}
	let automatic = if on_this_machine(host) {
		py::automatic_for(&block.file.path, py::login_env().as_deref())
	} else {
		None
	};
	Some(match automatic {
		Some(path) => PythonStatus {
			label:     py::label_for(&path),
			path:      path.to_string_lossy().into_owned(),
			automatic: true,
		},
		None => PythonStatus {
			label:     tr!("blocks.notebook.automatic").into_owned(),
			path:      String::new(),
			automatic: true,
		},
	})
}

/// The host's Python settings: this machine's own session settings, or a
/// remote host's once its daemon said them.
fn settings_for(session: &Session, host: HostId) -> Option<&PythonSettings> {
	if on_this_machine(host) {
		Some(&session.settings.python)
	} else {
		session
			.host(host)?
			.prefs
			.as_ref()?
			.settings
			.as_ref()
			.map(|settings| &settings.python)
	}
}

/// Opens the interpreter menu under `anchor` for Python file block `block`.
pub(in crate::view) fn chip_menu(app: &mut Tern, block: u64, anchor: NodeId) {
	if menus::untoggle(app, anchor) {
		return;
	}
	let Some(file) = app.session.pane(block).and_then(Pane::file).map(|b| b.file.clone()) else {
		return;
	};
	app.session.focus(block);
	let r = app.ui.rect(anchor).raw();
	let at = Vec2::new(r.x, r.y + r.h + 4.0);
	let dir = file.dir();
	app.files.python.pickers.insert(block, Picker { at, anchor: Some(anchor) });
	if on_this_machine(file.host) {
		#[cfg(desktop)]
		{
			let wake = app.files.waker.clone();
			let (tx, rx) = flume::bounded(1);
			let spawned =
				stencil_thread::Builder::new("file-interpreters", stencil_thread::Qos::User)
					.spawn(move || {
						let _ = tx.send(py::interpreters_for(&dir));
						wake.wake();
					});
			match spawned {
				Ok(_) => {
					app.files.python.listings.insert(block, rx);
				},
				Err(error) => {
					app.files.python.pickers.remove(&block);
					toast_level(
						&mut app.ui,
						ToastLevel::Error,
						&tr!("blocks.notebook.couldn_t_list_the_interpreters"),
						&error.to_string(),
					);
				},
			}
		}
		#[cfg(not(desktop))]
		{
			app.files.python.pickers.remove(&block);
			toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("blocks.notebook.couldn_t_list_the_interpreters"),
				&tr!("blocks.notebook.this_device_can_t_run_python"),
			);
		}
	} else {
		let dir = dir.to_string_lossy().into_owned();
		let asked = crate::view::notebook::io::ask_file_interpreters(app, block, file.host, &dir);
		if !asked {
			app.files.python.pickers.remove(&block);
		}
	}
	app.render();
}

/// Applies interpreter discovery workers and a remote choice saved earlier.
pub(super) fn poll(app: &mut Tern) -> bool {
	let mut landed = false;
	let ids: Vec<u64> = app.files.python.listings.keys().copied().collect();
	for id in ids {
		let ready = app.files.python.listings.get(&id).and_then(|rx| rx.try_recv().ok());
		if let Some(found) = ready {
			app.files.python.listings.remove(&id);
			interpreters_found(app, id, Ok(found));
			landed = true;
		}
	}
	landed |= poll_restart(app);
	landed
}

/// Restarts the LSP server once a remote host saved the pending choice.
pub(super) fn poll_restart(app: &mut Tern) -> bool {
	let Some(pending) = app.files.python.restart.take() else {
		return false;
	};
	let saved = app
		.session
		.host(pending.host)
		.and_then(|h| h.prefs.as_ref())
		.is_some_and(|prefs| prefs.rev > pending.rev);
	if saved {
		lsp::restart_python_workspace(app, pending.host, &pending.root);
		true
	} else {
		app.files.python.restart = Some(pending);
		false
	}
}

/// Opens the toggle-under-`anchor` menu with the interpreters `found`.
pub(in crate::view) fn interpreters_found(
	app: &mut Tern,
	block: u64,
	found: Result<Vec<Interpreter>, String>,
) {
	let Some(picker) = app.files.python.pickers.remove(&block) else {
		return;
	};
	let Some(file) = app.session.pane(block).and_then(Pane::file).map(|b| b.file.clone()) else {
		return;
	};
	let chosen = settings_for(&app.session, file.host)
		.and_then(|settings| settings.chosen_for(&file.path))
		.map(Path::to_path_buf);
	let mut items = match found {
		Ok(found) => found
			.into_iter()
			.map(|interp| {
				let path = interp.path;
				let on = chosen.as_ref() == Some(&path);
				MenuItem::new(interp.label)
					.sub(crate::session::display_path(&path))
					.checked(on)
					.on_click(move |doc: &mut UiDocument| {
						let path = path.clone();
						crate::view::defer(doc, move |app| choose_interpreter(app, block, Some(path)));
					})
			})
			.collect(),
		Err(why) => vec![
			MenuItem::new(tr!("blocks.notebook.couldn_t_list_the_interpreters"))
				.sub(why)
				.disabled(true),
		],
	};
	if items.is_empty() {
		items.push(MenuItem::new(tr!("blocks.notebook.no_interpreters_found")).disabled(true));
	}
	items.push(MenuItem::separator());
	items.push(
		MenuItem::new(tr!("blocks.notebook.use_automatic"))
			.checked(chosen.is_none())
			.on_click(move |doc: &mut UiDocument| {
				crate::view::defer(doc, move |app| choose_interpreter(app, block, None));
			}),
	);
	items.push(MenuItem::new(tr!("blocks.notebook.choose")).on_click(move |doc: &mut UiDocument| {
		crate::view::defer(doc, move |app| choose_path(app, block));
	}));
	match picker.anchor.filter(|&anchor| app.ui.contains(anchor)) {
		Some(anchor) => {
			menus::toggle_at(app, anchor, picker.at.x, picker.at.y, items);
		},
		None => {
			menus::open_at(app, picker.at.x, picker.at.y, items);
		},
	}
	app.render();
}

/// Persists a chosen interpreter (or automatic when `None`) for the block's
/// workspace and restarts its language servers.
fn choose_interpreter(app: &mut Tern, block: u64, interpreter: Option<PathBuf>) {
	let Some(file) = app.session.pane(block).and_then(Pane::file).map(|b| b.file.clone()) else {
		return;
	};
	let root = py::workspace_root(&file.path);
	let host = file.host;
	if on_this_machine(host) {
		app.session.settings.python.set(&root, interpreter.as_deref());
		app.session.save_settings();
		#[cfg(native)]
		if let Err(error) = app.session.settings.save_now() {
			tracing::warn!(error = %error, "cannot write the Python interpreter choice");
		}
		lsp::restart_python_workspace(app, host, &root);
	} else {
		let Some(prefs) = app.session.host(host).and_then(|h| h.prefs.as_ref()) else {
			app.session.ask_host_prefs(host);
			toast_level(
				&mut app.ui,
				ToastLevel::Info,
				&tr!("files_carly.python.waiting_for_settings"),
				"",
			);
			return;
		};
		let rev = prefs.rev;
		let Some(settings) = app.session.host_prefs_mut(host) else {
			return;
		};
		settings.python.set(&root, interpreter.as_deref());
		app.session.save_host_prefs(host);
		app.files.python.restart = Some(PendingRestart { host, root, rev });
	}
	app.render();
}

/// `Choose…`: asks for an interpreter path on the block's host.
fn choose_path(app: &mut Tern, block: u64) {
	let Some(file) = app.session.pane(block).and_then(Pane::file).map(|b| b.file.clone()) else {
		return;
	};
	let host = file.host;
	let (kind, filters) = if cfg!(windows) && on_this_machine(host) {
		(
			PathKind::Open { exts: vec![String::from("exe")] },
			vec![FileFilter {
				name:       tr!("blocks.notebook.programs_exe").into_owned(),
				extensions: vec![String::from("exe")],
			}],
		)
	} else {
		(PathKind::File, Vec::new())
	};
	pathask::ask(
		app,
		PathAsk {
			host,
			dir: None,
			title: tr!("blocks.notebook.choose_a_python_interpreter").into_owned(),
			kind,
			button: Some(tr!("blocks.notebook.use").into_owned()),
			filters,
		},
		move |app, file| {
			if let Some(file) = file {
				choose_interpreter(app, block, Some(file.path));
			}
		},
	);
}
