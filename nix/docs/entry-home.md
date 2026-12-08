## This home-manager configuration is managed by LightNix

Its settings are in `lightnix.toml` (home-manager options written in TOML),
and they are changed with `lnix`, a package manager like pacman or apt.
`--user` picks this configuration from anywhere; no sudo:

| To | Run |
|---|---|
| install / remove a package | `lnix install --user <pkg>...` / `lnix remove --user <pkg>...` |
| find a package / an option | `lnix search <words>` / `lnix option search --user <words>` |
| enable / disable a program or service | `lnix enable --user git` / `lnix disable --user git` |
| set / remove any option | `lnix set --user <option> <value>` / `lnix unset --user <option>` |
| add to / remove from a list option | `lnix set --user --add <option> <value>` / `--remove` |
| see an option: docs, setting, value | `lnix get --user <option>` |
| list the installed packages | `lnix list --user` |
| use a flake's packages or modules | `lnix input add --user <name> <url>`, then `lnix install --user <name>#<pkg>` |
| update nixpkgs and rebuild | `lnix update --user` |
| build after a hand edit | `lnix rebuild --user check`, then `lnix rebuild --user` |
| see / undo lnix's changes | `lnix history --user` / `lnix rollback --user` |
| free disk space | `lnix gc --user` |

Rules:

- **Use the lnix commands** rather than editing files: they check the
  change against the home-manager option schema, keep the comments of
  lightnix.toml, record it in `lnix history`, rebuild, and put everything
  back if the build fails. `lnix <command> --help` tells more.
- **Never edit `lightnix/`**: lnix rewrites it. Edit `lightnix.toml` by hand
  only when no command fits, `home.nix` only for what TOML cannot express
  (functions, `mkForce`, expressions using `config`), and never `lnix.lock`.
- Add `--yes` to skip the questions, `--message-format json` for
  machine-readable errors.

Read `lightnix/AGENTS.md` before anything more: the format of lightnix.toml
and recipes, how lnix works, and a map of its source in `lightnix/source/`.
`lightnix/COMMANDS.md` has the help of every command.
