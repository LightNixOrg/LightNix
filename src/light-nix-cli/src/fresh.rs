//! `lnix init` where there is no configuration yet, as when installing NixOS
//! (`lnix init --root /mnt`): writes a LightNixOS configuration whose
//! settings are all in lightnix.toml. configuration.nix only imports the
//! hardware configuration and the LightNix library.

use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, bail};
use light_nix::nix::Nix;
use light_nix::nixpkgs;
use light_nix::system::{self, System};
use light_nix_core::config::{Config, LIGHTNIX};
use light_nix_core::lock::Lock;
use toml_edit::Value;

use crate::manage;

/// The settings of a new configuration; asked for when not given.
pub struct Settings {
    pub root: PathBuf,
    pub hostname: Option<String>,
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub keymap: Option<String>,
    pub primary_user: Option<String>,
    pub channel: Option<String>,
    pub rev: Option<String>,
    pub nixpkgs: Option<PathBuf>,
    /// The flake lnix installs itself from.
    pub lnix: Option<String>,
    pub yes: bool,
}

/// How the machine boots, which decides the boot loader.
enum Boot {
    Efi,
    /// BIOS, from this disk.
    Bios(Option<String>),
}

pub fn init(system: &System, settings: Settings) -> anyhow::Result<()> {
    let dir = &system.dir;
    let root = &settings.root;
    let asks = manage::asks(settings.yes);
    say!("There is no configuration in {} yet: lnix writes a new one.", dir.display());
    let hostname = value(settings.hostname, "Host name", "nixos".to_owned(), asks)?;
    let timezone = value(settings.timezone, "Time zone", local_timezone(), asks)?;
    let locale = value(settings.locale, "Language (locale)", "en_US.UTF-8".to_owned(), asks)?;
    let keymap = value(settings.keymap, "Console keyboard layout", "us".to_owned(), asks)?;
    let user = match settings.primary_user {
        Some(user) => Some(user),
        None if asks => Some(prompt("Your user name (empty: none)", "")?).filter(|u| !u.is_empty()),
        None => None,
    };
    let boot = if root.join("sys/firmware/efi").exists() || Path::new("/sys/firmware/efi").exists() {
        Boot::Efi
    } else {
        Boot::Bios(boot_disk(root))
    };
    let hardware = dir.join("hardware-configuration.nix");

    say!("\nlnix will write {}:", dir.display());
    if hardware.is_file() {
        say!("  hardware-configuration.nix   keep it");
    } else {
        say!("  hardware-configuration.nix   detect the hardware (nixos-generate-config)");
    }
    say!("  configuration.nix            import the hardware configuration and LightNix");
    say!("  lightnix.toml                the settings:");
    say!("      networking.hostName = {hostname:?}, with NetworkManager");
    say!("      time.timeZone = {timezone:?}");
    say!("      i18n.defaultLocale = {locale:?}, console.keyMap = {keymap:?}");
    say!("      programs downloaded for other Linux systems run (nix-ld), and AppImages too");
    match &boot {
        Boot::Efi => say!("      boot loader: systemd-boot (UEFI)"),
        Boot::Bios(Some(disk)) => say!("      boot loader: GRUB on {disk} (BIOS)"),
        Boot::Bios(None) => say!("      boot loader: GRUB (BIOS); the disk was not found, set boot.loader.grub.device"),
    }
    if let Some(user) = &user {
        say!("      user {user}, an administrator (wheel) and the machine's main user");
    }
    say!("  lnix.lock                    pin nixpkgs (downloads it once)");
    say!("  lightnix/                    the LightNix library");
    if let Some(url) = &settings.lnix {
        say!("  lnix                         installed into the system from {url}");
    }
    if !manage::confirm_change(settings.yes)? {
        return Ok(());
    }

    let pin = manage::pin_nixpkgs(settings.nixpkgs.as_deref(), settings.rev, settings.channel)?;
    let nix = Nix::new(None, None);
    let tree = nixpkgs::realise(&nix, &pin)?;
    let release = release(&nix, &tree)?;
    let hardware_config = if hardware.is_file() {
        None
    } else {
        Some(detect_hardware(root)?)
    };

    let mut config = Config::parse(&system::initial_config(user.as_deref()))?;
    let set = |config: &mut Config, path: &str, value: Value| -> anyhow::Result<()> {
        let path: Vec<&str> = path.split('.').collect();
        Ok(config.set(&path, value)?)
    };
    set(&mut config, "system.stateVersion", release.as_str().into())?;
    set(&mut config, "networking.hostName", hostname.as_str().into())?;
    set(&mut config, "networking.networkmanager.enable", true.into())?;
    set(&mut config, "time.timeZone", timezone.as_str().into())?;
    set(&mut config, "i18n.defaultLocale", locale.as_str().into())?;
    set(&mut config, "console.keyMap", keymap.as_str().into())?;
    // What beginners download (prebuilt programs, AppImages, those that
    // VSCode extensions or pip fetch) runs instead of failing with "Could not
    // start dynamically linked executable".
    set(&mut config, "programs.nix-ld.enable", true.into())?;
    set(&mut config, "programs.appimage.enable", true.into())?;
    set(&mut config, "programs.appimage.binfmt", true.into())?;
    match &boot {
        Boot::Efi => {
            set(&mut config, "boot.loader.systemd-boot.enable", true.into())?;
            set(&mut config, "boot.loader.efi.canTouchEfiVariables", true.into())?;
        }
        Boot::Bios(disk) => {
            set(&mut config, "boot.loader.grub.enable", true.into())?;
            if let Some(disk) = disk {
                set(&mut config, "boot.loader.grub.device", disk.as_str().into())?;
            }
        }
    }
    if let Some(user) = &user {
        config.set(&["users", "users", user, "isNormalUser"], true.into())?;
        let groups = toml_edit::Array::from_iter(["wheel", "networkmanager"]);
        config.set(&["users", "users", user, "extraGroups"], Value::Array(groups))?;
        config.set(&[LIGHTNIX, "primaryUser"], user.as_str().into())?;
    }
    let mut lock = Lock::new(pin);
    let lnix = settings.lnix.as_deref().and_then(|url| manage::lnix_itself(&config, url));
    if let Some(lnix) = &lnix {
        crate::flakes::add_self(&mut config, &mut lock, lnix)?;
    }

    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    if let Some(text) = &hardware_config {
        system::write_atomic(&hardware, text)?;
    }
    system::write_atomic(&system.configuration_path(), CONFIGURATION_NIX)?;
    system::write_atomic(&system.config_path(), &config.to_string())?;
    system::write_atomic(&system.lock_path(), &lock.to_toml())?;
    manage::report_entries(&system.write_bundle()?);
    manage::write_schema(system);

    let config_dir = absolute(dir);
    if root == Path::new("/") {
        say!("\nDone.");
        return manage::build_first(system, settings.lnix.as_deref(), lnix.is_some(), settings.yes);
    }
    say!("\nDone. Next:");
    say!(
        "  - install it: nixos-install --root {} -I nixpkgs={} -I nixos-config={}",
        root.display(),
        tree.display(),
        config_dir.join("configuration.nix").display()
    );
    if let Some(user) = &user {
        say!("  - set {user}'s password: nixos-enter --root {} -c 'passwd {user}'", root.display());
    }
    say!(
        "  - after booting it: `sudo lnix install <package>`, `sudo lnix enable <service>`; \
         the configuration is in /etc/nixos"
    );
    Ok(())
}

