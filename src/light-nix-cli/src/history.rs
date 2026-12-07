//! `lnix history` and `lnix rollback`: the changes lnix made to the
//! configuration, and going back to the configuration before one of them.

use anyhow::bail;
use light_nix::history::{self, Entry, History};
use light_nix::system::System;
use light_nix_core::diagnostic::{Diagnostic, Report};
use light_nix_core::history::{Change, changes};

use crate::manage::{self, Rebuild, Target};
use crate::render;

/// The command line lnix was run with, as history entries show it.
pub(crate) fn command_line() -> String {
    let mut args = std::env::args();
    let program = args.next().map_or_else(
        || "lnix".to_owned(),
        |p| {
            std::path::Path::new(&p)
                .file_name()
                .map_or(p.clone(), |n| n.to_string_lossy().into_owned())
        },
    );
    std::iter::once(program)
        .chain(args.map(|a| {
            if !a.is_empty() && a.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:+@,".contains(c)) {
                a
            } else {
                format!("'{}'", a.replace('\'', "'\\''"))
            }
        }))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Records the configuration before a change, if lnix has no history of it
/// yet. A history that cannot be written does not stop the change.
pub(crate) fn before_change(system: &System) {
    if let Err(error) = History::of(system).start(system) {
        warn(&error.to_string());
    }
}

/// Records the configuration after a change.
pub(crate) fn after_change(system: &System, rollback_to: Option<u32>) {
    if let Err(error) = History::of(system).record(system, &command_line(), rollback_to) {
        warn(&error.to_string());
    }
}

fn warn(error: &str) {
    let mut report = Report::new();
    report.push(Diagnostic::warning(format!("the history of the configuration was not written: {error}")));
    render::report(&report);
}

/// `lnix history`: the newest `limit` entries, newest first, with what each
/// changed.
pub fn list(target: Target, limit: usize) -> anyhow::Result<()> {
    let system = target.system()?;
    manage::announce_project(&system);
    let entries = History::of(&system).entries()?;
    if entries.is_empty() {
        say!("lnix has not changed this configuration yet");
        return Ok(());
    }
    let offset = utc_offset();
    let shown = if limit == 0 { entries.len() } else { limit.min(entries.len()) };
    for (i, entry) in entries.iter().enumerate().rev().take(shown) {
        let previous = i.checked_sub(1).map(|p| &entries[p]);
        let time = format_time(entry.time, offset);
        let command = match entry.rollback_to {
            _ if entry.command.is_empty() => "(the configuration before lnix changed it)".to_owned(),
            Some(to) => format!("{}  (back to {to})", entry.command),
            None => entry.command.clone(),
        };
        let current = if i + 1 == entries.len() { "  (current)" } else { "" };
        say!("{:>4}  {time}  {command}{current}", entry.id);
        if let Some(previous) = previous {
            let lines = describe(previous, entry);
            for line in lines.iter().take(4) {
                say!("            {line}");
            }
            if lines.len() > 4 {
                say!("            … and {} more", lines.len() - 4);
            }
        }
    }
    if shown < entries.len() {
        say!("({} older; `lnix history -n 0` shows all)", entries.len() - shown);
    }
    Ok(())
}

/// What changed from `old` to `new`, one line each.
fn describe(old: &Entry, new: &Entry) -> Vec<String> {
    let toml = |e: &Entry| e.file(light_nix::system::CONFIG_FILE).unwrap_or_default();
    let mut lines: Vec<String> = changes(&toml(old), &toml(new)).iter().map(Change::to_string).collect();
    for name in new.files() {
        if name != light_nix::system::CONFIG_FILE && old.file(&name) != new.file(&name) {
            lines.push(format!("{name} changed"));
        }
    }
    lines
}

/// `lnix rollback`: the configuration as it was before the last change (or
/// as entry `id` has it), rebuilt. Rolling back is a change of its own, so a
/// rollback can be undone; repeated, it goes further back.
pub fn rollback(target: Target, id: Option<u32>, rebuild: Rebuild, yes: bool) -> anyhow::Result<()> {
    let system = target.system()?;
    manage::announce_project(&system);
    let entries = History::of(&system).entries()?;
    let Some(last) = entries.last() else {
        bail!("lnix has no history of this configuration to go back in");
    };
    let target_id = match id {
        Some(id) => id,
        // After a rollback to N, the one before N.
        None => {
            let from = last.rollback_to.unwrap_or(last.id);
            match entries.iter().rev().find(|e| e.id < from) {
                Some(entry) => entry.id,
                None => bail!("there is no change before entry {from} to go back to (`lnix history`)"),
            }
        }
    };
    let Some(entry) = entries.iter().find(|e| e.id == target_id) else {
        bail!("there is no entry {target_id} in the history (`lnix history`)");
    };

    // What going back changes, from the files as they are now.
    let now: Vec<(String, String)> = history::state_files(&system);
    let current = |name: &str| now.iter().find(|(n, _)| n == name).map(|(_, t)| t.clone());
    let mut files = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    for name in entry.files() {
        let Some(text) = entry.file(&name) else { continue };
        let before = current(&name);
        if before.as_deref() == Some(text.as_str()) {
            continue;
        }
        if name == light_nix::system::CONFIG_FILE {
            lines.extend(changes(&before.unwrap_or_default(), &text).iter().map(Change::to_string));
        } else {
            lines.push(format!("{name}: as it was"));
        }
        files.push((system.dir.join(&name), text));
    }
    if files.is_empty() {
        say!("The configuration is as entry {target_id} has it already");
        return Ok(());
    }
    let time = format_time(entry.time, utc_offset());
    say!("Going back to the configuration of entry {target_id} ({time}):");
    for line in &lines {
        say!("  {line}");
    }
    if !manage::confirm_change(yes)? {
        return Ok(());
    }
    manage::apply_restored(&system, &files, &rebuild, target_id)
}

/// The local time zone's offset from UTC in seconds, as `date` knows it.
fn utc_offset() -> i64 {
    let output = std::process::Command::new("date").arg("+%z").output();
    let Ok(output) = output else { return 0 };
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.trim();
    let (sign, digits) = match text.split_at_checked(1) {
        Some(("-", digits)) => (-1, digits),
        Some(("+", digits)) => (1, digits),
        _ => return 0,
    };
    let (Some(hours), Some(minutes)) = (
        digits.get(..2).and_then(|h| h.parse::<i64>().ok()),
        digits.get(2..4).and_then(|m| m.parse::<i64>().ok()),
    ) else {
        return 0;
    };
    sign * (hours * 3600 + minutes * 60)
}

/// `YYYY-MM-DD` of a Unix time, in the local time zone.
pub(crate) fn format_date(time: u64) -> String {
    format_time(time, utc_offset())[..10].to_owned()
}

/// `YYYY-MM-DD HH:MM` of a Unix time at `offset` seconds from UTC.
fn format_time(time: u64, offset: i64) -> String {
    let local = time as i64 + offset;
    let days = local.div_euclid(86_400);
    let seconds = local.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        seconds / 3600,
        seconds % 3600 / 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_times() {
        assert_eq!(format_time(0, 0), "1970-01-01 00:00");
        // 2026-12-07 12:30 UTC, in Japan.
        assert_eq!(format_time(1_796_646_600, 9 * 3600), "2026-12-07 21:30");
        assert_eq!(format_time(951_782_400, 0), "2000-02-29 00:00");
    }
}
