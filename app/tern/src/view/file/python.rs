//! Python interpreter choice on file blocks: the toolbar chip, its picker
//! menu, workspace persistence and the LSP restart when the choice changes.

use std::path::{Path, PathBuf};

use stencil_editor::file::PythonStatus;
use stencil_hash::{HashMap, HashSet};
use stencil_i18n::tr;
use stencil_kit::{ToastLevel, toast_level};
use stencil_notebook::python::Interpreter;
use stencil_window::system::FileFilter;

use super::*;
use crate::{
	python as py,
	session::{
		Session,
		file::{FileBlock, FileRef},
		hosts::{HostId, on_this_machine},
	},
	settings::python::PythonSettings,
	view::{
		Tern, pathask,
		pathask::{PathAsk, PathKind},
	},
};

/// Window-side state for interpreter pickers on file blocks.
#[derive(Default)]
pub(in crate::view) struct ViewState {
	/// Local interpreter discovery workers, by file block.
	listings:    HashMap<u64, flume::Receiver<Vec<Interpreter>>>,
	/// Host-computed Python workspace roots, keyed by host and folder.
	roots:       HashMap<(HostId, PathBuf), PathBuf>,
	/// Remote workspace roots being asked of a host.
	root_asking: HashSet<(HostId, PathBuf)>,
	/// Remote choices waiting for their host to save before LSP restarts.
	restart:     Vec<PendingRestart>,
}

struct PendingRestart {
	host:   HostId,
	path:   PathBuf,
	ticket: u64,
}

/// The cache key for the workspace root of `file`'s folder.
fn root_key(file: &FileRef) -> (HostId, PathBuf) {
	(file.host, file.dir())
}

