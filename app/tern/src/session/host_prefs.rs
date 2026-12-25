//! A remote host's own host preferences ([`crate::settings::side`]) as the
//! Settings screen shows and edits them for a tab running there: read from
//! and saved through the host's daemon ([`Client::host_settings`]).

use serde_json::Value;

use super::{
	Session,
	hosts::{self, HostId},
};
#[cfg(doc)]
use crate::daemon::client::Client;
use crate::settings::{Settings, side};

/// What the window knows of a remote host's host preferences.
#[derive(Debug, Default)]
pub struct HostPrefs {
	/// As its daemon last said them, over the defaults (only the host
	/// preferences mean anything); `None` until it answers.
	pub settings: Option<Settings>,
	/// Why the last save did not apply.
	pub error:    Option<String>,
	/// Bumped with each answer (the Settings screen rebuilds).
	pub rev:      u64,
	/// Requests sent to its daemon since it attached. Answers come in
	/// order, so the answer to the nth brings [`Self::rev`] to n.
	pub asked:    u64,
	/// Answer numbers whose patch its daemon refused.
	pub refused:  Vec<u64>,
}

impl Session {
	/// Asks remote host `host`'s daemon for its host preferences unless
	/// asked since it attached; they arrive in [`Host::prefs`]. False when
	/// there is nothing to ask: no such remote host, no daemon, or one older
	/// than [`crate::daemon::wire::HOST_SETTINGS_LEVEL`].
	///
	/// [`Host::prefs`]: super::hosts::Host::prefs
	pub fn ask_host_prefs(&mut self, host: HostId) -> bool {
		match self.host(host) {
			Some(h) if !hosts::on_this_machine(host) && h.prefs.is_some() => true,
			_ => self.request_host_prefs(host, None).is_ok(),
		}
	}

	/// Whether host `host`'s daemon knows the Python interpreter host
	/// preferences ([`crate::daemon::wire::PYTHON_LEVEL`]).
	pub fn host_has_python(&self, host: HostId) -> bool {
		match self.host(host).and_then(|h| h.link.client.as_ref()) {
			Some(client) => client.level() >= crate::daemon::wire::PYTHON_LEVEL,
			None => hosts::on_this_machine(host),
		}
	}

	/// Sends remote host `host`'s daemon `patch` (JSON in
	/// [`side::host_part`]'s shape, any subset) to apply and save, or with
	/// none just asks; either way it answers with its host preferences.
	/// Returns the request's ticket: [`HostPrefs::rev`] reaches it with the
	/// answer.
	///
	/// # Errors
	///
	/// No such remote host, one not attached, or one whose Tern is older
	/// than [`crate::daemon::wire::HOST_SETTINGS_LEVEL`]; nothing is sent.
	pub fn request_host_prefs(
		&mut self,
		host: HostId,
		patch: Option<String>,
	) -> Result<u64, String> {
		let remote = !hosts::on_this_machine(host);
		let h = self
			.host_mut(host)
			.filter(|_| remote)
			.ok_or_else(|| stencil_i18n::tr!("cli.session_host_prefs.no_remote_host").into_owned())?;
		let client = h.link.client.as_ref().ok_or_else(|| {
			stencil_i18n::tr!(
				"cli.session_host_prefs.is_not_connected",
				value_1 = stencil_i18n::Arg::display(&h.name),
			)
		})?;
		if !client.host_settings(patch) {
			return Err(stencil_i18n::tr!(
				"cli.session_host_prefs.runs_a_tern_too_old_to_share",
				value_1 = stencil_i18n::Arg::display(&h.name),
			));
		}
		let prefs = h.prefs.get_or_insert_default();
		prefs.asked += 1;
		Ok(prefs.asked)
	}

	/// The capability names the user approved for `plugin`'s UI entry
	/// `entry` on host `host` (its `plugin_grants`): this machine's settings
	/// for the local host, a remote host's as its daemon said them, none
	/// before it answered. The approving host is the one whose plugin runs.
	pub fn plugin_approvals(&self, host: HostId, plugin: &str, entry: &str) -> &[String] {
		let settings = match self.host(host) {
			Some(_) if hosts::on_this_machine(host) => Some(&self.settings),
			Some(h) => h.prefs.as_ref().and_then(|p| p.settings.as_ref()),
			None => None,
		};
		let key = tern_plugins::replica::cap::approval_key(plugin, entry);
		settings
			.and_then(|s| s.plugin_grants.get(&key))
			.map_or(&[], Vec::as_slice)
	}

