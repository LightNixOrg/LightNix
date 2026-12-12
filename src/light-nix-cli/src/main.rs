use std::fs::File;
use std::io::{BufReader, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use light_nix::recipe::Verifier;
use light_nix::schema::Extractor;
use light_nix_core::recipe;
use light_nix_core::schema::json_schema::{self, JsonSchemaOptions};
use light_nix_core::schema::model::Schema;
use light_nix_core::schema::raw::RawDocument;
use light_nix_core::schema::stats::Stats;

#[macro_use]
mod render;
mod flakes;
mod fresh;
mod gc;
mod history;
mod inputs;
mod manage;
mod migrate;
mod migrate_flake;
mod options;
mod query;
mod search;

#[derive(Parser)]
#[command(name = "lnix", version, about = "LightNix")]
struct Cli {
    #[command(subcommand)]
    command: Command,
    /// How to print errors and warnings: for people, or as JSON lines on
    /// stdout (other output then goes to stderr)
    #[arg(long, global = true, value_enum, default_value_t = render::MessageFormat::Human)]
    message_format: render::MessageFormat,
}

#[derive(Subcommand)]
enum Command {
    /// Set up a NixOS configuration directory (/etc/nixos) for LightNix,
    /// with `--user` your home-manager configuration, or with `--project` a
    /// development shell in the working directory. Where there is no
    /// configuration yet (installing NixOS: `lnix init --root /mnt`), a new
    /// one is written with its settings in lightnix.toml
    Init {
        #[command(flatten)]
        target: manage::Target,
        /// Set up a development shell for the project in the working
        /// directory (or --dir) instead
        #[arg(long, conflicts_with_all = ["user", "primary_user"])]
        project: bool,
        /// Pin the latest revision of this channel (e.g. nixos-unstable)
        /// instead of the nixpkgs the system uses today
        #[arg(long)]
        channel: Option<String>,
        /// Pin this nixpkgs git revision
        #[arg(long)]
        rev: Option<String>,
        /// The main user of the machine (default: the user running sudo)
        #[arg(long, conflicts_with = "user")]
        primary_user: Option<String>,
        /// The flake lnix installs itself from into the system, so that
        /// `lnix update` updates it (default: github:LightNixOrg/LightNix;
        /// a directory works too)
        #[arg(long, value_name = "FLAKE", conflicts_with_all = ["user", "project"])]
        lnix_from: Option<String>,
        /// Do not install lnix itself into the system
        #[arg(long, conflicts_with = "lnix_from")]
        no_lnix: bool,
        /// With --project: do not write a flake.nix for `nix develop` (the
        /// shell is still there for nix-shell and `lnix develop`)
        #[arg(long, requires = "project")]
        no_flake: bool,
        /// Do not ask for confirmation
        #[arg(short, long)]
        yes: bool,
        #[command(flatten)]
        fresh: manage::FreshArgs,
    },
    /// Install packages: add them to lightnix.toml and rebuild
    Install {
        /// Attribute paths in nixpkgs, optionally at a version: `nodejs@22`
        /// is the newest 22.x, `nodejs@20.15.1` that release, from an older
        /// nixpkgs if need be (found with nixhub.io, pinned in lnix.lock).
        /// Or flakes, installed as a whole with the modules they come with
        /// and their recipe: `github:bea4dev/ShojiWM`, `owner/repo`, a URL
        /// or a directory (`lnix remove shojiwm` removes it again)
        #[arg(required = true)]
        packages: Vec<String>,
        #[command(flatten)]
        how: manage::InstallHow,
        #[command(flatten)]
        target: manage::Target,
        #[command(flatten)]
        rebuild: manage::Rebuild,
        #[arg(short, long)]
        yes: bool,
    },
    /// Remove packages from lightnix.toml and rebuild
    Remove {
        /// `nodejs` removes `nodejs@22` too; a flake installed as a whole
        /// goes by its name (`shojiwm`) or URL, and its input with it
        #[arg(required = true)]
        packages: Vec<String>,
        #[command(flatten)]
        target: manage::Target,
        #[command(flatten)]
        rebuild: manage::Rebuild,
        #[arg(short, long)]
        yes: bool,
    },
    /// List the packages lightnix.toml installs
    List {
        /// Print the packages as a JSON array
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        target: manage::Target,
    },
    /// Show what nixpkgs says about packages, and how lnix installs them
    Info {
        /// Attribute paths in nixpkgs
        #[arg(required = true)]
        packages: Vec<String>,
        #[command(flatten)]
        target: manage::Target,
    },
    /// Enable services and modules and rebuild, e.g. `lnix enable openssh`
    /// (services.openssh), `lnix enable ly` (services.displayManager.ly)
    Enable {
        /// Module paths, the last name of one, or packages whose service to enable
        #[arg(required = true)]
        names: Vec<String>,
        #[command(flatten)]
        target: manage::Target,
        #[command(flatten)]
        rebuild: manage::Rebuild,
    },
    /// Disable services and modules and rebuild
    Disable {
        #[arg(required = true)]
        names: Vec<String>,
        #[command(flatten)]
        target: manage::Target,
        #[command(flatten)]
        rebuild: manage::Rebuild,
    },
    /// Show an option: what it does, its setting in lightnix.toml and its
    /// value in the configuration
    Get {
        /// Dotted option path
        option: String,
        #[command(flatten)]
        target: manage::Target,
    },
    /// Set an option in lightnix.toml and rebuild, e.g.
    /// `lnix set services.openssh.enable true`,
    /// `lnix set --add users.users.alice.extraGroups video`
    Set {
        /// Dotted option path
        option: String,
        /// The value, read as the option's type says: `true`, `22`,
        /// `["a", "b"]`, or text (quoted or not)
        value: String,
        /// Add the value to the list option instead
        #[arg(long, conflicts_with = "remove")]
        add: bool,
        /// Remove the value from the list option instead
        #[arg(long)]
        remove: bool,
        /// Set the option even if the option schema does not know it, or the
        /// value is not one it takes
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        target: manage::Target,
        #[command(flatten)]
        rebuild: manage::Rebuild,
    },
    /// Remove an option from lightnix.toml and rebuild
    Unset {
        option: String,
        #[command(flatten)]
        target: manage::Target,
        #[command(flatten)]
        rebuild: manage::Rebuild,
    },
    /// Build the configuration with the pinned nixpkgs; `switch` activates a
    /// home-manager configuration, and for a project the packages of its
    /// shell are built
    Rebuild {
        #[arg(value_enum, default_value_t = manage::ActionArg::Switch)]
        action: manage::ActionArg,
        #[command(flatten)]
        target: manage::Target,
    },
    /// Move the pinned nixpkgs to the latest revision of its channel, and the
    /// packages at a version to the newest within it (`nodejs@22`), and rebuild
    Update {
        /// Follow this channel from now on
        #[arg(long)]
        channel: Option<String>,
        #[command(flatten)]
        target: manage::Target,
        #[command(flatten)]
        rebuild: manage::Rebuild,
        #[arg(short, long)]
        yes: bool,
    },
    /// Move the settings of configuration.nix (with --user home.nix) that
    /// are written out literally to lightnix.toml, checking that the
    /// configuration stays the same. Of a flake, also the modules of its
    /// inputs that flake.nix imports (`shojiwm.nixosModules.default`), which
    /// become lightnix.inputs pinned where flake.lock has them, and the
    /// settings written out in flake.nix
    Migrate {
        /// Only show what would move
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        target: manage::Target,
        #[command(flatten)]
        rebuild: manage::Rebuild,
        #[arg(short, long)]
        yes: bool,
    },
    /// Show the changes lnix made to the configuration, newest first
    History {
        /// Show at most this many changes (0: all)
        #[arg(short = 'n', long, default_value_t = 10)]
        limit: usize,
        #[command(flatten)]
        target: manage::Target,
    },
    /// Free disk space: delete old generations of the system (with --user,
    /// of home-manager), all but the newest 3 by default, then the store
    /// paths nothing uses any more. The current and the booted generation
    /// always stay, and `lnix rollback` still goes back: it builds again
    Gc {
        /// How many of the newest generations to keep, besides the current one
        #[arg(long, default_value_t = 3)]
        keep: usize,
        /// Keep the generations of the last DAYS days too
        #[arg(long, value_name = "DAYS")]
        older_than: Option<u64>,
        /// Delete all generations but the current (and the booted) one
        #[arg(long, conflicts_with_all = ["keep", "older_than"])]
        all: bool,
        /// Also hard-link identical files in the store (nix-store --optimise)
        #[arg(long)]
        optimise: bool,
        /// Only show what would be deleted
        #[arg(long)]
        dry_run: bool,
        /// Your home-manager generations instead of the system's
        #[arg(long)]
        user: bool,
        /// The generations of another profile
        #[arg(long, hide = true, conflicts_with = "user")]
        profile: Option<PathBuf>,
        #[arg(short, long)]
        yes: bool,
    },
    /// Go back to the configuration before the last change (or as entry ID
    /// of `lnix history` has it) and rebuild; repeat to go further back
    Rollback {
        /// The entry of `lnix history` to go back to
        id: Option<u32>,
        #[command(flatten)]
        target: manage::Target,
        #[command(flatten)]
        rebuild: manage::Rebuild,
        #[arg(short, long)]
        yes: bool,
    },
    /// Enter the development shell of the project, as `nix develop` does
    /// (it is `nix develop` when the project's flake has the shell), after
    /// checking lightnix.toml and pinning its packages:
    /// `lnix develop -c cargo build`
    #[command(alias = "shell")]
    Develop {
        /// Clear the environment, as `nix develop -i` and `nix-shell --pure` do
        #[arg(short, long, visible_alias = "pure")]
        ignore_environment: bool,
        /// Run this command with its arguments in the shell instead of an
        /// interactive one: everything after it belongs to it
        #[arg(short = 'c', long, num_args = 1.., allow_hyphen_values = true, value_name = "COMMAND")]
        command: Vec<String>,
        /// A command to run, as after `-c`: `lnix develop -- cargo build`
        #[arg(last = true, hide = true)]
        rest: Vec<String>,
        #[command(flatten)]
        target: manage::Target,
    },
    /// Search the packages of the nixpkgs the configuration is built with,
    /// e.g. `lnix search image editor`
    Search {
        /// Words that must all appear in a package's name or description
        #[arg(required = true)]
        terms: Vec<String>,
        /// Show at most this many packages (0: all)
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        /// Print the packages as a JSON array
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        target: manage::Target,
    },
    /// Find options
    #[command(subcommand)]
    Option(OptionCommand),
    /// Flakes to take packages and modules from, without editing flake.nix:
    /// `lnix input add ags github:aylur/ags`, then `lnix install ags#agsFull`
    #[command(subcommand)]
    Input(InputCommand),
    /// The option schema of lightnix.toml for editors, and schema tooling
    #[command(subcommand)]
    Schema(SchemaCommand),
    /// Recipe tooling
    #[command(subcommand)]
    Recipe(RecipeCommand),
}

#[derive(Subcommand)]
enum OptionCommand {
    /// Search the options of the configuration, e.g. `lnix option search ssh`
    Search {
        /// Words that must all appear in an option's path or description
        #[arg(required = true)]
        terms: Vec<String>,
        /// Show at most this many options (0: all)
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        /// Print the options as a JSON array
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        target: manage::Target,
    },
}

#[derive(Subcommand)]
enum InputCommand {
    /// Add a flake (or change its URL), locked in lnix.lock
    Add {
        /// The name its packages are installed with: `<name>#<package>`
        name: String,
        /// Flake reference, e.g. `github:aylur/ags`
        url: String,
        /// Import this module of the flake (`nixosModules.<name>`, for
        /// --user `homeManagerModules.<name>`); repeatable
        #[arg(long = "module", value_name = "NAME")]
        modules: Vec<String>,
        #[command(flatten)]
        target: manage::Target,
        #[command(flatten)]
        rebuild: manage::Rebuild,
        #[arg(short, long)]
        yes: bool,
    },
    /// Remove flakes
    Remove {
        #[arg(required = true)]
        names: Vec<String>,
        #[command(flatten)]
        target: manage::Target,
        #[command(flatten)]
        rebuild: manage::Rebuild,
        #[arg(short, long)]
        yes: bool,
    },
    /// List the flakes and the revisions they are locked at
    List {
        #[command(flatten)]
        target: manage::Target,
    },
    /// Lock flakes (all by default) at their latest revisions, and rebuild
    Update {
        names: Vec<String>,
        #[command(flatten)]
        target: manage::Target,
        #[command(flatten)]
        rebuild: manage::Rebuild,
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum RecipeCommand {
    /// Generate recipes from a schema IR (nix/recipes/<scope>/generated.toml);
    /// those of home-manager only suggest modules
    Generate {
        ir: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        /// nixpkgs the IR was extracted from (defaults to <nixpkgs>)
        #[arg(long)]
        nixpkgs: Option<PathBuf>,
        #[arg(long)]
        system: Option<String>,
        /// Parallel evaluations (each uses ~0.7 GB of memory)
        #[arg(short, long)]
        jobs: Option<usize>,
        /// Skip evaluating each recipe; applied recipes then keep installing
        /// the package explicitly
        #[arg(long)]
        no_verify: bool,
    },
}

#[derive(Subcommand)]
enum SchemaCommand {
    /// Write lightnix/schema.json, the JSON Schema editors (taplo, tombi)
    /// use to complete and check lightnix.toml; `init` and `update` write it
    /// too, run this after adding modules to configuration.nix
    Write {
        #[command(flatten)]
        target: manage::Target,
    },
    /// Extract the option schema IR of NixOS (or home-manager) from nixpkgs
    Extract {
        #[arg(long, value_enum, default_value_t = ExtractScope::Nixos)]
        scope: ExtractScope,
        /// nixpkgs source tree (defaults to <nixpkgs>)
        #[arg(long)]
        nixpkgs: Option<PathBuf>,
        /// home-manager source tree (defaults to <home-manager>)
        #[arg(long)]
        home_manager: Option<PathBuf>,
        #[arg(long)]
        system: Option<String>,
        /// Include the options declared by this configuration.nix's (or
        /// home.nix's) imports (it must import the LightNix library)
        #[arg(long)]
        configuration: Option<PathBuf>,
        /// Parallel evaluations (each uses ~0.7 GB of memory)
        #[arg(short, long)]
        jobs: Option<usize>,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Show how much of a schema IR is representable in TOML
    Stats { ir: PathBuf },
    /// Convert a schema IR into JSON Schema for taplo / tombi
    JsonSchema {
        ir: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        /// Allow keys that are not declared options
        #[arg(long)]
        loose: bool,
        #[arg(long)]
        include_internal: bool,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ExtractScope {
    Nixos,
    Home,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    render::set_format(cli.message_format);
    light_nix::bundle::set_commands(commands_reference);
    match run(cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            render::error(&error);
            ExitCode::FAILURE
        }
    }
}

/// lightnix/COMMANDS.md: the help of every command, for AI agents.
fn commands_reference() -> String {
    use clap::CommandFactory as _;
    fn walk(command: &mut clap::Command, name: &str, out: &mut String) {
        for sub in command.get_subcommands_mut() {
            if sub.is_hide_set() || sub.get_name() == "help" {
                continue;
            }
            let name = format!("{name} {}", sub.get_name());
            let help = sub.render_long_help().to_string();
            out.push_str(&format!("\n## `{name}`\n\n```text\n{}\n```\n", help.trim_end()));
            walk(sub, &name, out);
        }
    }
    let mut cli = Cli::command();
    cli.build();
    let mut out = format!(
        "# lnix commands\n\n\
         Written by lnix {} from its own help, which `lnix <command> --help` prints too. \
         AGENTS.md next to this file explains LightNix.\n",
        env!("CARGO_PKG_VERSION")
    );
    walk(&mut cli, "lnix", &mut out);
    out
}

fn run(command: Command) -> anyhow::Result<()> {
    match command {
        Command::Init {
            target,
            project,
            channel,
            rev,
            primary_user,
            lnix_from,
            no_lnix,
            no_flake,
            yes,
            fresh,
        } => manage::init(manage::InitArgs {
            target,
            project,
            channel,
            rev,
            primary_user,
            lnix: (!no_lnix).then(|| lnix_from.unwrap_or_else(|| flakes::LNIX_FLAKE.to_owned())),
            flake: !no_flake,
            yes,
            fresh,
        }),
        Command::Install {
            packages,
            how,
            target,
            rebuild,
            yes,
        } => manage::install(target, packages, how, rebuild, yes),
        Command::Remove {
            packages,
            target,
            rebuild,
            yes,
        } => manage::remove(target, packages, rebuild, yes),
        Command::List { json, target } => query::list(target, json),
        Command::Info { packages, target } => query::info(target, packages),
        Command::Enable { names, target, rebuild } => options::switch(target, names, true, rebuild),
        Command::Disable { names, target, rebuild } => options::switch(target, names, false, rebuild),
        Command::Get { option, target } => options::get(target, &option),
        Command::Set {
            option,
            value,
            add,
            remove,
            force,
            target,
            rebuild,
        } => {
            let mode = match (add, remove) {
                (true, _) => manage::SetMode::Add,
                (_, true) => manage::SetMode::Remove,
                _ => manage::SetMode::Replace,
            };
            manage::set(target, &option, &value, mode, force, rebuild)
        }
        Command::Unset {
            option,
            target,
            rebuild,
        } => manage::unset(target, &option, rebuild),
        Command::Rebuild { action, target } => manage::rebuild(target, action),
        Command::Update {
            channel,
            target,
            rebuild,
            yes,
        } => manage::update(target, channel, rebuild, yes),
        Command::Migrate {
            dry_run,
            target,
            rebuild,
            yes,
        } => migrate::migrate(target, rebuild, dry_run, yes),
        Command::History { limit, target } => history::list(target, limit),
        Command::Gc {
            keep,
            older_than,
            all,
            optimise,
            dry_run,
            user,
            profile,
            yes,
        } => gc::gc(gc::GcArgs {
            user,
            profile,
            keep,
            older_than,
            all,
            optimise,
            dry_run,
            yes,
        }),
        Command::Rollback {
            id,
            target,
            rebuild,
            yes,
        } => history::rollback(target, id, rebuild, yes),
        Command::Develop {
            ignore_environment,
            mut command,
            rest,
            target,
        } => {
            command.extend(rest);
            manage::develop(target, ignore_environment, command)
        }
        Command::Search {
            terms,
            limit,
            json,
            target,
        } => search::search(search::SearchArgs {
            target,
            terms,
            limit,
            json,
        }),
        Command::Option(OptionCommand::Search {
            terms,
            limit,
            json,
            target,
        }) => options::search(target, terms, limit, json),
        Command::Input(InputCommand::Add {
            name,
            url,
            modules,
            target,
            rebuild,
            yes,
        }) => inputs::add(target, &name, &url, modules, rebuild, yes),
        Command::Input(InputCommand::Remove {
            names,
            target,
            rebuild,
            yes,
        }) => inputs::remove(target, names, rebuild, yes),
        Command::Input(InputCommand::List { target }) => inputs::list(target),
        Command::Input(InputCommand::Update {
            names,
            target,
            rebuild,
            yes,
        }) => inputs::update(target, names, rebuild, yes),
        Command::Schema(command) => schema(command),
        Command::Recipe(command) => recipe(command),
    }
}

fn schema(command: SchemaCommand) -> anyhow::Result<()> {
    match command {
        SchemaCommand::Write { target } => manage::schema(target),
        SchemaCommand::Extract {
            scope,
            nixpkgs,
            home_manager,
            system,
            configuration,
            jobs,
            output,
        } => {
            let mut extractor = Extractor {
                nixpkgs,
                system,
                configuration,
                home_manager,
                ..Extractor::default()
            };
            if let Some(jobs) = jobs {
                extractor.jobs = jobs;
            }
            let extraction = match scope {
                ExtractScope::Nixos => extractor.extract_nixos()?,
                ExtractScope::Home => extractor.extract_home()?,
            };
            let report = &extraction.report;
            eprintln!(
                "options: {}, deferred resolved: {} in {} round(s), failed: {}, left: {}, nix calls: {}",
                extraction.document.options.len(),
                report.resolved,
                report.rounds,
                report.failed.len(),
                report.unresolved,
                report.nix_calls,
            );
            for (origin, message) in &report.failed {
                eprintln!("  failed: {} {:?}: {message}", origin.path.join("."), origin.route);
            }
            write_json(&output, &extraction.document)
        }
        SchemaCommand::Stats { ir } => {
            let schema = Schema::from_raw(&read_ir(&ir)?);
            print!("{}", Stats::of(&schema));
            Ok(())
        }
        SchemaCommand::JsonSchema {
            ir,
            output,
            loose,
            include_internal,
        } => {
            let schema = Schema::from_raw(&read_ir(&ir)?);
            let options = JsonSchemaOptions {
                strict: !loose,
                include_internal,
            };
            write_json(&output, &json_schema::generate(&schema, &options))
        }
    }
}

fn recipe(command: RecipeCommand) -> anyhow::Result<()> {
    match command {
        RecipeCommand::Generate {
            ir,
            output,
            nixpkgs,
            system,
            jobs,
            no_verify,
        } => {
            let document = read_ir(&ir)?;
            let candidates = recipe::candidates(&document);
            let meta = |key: &str| document.meta.get(key).and_then(|v| v.as_str()).unwrap_or("unknown");
            if meta("scope") == "home" {
                // home-manager's modules write the programs' configuration
                // files, which may be there already: suggestions only.
                let recipes = recipe::suggestions(&candidates);
                eprintln!("{} suggestion-only recipe(s)", recipes.len());
                let header = format!(
                    "Generated by `lnix recipe generate` from home-manager {} and nixpkgs {} ({}).\n\
                     Do not edit: curated.toml takes precedence over this file.",
                    meta("homeManagerRelease"),
                    meta("nixpkgsVersion"),
                    meta("nixpkgsRevision"),
                );
                return std::fs::write(&output, recipe::to_toml(&recipes, &header))
                    .with_context(|| format!("writing {}", output.display()));
            }
            let verified = if no_verify {
                None
            } else {
                let mut verifier = Verifier {
                    nixpkgs,
                    system,
                    ..Verifier::default()
                };
                if let Some(jobs) = jobs {
                    verifier.jobs = jobs;
                }
                let to_verify = recipe::to_verify(&candidates);
                let verified = verifier.verify(&to_verify)?;
                eprintln!(
                    "verified {} candidate(s) with {} nix call(s)",
                    to_verify.len(),
                    verified.nix_calls
                );
                Some(verified.results)
            };
            let recipes = recipe::build(&candidates, verified.as_ref());
            let applied = recipes.iter().filter(|r| !r.enable.is_empty()).count();
            let rejected = recipes.iter().filter(|r| r.note.is_some()).count();
            eprintln!(
                "{} recipe(s): {applied} applied, {rejected} not applied automatically, {} suggestion-only",
                recipes.len(),
                recipes.len() - applied - rejected,
            );
            let header = format!(
                "Generated by `lnix recipe generate` from nixpkgs {} ({}).\n\
                 Do not edit: curated.toml takes precedence over this file.",
                meta("nixpkgsVersion"),
                meta("nixpkgsRevision"),
            );
            std::fs::write(&output, recipe::to_toml(&recipes, &header))
                .with_context(|| format!("writing {}", output.display()))
        }
    }
}

fn read_ir(path: &Path) -> anyhow::Result<RawDocument> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    serde_json::from_reader(BufReader::new(file))
        .with_context(|| format!("reading schema IR from {}", path.display()))
}

fn write_json(path: &Path, value: &impl serde::Serialize) -> anyhow::Result<()> {
    let file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut writer = BufWriter::new(file);
    serde_json::to_writer(&mut writer, value)?;
    writer.flush()?;
    Ok(())
}
