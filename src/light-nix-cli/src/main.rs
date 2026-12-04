use std::fs::File;
use std::io::{BufReader, BufWriter, Write as _};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use light_nix::schema::Extractor;
use light_nix_core::schema::json_schema::{self, JsonSchemaOptions};
use light_nix_core::schema::model::Schema;
use light_nix_core::schema::raw::RawDocument;
use light_nix_core::schema::stats::Stats;

#[derive(Parser)]
#[command(name = "lnix", version, about = "LightNix")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Option schema tooling
    #[command(subcommand)]
    Schema(SchemaCommand),
}

#[derive(Subcommand)]
enum SchemaCommand {
    /// Extract the NixOS option schema IR from nixpkgs
    Extract {
        /// nixpkgs source tree (defaults to <nixpkgs>)
        #[arg(long)]
        nixpkgs: Option<PathBuf>,
        #[arg(long)]
        system: Option<String>,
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

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Schema(command) => schema(command),
    }
}

fn schema(command: SchemaCommand) -> anyhow::Result<()> {
    match command {
        SchemaCommand::Extract {
            nixpkgs,
            system,
            jobs,
            output,
        } => {
            let mut extractor = Extractor {
                nixpkgs,
                system,
                ..Extractor::default()
            };
            if let Some(jobs) = jobs {
                extractor.jobs = jobs;
            }
            let extraction = extractor.extract_nixos()?;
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