	/// Remote host `host`'s host preferences to edit in place, once its
	/// daemon said them; [`Self::save_host_prefs`] sends the edit.
	pub fn host_prefs_mut(&mut self, host: HostId) -> Option<&mut Settings> {
		self.host_mut(host)?.prefs.as_mut()?.settings.as_mut()
	}

	/// Whether host `host` refused the save answered by `ticket`, removing
	/// that refusal once seen.
	pub fn take_host_refusal(&mut self, host: HostId, ticket: u64) -> bool {
		let Some(prefs) = self.host_mut(host).and_then(|h| h.prefs.as_mut()) else {
			return false;
		};
		let Some(at) = prefs.refused.iter().position(|&rev| rev == ticket) else {
			return false;
		};
		prefs.refused.remove(at);
		true
	}

	/// Sends remote host `host`'s edited host preferences to its daemon,
	/// which saves them to its `settings.json` and answers with them as
	/// saved (or why it refused). Returns the request's ticket: its answer
	/// brings [`HostPrefs::rev`] to it, and [`HostPrefs::refused`] holds it
	/// when the daemon refused the patch.
	pub fn save_host_prefs(&mut self, host: HostId) -> Option<u64> {
		let settings = self
			.host(host)
			.and_then(|h| h.prefs.as_ref()?.settings.as_ref())?;
		let supports_python = self.host_has_python(host);
		let patch = patch_json(settings, supports_python);
		match self.request_host_prefs(host, Some(patch)) {
			Ok(ticket) => Some(ticket),
			Err(why) => {
				tracing::warn!(host, why = %why, "host settings unsaved");
				None
			},
		}
	}

	/// Host `host`'s daemon said its host preferences (`json`), with why its
	/// last patch was refused (`error`, empty when it applied).
	pub(super) fn hear_host_prefs(&mut self, host: HostId, json: &str, error: String) {
		let Some(prefs) = self.host_mut(host).map(|h| h.prefs.get_or_insert_default()) else {
			return;
		};
		prefs.rev += 1;
		if !error.is_empty() {
			prefs.refused.push(prefs.rev);
		}
		prefs.error = (!error.is_empty()).then_some(error);
		// Keys of a newer build's host preferences are ignored: serde skips
		// fields Settings lacks.
		let updates = match serde_json::from_str::<Settings>(json) {
			Ok(settings) => {
				let first = prefs.settings.is_none();
				let updates = first && settings.auto_update;
				prefs.settings = Some(settings);
				updates
			},
			Err(error) => {
				tracing::warn!(host, error = %error, "cannot decode host settings");
				prefs.error = Some(stencil_i18n::tr!(
					"cli.session_host_prefs.its_settings_did_not_decode",
					error = stencil_i18n::Arg::display(&error),
				));
				false
			},
		};
		if updates {
			self.out.auto_updates.push(host);
		}
		self.touch();
	}
}

/// The host-preferences patch JSON for a daemon whose protocol level does
/// (`supports_python`) or does not know `python.interpreters`; an older
/// daemon rejects unknown preference keys.
fn patch_json(settings: &Settings, supports_python: bool) -> String {
	let mut part = side::host_part(settings);
	if !supports_python {
		part.remove("python");
	}
	Value::Object(part).to_string()
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	use serde_json::Value;

	use super::patch_json;
	use crate::settings::Settings;

	#[test]
	fn python_host_settings_are_omitted_for_older_daemons() {
		let mut settings = Settings::default();
		settings
			.python
			.set(Path::new("/repo"), Some(Path::new("/repo/.venv/bin/python")));
		settings.python.set(Path::new("/repo/sub"), None);
		let current: Value = serde_json::from_str(&patch_json(&settings, true)).expect("json");
		assert_eq!(
			current["python"]["interpreters"]["/repo"],
			Value::String(String::from("/repo/.venv/bin/python"))
		);
		assert_eq!(
			current["python"]["automatic"],
			serde_json::json!(["/repo/sub"]),
			"a remote Use automatic override survives host prefs"
		);
		let round_trip: Settings = serde_json::from_value(current).expect("settings");
		assert_eq!(round_trip.python.chosen_for(Path::new("/repo/sub/main.py")), None);
		let older: Value = serde_json::from_str(&patch_json(&settings, false)).expect("json");
		assert!(older.get("python").is_none(), "older daemons reject unknown keys");
	}
}