const CONFIGURATION_NIX: &str = "\
# Written by `lnix init`. The settings of this machine are in lightnix.toml,
# changed with lnix: `lnix install <package>`, `lnix enable <service>`,
# `lnix set <option> <value>`. What TOML cannot express goes here.
{ ... }:
{
  imports = [
    ./hardware-configuration.nix
    ./lightnix
  ];
}
";

/// `given`, else asked for with `default`, else `default`.
fn value(given: Option<String>, question: &str, default: String, asks: bool) -> anyhow::Result<String> {
    match given {
        Some(value) => Ok(value),
        None if asks => prompt(question, &default),
        None => Ok(default),
    }
}

fn prompt(question: &str, default: &str) -> anyhow::Result<String> {
    if default.is_empty() {
        eprint!("{question}: ");
    } else {
        eprint!("{question} [{default}]: ");
    }
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    let answer = answer.trim();
    Ok(if answer.is_empty() { default.to_owned() } else { answer.to_owned() })
}

/// The time zone of the running system, e.g. `Asia/Tokyo`.
fn local_timezone() -> String {
    std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|target| {
            let target = target.to_string_lossy().into_owned();
            target.split_once("zoneinfo/").map(|(_, zone)| zone.to_owned())
        })
        .filter(|zone| !zone.is_empty())
        .unwrap_or_else(|| "UTC".to_owned())
}

/// The disk `root` is mounted from, for GRUB on a BIOS machine.
fn boot_disk(root: &Path) -> Option<String> {
    let output = |command: &mut Command| -> Option<String> {
        let output = command.output().ok().filter(|o| o.status.success())?;
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        (!text.is_empty()).then_some(text)
    };
    let source = output(Command::new("findmnt").args(["-n", "-o", "SOURCE"]).arg(root))?;
    let disk = output(Command::new("lsblk").args(["-n", "-d", "-o", "PKNAME"]).arg(&source))?;
    Some(format!("/dev/{}", disk.lines().next()?))
}

/// hardware-configuration.nix for the machine, with the file systems
/// mounted at `root`.
fn detect_hardware(root: &Path) -> anyhow::Result<String> {
    let mut command = Command::new("nixos-generate-config");
    command.args(["--show-hardware-config", "--root"]).arg(root);
    let output = command
        .output()
        .context("running nixos-generate-config (lnix writes a new configuration on NixOS or its installer)")?;
    if !output.status.success() {
        bail!(
            "nixos-generate-config failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The NixOS release of a nixpkgs tree (`26.05`), for system.stateVersion.
fn release(nix: &Nix, tree: &Path) -> anyhow::Result<String> {
    let expr = format!(
        "(import ({})).trivial.release",
        light_nix::nix::nix_path_expr(&tree.join("lib"))
    );
    let output = nix.eval_expr(&expr)?;
    serde_json::from_slice(&output).context("reading the NixOS release")
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_owned())
}
