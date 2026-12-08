//! `lnix gc`: frees disk space, like `pacman -Sc`. Old generations of the
//! system (with `--user`, of home-manager) are deleted, all but the newest
//! few by default, then the store paths nothing uses any more
//! (`nix-store --gc`). The current generation, and the one the machine
//! booted, always stay. `lnix rollback` still works: it builds the
//! configuration of an entry of `lnix history` again.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, bail};

use crate::history::format_date;
use crate::manage;

const SYSTEM_PROFILE: &str = "/nix/var/nix/profiles/system";

pub struct GcArgs {
    pub user: bool,
    /// Another profile than the system's or home-manager's.
    pub profile: Option<PathBuf>,
    pub keep: usize,
    pub older_than: Option<u64>,
    pub all: bool,
    pub optimise: bool,
    pub dry_run: bool,
    pub yes: bool,
}

/// A generation of a profile: `system-42-link`.
#[derive(Debug, Clone)]
struct Generation {
    number: u64,
    /// When it was made (Unix time).
    time: u64,
    /// The store path it is.
    target: Option<PathBuf>,
}

pub fn gc(args: GcArgs) -> anyhow::Result<()> {
    if args.user && manage::sudo_user().is_some() {
        bail!("`--user` is about your own home-manager generations; run lnix without sudo");
    }
    let (profile, what) = match (&args.profile, args.user) {
        (Some(profile), _) => (profile.clone(), "profile"),
        (None, true) => (home_profile().context("neither $XDG_STATE_HOME nor $HOME is set")?, "home-manager"),
        (None, false) => (PathBuf::from(SYSTEM_PROFILE), "system"),
    };
    let system = args.profile.is_none() && !args.user;
    let generations = generations(&profile)?;
    if system && !generations.is_empty() && !is_root() && !args.dry_run {
        bail!("deleting generations of the system needs root: `sudo lnix gc` (`--dry-run` shows what it would delete)");
    }

    // What stays: the current generation, the booted one, the newest
    // `keep`, and with --older-than the younger ones.
    let current = current_generation(&profile);
    let running: Vec<PathBuf> = if system {
        ["/run/current-system", "/run/booted-system"]
            .iter()
            .filter_map(|p| std::fs::canonicalize(p).ok())
            .collect()
    } else {
        Vec::new()
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let newest: Vec<u64> = generations.iter().rev().take(args.keep).map(|g| g.number).collect();
    let stays = |g: &Generation| {
        Some(g.number) == current
            || g.target.as_ref().is_some_and(|t| running.contains(t))
            || (!args.all
                && (newest.contains(&g.number)
                    || args.older_than.is_some_and(|days| now.saturating_sub(g.time) < days * 86_400)))
    };
    let (kept, deleted): (Vec<&Generation>, Vec<&Generation>) = generations.iter().partition(|g| stays(g));

    if generations.is_empty() {
        say!("There are no {what} generations ({} does not exist)", profile.display());
    } else {
        let numbers = |list: &[&Generation]| ranges(&list.iter().map(|g| g.number).collect::<Vec<_>>());
        let dates = |list: &[&Generation]| match (list.first(), list.last()) {
            (Some(first), Some(last)) if first.number != last.number => {
                format!("{} to {}", format_date(first.time), format_date(last.time))
            }
            (Some(only), _) => format_date(only.time),
            _ => String::new(),
        };
        if deleted.is_empty() {
            say!("No {what} generations to delete: {} stay", numbers(&kept));
        } else {
            say!("Deletes {} {what} generation(s): {} ({})", deleted.len(), numbers(&deleted), dates(&deleted));
            let current = current.map(|c| format!(" ({c} is the current one)")).unwrap_or_default();
            say!("Keeps {}{current}", numbers(&kept));
        }
    }
    say!("Then deletes the store paths nothing uses any more (nix-store --gc).");
    if args.optimise {
        say!("Then hard-links identical files in the store (nix-store --optimise).");
    }
    if !deleted.is_empty() {
        say!("`lnix rollback` still goes back further: it builds that configuration again.");
    }
    if args.dry_run {
        say!("Nothing was changed (--dry-run).");
        return Ok(());
    }
    if !manage::confirm_change(args.yes)? {
        return Ok(());
    }

    if !deleted.is_empty() {
        let mut command = Command::new("nix-env");
        command.arg("--profile").arg(&profile).arg("--delete-generations");
        command.args(deleted.iter().map(|g| g.number.to_string()));
        run(&mut command).context("deleting the generations")?;
        if system {
            // The boot menu lists the generations there are.
            let switch = Path::new(SYSTEM_PROFILE).join("bin/switch-to-configuration");
            match run(Command::new(switch).arg("boot")) {
                Ok(_) => say!("Updated the boot menu"),
                Err(error) => say!("The boot menu still lists the deleted generations: {error:#}"),
            }
        }
    }
    say!("Deleting unused store paths; this can take a while...");
    let output = run(Command::new("nix-store").arg("--gc")).context("collecting garbage")?;
    report_freed(&output);
    if args.optimise {
        say!("Hard-linking identical files...");
        let output = run(Command::new("nix-store").arg("--optimise")).context("optimising the store")?;
        report_freed(&output);
    }
    Ok(())
}

/// The generations of `profile`, oldest first.
fn generations(profile: &Path) -> anyhow::Result<Vec<Generation>> {
    let (Some(dir), Some(name)) = (profile.parent(), profile.file_name()) else {
        return Ok(Vec::new());
    };
    let name = name.to_string_lossy();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(Vec::new());
    };
    let mut generations = Vec::new();
    for entry in entries.flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        let Some(number) = generation_number(&name, &file) else { continue };
        let path = entry.path();
        let time = std::fs::symlink_metadata(&path).map(|m| m.mtime().max(0) as u64).unwrap_or(0);
        generations.push(Generation {
            number,
            time,
            target: std::fs::canonicalize(&path).ok(),
        });
    }
    generations.sort_by_key(|g| g.number);
    Ok(generations)
}