/// The Python chip for `block`, when its file is Python.
pub(super) fn file_status(
	session: &Session,
	state: &ViewState,
	block: &FileBlock,
) -> Option<PythonStatus> {
	if block.is_note() || !py::is_python_file(&block.file.path) {
		return None;
	}
	let host = block.file.host;
	let settings = settings_for(session, host);
	let chosen = if on_this_machine(host) {
		settings
			.and_then(|s| s.chosen_for(&block.file.path))
			.map(Path::to_path_buf)
	} else if let Some(root) = state.roots.get(&root_key(&block.file)) {
		settings
			.and_then(|s| s.chosen_in(root))
			.map(Path::to_path_buf)
	} else {
		settings
			.and_then(|s| s.chosen_for(&block.file.path))
			.map(Path::to_path_buf)
	};
	if let Some(path) = chosen {
		return Some(PythonStatus {
			label:     py::label_for(&path),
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

/// Requests interpreters for `block`'s file on its host; whether a listing
/// is under way.
pub(super) fn request_interpreters(app: &mut Tern, block: u64) -> bool {
	let Some(file) = app
		.session
		.pane(block)
		.and_then(Pane::file)
		.map(|b| b.file.clone())
	else {
		return false;
	};
	let dir = file.dir();
	if on_this_machine(file.host) {
		#[cfg(desktop)]
		{
			let wake = app.files.waker.clone();
			let (tx, rx) = flume::bounded(1);
			let spawned = stencil_thread::Builder::new("file-interpreters", stencil_thread::Qos::User)
				.spawn(move || {
					let _ = tx.send(py::interpreters_for(&dir));
					wake.wake();
				});
			match spawned {
				Ok(_) => {
					app.files.python.listings.insert(block, rx);
					return true;
				},
				Err(error) => {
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
			toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("blocks.notebook.couldn_t_list_the_interpreters"),
				&tr!("blocks.notebook.this_device_can_t_run_python"),
			);
		}
		false
	} else {
		let dir = dir.to_string_lossy().into_owned();
		crate::view::notebook::io::ask_file_interpreters(app, block, file.host, &dir)
	}
}

/// Applies interpreter discovery workers and a remote choice saved earlier.
pub(super) fn poll(app: &mut Tern) -> bool {
	let mut landed = false;
	let ids: Vec<u64> = app.files.python.listings.keys().copied().collect();
	for id in ids {
		let result = app.files.python.listings.get(&id).map(|rx| rx.try_recv());
		match result {
			Some(Ok(found)) => {
				app.files.python.listings.remove(&id);
				interpreters_found(app, id, Ok(found), None);
				landed = true;
			},
			Some(Err(flume::TryRecvError::Disconnected)) => {
				app.files.python.listings.remove(&id);
				interpreters_found(
					app,
					id,
					Err(tr!("blocks.notebook.couldn_t_list_the_interpreters").into_owned()),
					None,
				);
				landed = true;
			},
			Some(Err(flume::TryRecvError::Empty)) | None => {},
		}
	}
	landed |= poll_restart(app);
	landed
}

/// Requests the host-computed workspace root for a remote Python file
/// folder, once.
pub(in crate::view) fn ensure_remote_root(app: &mut Tern, host: HostId, dir: &Path) {
	if on_this_machine(host) {
		return;
	}
	let key = (host, dir.to_path_buf());
	if app.files.python.roots.contains_key(&key)
		|| app.files.python.root_asking.contains(&key)
		|| !app.session.host_has_python(host)
	{
		return;
	}
	app.files.python.root_asking.insert(key.clone());
	let dir = dir.to_string_lossy().into_owned();
	if !crate::view::notebook::io::ask_python_workspace(app, host, &dir) {
		app.files.python.root_asking.remove(&key);
	}
}

/// Applies a host's Python workspace root answer (or its absence).
pub(in crate::view) fn workspace_found(
	app: &mut Tern,
	host: HostId,
	dir: &Path,
	root: Option<PathBuf>,
) -> bool {
	let key = (host, dir.to_path_buf());
	app.files.python.root_asking.remove(&key);
	root.is_some_and(|root| app.files.python.roots.insert(key, root).is_some())
}

/// Restarts the LSP server once a remote host saved the pending choice.
pub(super) fn poll_restart(app: &mut Tern) -> bool {
	if app.files.python.restart.is_empty() {
		return false;
	}
	let pending = std::mem::take(&mut app.files.python.restart);
	let mut keep = Vec::new();
	let mut landed = false;
	for item in pending {
		let Some(prefs) = app.session.host(item.host).and_then(|h| h.prefs.as_ref()) else {
			tracing::debug!(host = item.host, "dropping Python restart: host prefs gone");
			continue;
		};
		if prefs.rev < item.ticket {
			keep.push(item);
			continue;
		}
		if prefs.refused.contains(&item.ticket) {
			app.session.take_host_refusal(item.host, item.ticket);
			tracing::warn!(host = item.host, "host refused the Python interpreter setting");
			continue;
		}
		lsp::restart_python_workspace(app, item.host, &item.path);
		landed = true;
	}
	app.files.python.restart = keep;
	landed
}

/// Applies an interpreter listing that landed for `block`.
pub(in crate::view) fn interpreters_found(
	app: &mut Tern,
	block: u64,
	found: Result<Vec<Interpreter>, String>,
	root: Option<PathBuf>,
) {
	let Some(file) = app
		.session
		.pane(block)
		.and_then(Pane::file)
		.map(|b| b.file.clone())
	else {
		return;
	};
	if !on_this_machine(file.host) {
		let key = root_key(&file);
		app.files.python.root_asking.remove(&key);
		if let Some(root) = root {
			app.files.python.roots.insert(key, root);
		}
	}
	super::language::interpreters_landed(app, block, found);
}

/// Persists a chosen interpreter (or automatic when `None`) for the block's
/// workspace and restarts its language servers.
pub(super) fn choose_interpreter(app: &mut Tern, block: u64, interpreter: Option<PathBuf>) {
	let Some(file) = app
		.session
		.pane(block)
		.and_then(Pane::file)
		.map(|b| b.file.clone())
	else {
		return;
	};
	let host = file.host;
	if on_this_machine(host) {
		let root = py::workspace_root(&file.path);
		app.session
			.settings
			.python
			.set(&root, interpreter.as_deref());
		app.session.save_settings();
		#[cfg(native)]
		if !app.session.ephemeral()
			&& let Err(error) = app.session.settings.save_now()
		{
			tracing::warn!(error = %error, "cannot write the Python interpreter choice");
		}
		lsp::restart_python_workspace(app, host, &file.path);
	} else {
		if app
			.session
			.host(host)
			.and_then(|h| h.prefs.as_ref())
			.is_none()
		{
			app.session.ask_host_prefs(host);
			toast_level(
				&mut app.ui,
				ToastLevel::Info,
				&tr!("files_carly.python.waiting_for_settings"),
				"",
			);
			return;
		}
		if !app.session.host_has_python(host) {
			tracing::warn!(host, "host does not support Python interpreter selection");
			return;
		}
		let Some(root) = app.files.python.roots.get(&root_key(&file)).cloned() else {
			ensure_remote_root(app, host, &file.dir());
			toast_level(
				&mut app.ui,
				ToastLevel::Info,
				&tr!("files_carly.python.waiting_for_settings"),
				"",
			);
			return;
		};
		let Some(settings) = app.session.host_prefs_mut(host) else {
			return;
		};
		settings.python.set(&root, interpreter.as_deref());
		let Some(ticket) = app.session.save_host_prefs(host) else {
			return;
		};
		app.files
			.python
			.restart
			.push(PendingRestart { host, path: file.path, ticket });
	}
	app.render();
}

/// `Choose…`: asks for an interpreter path on the block's host.
pub(super) fn choose_path(app: &mut Tern, block: u64) {
	let Some(file) = app
		.session
		.pane(block)
		.and_then(Pane::file)
		.map(|b| b.file.clone())
	else {
		return;
	};
	let host = file.host;
	let (kind, filters) = if cfg!(windows) && on_this_machine(host) {
		(PathKind::Open { exts: vec![String::from("exe")] }, vec![FileFilter {
			name:       tr!("blocks.notebook.programs_exe").into_owned(),
			extensions: vec![String::from("exe")],
		}])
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
