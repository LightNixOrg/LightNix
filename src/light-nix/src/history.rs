//! The history of a configuration: a copy of its files after every change
//! lnix made, for `lnix history` and `lnix rollback`.
//!
//! Entries are directories `.lnix/history/<id>/` next to lightnix.toml, with
//! the files as they were and `entry.toml` saying when and by which command.
//! Only the newest [`KEEP`] entries are kept.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use toml_edit::{DocumentMut, value};

use crate::system::{System, SystemError, read, write_atomic};

pub const DIR: &str = ".lnix/history";
const META: &str = "entry.toml";
pub const KEEP: usize = 100;

#[derive(Debug, Clone)]
pub struct Entry {
    pub id: u32,
    /// Seconds since the Unix epoch.
    pub time: u64,
    /// The lnix command line; empty for the state before lnix kept a history.
    pub command: String,
    /// The entry an `lnix rollback` went back to.
    pub rollback_to: Option<u32>,
    dir: PathBuf,
}

impl Entry {
    /// A file of the configuration as it was, by its name (`lightnix.toml`).
    pub fn file(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.join(name)).ok()
    }

    /// The names of the files kept.
    pub fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name != META)
            .collect();
        names.sort();
        names
    }
}

pub struct History {
    dir: PathBuf,
}

impl History {
    pub fn of(system: &System) -> Self {
        Self {
            dir: system.dir.join(DIR),
        }
    }

    /// The entries, oldest first.
    pub fn entries(&self) -> Result<Vec<Entry>, SystemError> {
        let read_dir = match std::fs::read_dir(&self.dir) {
            Ok(read_dir) => read_dir,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(SystemError::io(&self.dir, e)),
        };
        let mut entries: Vec<Entry> = read_dir
            .flatten()
            .filter_map(|e| {
                let id: u32 = e.file_name().to_str()?.parse().ok()?;
                read_entry(id, &e.path())
            })
            .collect();
        entries.sort_by_key(|e| e.id);
        Ok(entries)
    }

    /// Keeps the configuration's files as they are now, unless they are as
    /// the newest entry has them. Returns the new entry.
    pub fn record(
        &self,
        system: &System,
        command: &str,
        rollback_to: Option<u32>,
    ) -> Result<Option<Entry>, SystemError> {
        let entries = self.entries()?;
        let files = state_files(system);
        if let Some(last) = entries.last()
            && files.iter().all(|(name, text)| last.file(name).as_deref() == Some(text.as_str()))
            && last.files().len() == files.len()
            && rollback_to.is_none()
        {
            return Ok(None);
        }
        let id = entries.last().map_or(0, |e| e.id + 1);
        let dir = self.dir.join(id.to_string());
        std::fs::create_dir_all(&dir).map_err(|e| SystemError::io(&dir, e))?;
        // A flake's directory is often a git repository; the history is not
        // part of the configuration.
        let ignore = system.dir.join(".lnix/.gitignore");
        if !ignore.exists() {
            write_atomic(&ignore, "*\n")?;
        }
        for (name, text) in &files {
            write_atomic(&dir.join(name), text)?;
        }
        let time = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let mut meta = DocumentMut::new();
        meta["time"] = value(time as i64);
        meta["command"] = value(command);
        if let Some(to) = rollback_to {
            meta["rollbackTo"] = value(i64::from(to));
        }
        write_atomic(&dir.join(META), &meta.to_string())?;
        for old in entries.iter().take((entries.len() + 1).saturating_sub(KEEP)) {
            let _ = std::fs::remove_dir_all(&old.dir);
        }
        Ok(read_entry(id, &dir))
    }

    /// Records the configuration as it is before lnix first changes it, so
    /// that there is something to go back to.
    pub fn start(&self, system: &System) -> Result<(), SystemError> {
        if self.entries()?.is_empty() {
            self.record(system, "", None)?;
        }
        Ok(())
    }
}

/// The files that make up the configuration, by name, with their text.
pub fn state_files(system: &System) -> Vec<(String, String)> {
    let mut paths = vec![system.config_path(), system.lock_path()];
    if system.is_flake() {
        paths.push(system.flake_lock_path());
        // `lnix migrate` moves inputs out of it.
        paths.push(system.dir.join("flake.nix"));
    }
    if system.scope.configuration_file().is_some() {
        paths.push(system.configuration_path());
    }
    paths
        .iter()
        .filter_map(|path| {
            let text = read(path).ok()?;
            Some((file_name(path), text))
        })
        .collect()
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn read_entry(id: u32, dir: &Path) -> Option<Entry> {
    let meta: DocumentMut = std::fs::read_to_string(dir.join(META)).ok()?.parse().ok()?;
    Some(Entry {
        id,
        time: meta.get("time").and_then(|t| t.as_integer()).unwrap_or(0) as u64,
        command: meta.get("command").and_then(|c| c.as_str()).unwrap_or("").to_owned(),
        rollback_to: meta
            .get("rollbackTo")
            .and_then(|t| t.as_integer())
            .and_then(|t| u32::try_from(t).ok()),
        dir: dir.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::Scope;

    fn system(dir: &Path) -> System {
        System::with_scope(Scope::Project, dir)
    }

    #[test]
    fn records_changes_only() {
        let temp = tempfile::tempdir().unwrap();
        let system = system(temp.path());
        let history = History::of(&system);
        std::fs::write(system.config_path(), "a = 1\n").unwrap();
        history.start(&system).unwrap();
        history.start(&system).unwrap();
        assert_eq!(history.entries().unwrap().len(), 1);

        assert!(history.record(&system, "lnix set a 1", None).unwrap().is_none());
        std::fs::write(system.config_path(), "a = 2\n").unwrap();
        let entry = history.record(&system, "lnix set a 2", None).unwrap().unwrap();
        assert_eq!(entry.id, 1);
        assert_eq!(entry.command, "lnix set a 2");
        assert_eq!(entry.file("lightnix.toml").as_deref(), Some("a = 2\n"));
        assert_eq!(entry.files(), ["lightnix.toml"]);
        let entries = history.entries().unwrap();
        assert_eq!(entries[0].file("lightnix.toml").as_deref(), Some("a = 1\n"));
        assert_eq!(entries[0].command, "");
    }

    #[test]
    fn keeps_the_newest() {
        let temp = tempfile::tempdir().unwrap();
        let system = system(temp.path());
        let history = History::of(&system);
        for i in 0..KEEP + 3 {
            std::fs::write(system.config_path(), format!("a = {i}\n")).unwrap();
            history.record(&system, "lnix set", None).unwrap();
        }
        let entries = history.entries().unwrap();
        assert_eq!(entries.len(), KEEP);
        assert_eq!(entries[0].id, 3);
    }
}
