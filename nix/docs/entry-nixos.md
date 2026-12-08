## This NixOS configuration is managed by LightNix

Its settings are in `lightnix.toml` (NixOS options written in TOML), and they
are changed with `lnix`, a package manager like pacman or apt:

| To | Run |
|---|---|
| install / remove a package | `sudo lnix install <pkg>...` / `sudo lnix remove <pkg>...` |
| find a package / an option | `lnix search <words>` / `lnix option search <words>` |
| enable / disable a service or module | `sudo lnix enable openssh` / `sudo lnix disable openssh` |
| set / remove any option | `sudo lnix set <option> <value>` / `sudo lnix unset <option>` |
| add to / remove from a list option | `sudo lnix set --add <option> <value>` / `--remove` |
| see an option: docs, setting, value | `lnix get <option>` |
| list the installed packages | `lnix list` |
| use a flake's packages or modules | `sudo lnix input add <name> <url>`, then `sudo lnix install <name>#<pkg>` |
| update nixpkgs and rebuild | `sudo lnix update` |
| build after a hand edit | `lnix rebuild check`, then `sudo lnix rebuild` |
| see / undo lnix's changes | `lnix history` / `sudo lnix rollback` |
| free disk space | `sudo lnix gc` |

Rules:

- **Use the lnix commands** rather than editing files: they check the
  change against the NixOS option schema, keep the comments of
  lightnix.toml, record it in `lnix history`, rebuild, and put everything
  back if the build fails. `lnix <command> --help` tells more.
- **Never edit `lightnix/`**: lnix rewrites it. Edit `lightnix.toml` by hand
  only when no command fits, `configuration.nix` only for what TOML cannot
  express (functions, `mkForce`, expressions using `config`), and never
  `lnix.lock`.
- Changing the system needs root. When you cannot run `sudo` (it asks for a
  password), give the user the exact command to run. Add `--yes` to skip the
  questions, `--message-format json` for machine-readable errors.

Read `lightnix/AGENTS.md` before anything more: the format of lightnix.toml
and recipes, how lnix works, and a map of its source in `lightnix/source/`.
`lightnix/COMMANDS.md` has the help of every command.
