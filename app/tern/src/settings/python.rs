//! Python interpreter preferences: the chosen interpreter per workspace.
//!
//! Kept on the machine whose files and shells it applies to (`#[side(host)]`
//! in [`Settings`](super::Settings)): a file block on a remote host reads and
//! saves that host's choice, and its daemon launches LSP servers and shells
//! with the same choice. An absent workspace entry means automatic: the
//! nearest virtual environment up from the file, else the login `PATH`.

use std::{
	collections::BTreeMap,
	path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use stencil_settings::settings;

/// Python interpreter preferences.
#[settings]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PythonSettings {
	/// Chosen interpreter for a workspace, keyed by the canonical workspace
	/// root path string. An absent key means automatic selection.
	pub interpreters: BTreeMap<String, PathBuf>,
}

impl PythonSettings {
	/// Drops empty paths or workspace keys left by hand edits.
	pub fn clamp(&mut self) {
		self.interpreters.retain(|key, path| !key.trim().is_empty() && !path.as_os_str().is_empty());
	}

	/// The chosen interpreter for `root` (canonical workspace root), if any.
	pub fn chosen(&self, root: &Path) -> Option<&Path> {
		self.interpreters
			.get(&root.to_string_lossy().into_owned())
			.map(PathBuf::as_path)
	}

	/// The nearest explicit interpreter chosen for `file` or one of its parent
	/// directories. Remote windows may not see the host's project markers, so
	/// a choice saved for the file's folder still applies there.
	pub fn chosen_for(&self, file: &Path) -> Option<&Path> {
		let file = dunce::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
		file.parent()?.ancestors().find_map(|dir| self.chosen(dir))
	}

	/// Chooses `interpreter` for `root`, or automatic when `None`.
	pub fn set(&mut self, root: &Path, interpreter: Option<&Path>) {
		let key = root.to_string_lossy().into_owned();
		match interpreter {
			Some(path) if !path.as_os_str().is_empty() => {
				self.interpreters.insert(key, path.to_path_buf());
			},
			_ => {
				self.interpreters.remove(&key);
			},
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_workspace_choice_round_trips_and_empty_values_are_dropped() {
		let mut settings = PythonSettings::default();
		let root = Path::new("/src/app");
		settings.set(root, Some(Path::new("/src/app/.venv/bin/python")));
		assert_eq!(settings.chosen(root), Some(Path::new("/src/app/.venv/bin/python")));
		settings.set(root, None);
		assert_eq!(settings.chosen(root), None);

		settings
			.interpreters
			.insert(String::new(), PathBuf::from("/usr/bin/python3"));
		settings
			.interpreters
			.insert(String::from("/src/app"), PathBuf::new());
		settings.clamp();
		assert!(settings.interpreters.is_empty());
	}
}