/// `42` of `system-42-link` for the profile `system`.
fn generation_number(profile: &str, file: &str) -> Option<u64> {
    file.strip_prefix(profile)?
        .strip_prefix('-')?
        .strip_suffix("-link")?
        .parse()
        .ok()
}

/// The generation the profile points at.
fn current_generation(profile: &Path) -> Option<u64> {
    let link = std::fs::read_link(profile).ok()?;
    let name = profile.file_name()?.to_string_lossy().into_owned();
    generation_number(&name, &link.file_name()?.to_string_lossy())
}

/// home-manager's profile: in $XDG_STATE_HOME, or where older Nix kept it.
fn home_profile() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))?;
    let profile = state.join("nix/profiles/home-manager");
    if profile.exists() {
        return Some(profile);
    }
    let user = std::env::var("USER").ok()?;
    let legacy = PathBuf::from(format!("/nix/var/nix/profiles/per-user/{user}/home-manager"));
    Some(if legacy.exists() { legacy } else { profile })
}

fn is_root() -> bool {
    std::fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0)
}

/// Runs `command`, its output (stdout and stderr) when it succeeds.
fn run(command: &mut Command) -> anyhow::Result<String> {
    let output = command.output().with_context(|| format!("running {:?}", command.get_program()))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if !output.status.success() {
        let last = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_owned();
        bail!("{:?} failed: {last}", command.get_program());
    }
    Ok(text)
}

/// Nix's own summary: `123 store paths deleted, 4.56 GiB freed`.
fn report_freed(output: &str) {
    match output.lines().rev().find(|l| l.contains("freed")) {
        Some(line) => say!("{}", line.trim()),
        None => say!("Nothing was freed"),
    }
}

/// `1-3, 5, 7-9`
fn ranges(numbers: &[u64]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < numbers.len() {
        let start = numbers[i];
        let mut end = start;
        while i + 1 < numbers.len() && numbers[i + 1] == end + 1 {
            i += 1;
            end = numbers[i];
        }
        parts.push(if start == end { start.to_string() } else { format!("{start}-{end}") });
        i += 1;
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_numbers() {
        assert_eq!(generation_number("system", "system-42-link"), Some(42));
        assert_eq!(generation_number("system", "system-profiles"), None);
        assert_eq!(generation_number("home-manager", "home-manager-7-link"), Some(7));
        assert_eq!(generation_number("system", "other-1-link"), None);
    }

    #[test]
    fn number_ranges() {
        assert_eq!(ranges(&[1, 2, 3, 5, 7, 8]), "1-3, 5, 7-8");
        assert_eq!(ranges(&[4]), "4");
        assert_eq!(ranges(&[]), "");
    }
}
