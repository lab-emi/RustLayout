//! CLI driver for generating canonical fixtures, hostile fuzz suites, and multi-GB stress GDSII files.

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use rustlayout_benchgen::{
    StressProfile, generate_canonical_suite, generate_hostile_suite, generate_stress_gds,
};

#[derive(Debug, Parser)]
#[command(
    name = "rustlayout-benchgen",
    about = "Deterministic GDSII fixture & stress generator"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Generate the canonical geometry correctness fixture suite + canonical.lyp.
    Canonical {
        /// Output directory (e.g., fixtures/canonical).
        #[arg(long, default_value = "fixtures/canonical")]
        out_dir: PathBuf,
    },
    /// Generate the hostile/corrupted GDSII fuzz fixture suite.
    Hostile {
        /// Output directory (e.g., fixtures/hostile).
        #[arg(long, default_value = "fixtures/hostile")]
        out_dir: PathBuf,
    },
    /// Generate a deterministic scale stress GDSII file (100 MiB .. 10 GiB).
    Stress {
        /// Workload profile.
        #[arg(long, value_enum)]
        profile: StressProfile,
        /// Output GDSII path (defaults to bench-artifacts/<profile_default>).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Target file size in MiB (defaults to profile size).
        #[arg(long)]
        size_mib: Option<u64>,
        /// Deterministic PRNG seed.
        #[arg(long, default_value_t = 0x5255_5354_4C41_5901)]
        seed: u64,
    },
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Command::Canonical { out_dir } => {
            let items = generate_canonical_suite(&out_dir)?;
            let json = serde_json::to_string_pretty(&items)?;
            #[expect(clippy::print_stdout, reason = "CLI emits JSON receipt to stdout")]
            {
                println!("{json}");
            }
        }
        Command::Hostile { out_dir } => {
            let items = generate_hostile_suite(&out_dir)?;
            let json = serde_json::to_string_pretty(&items)?;
            #[expect(clippy::print_stdout, reason = "CLI emits JSON receipt to stdout")]
            {
                println!("{json}");
            }
        }
        Command::Stress {
            profile,
            out,
            size_mib,
            seed,
        } => {
            let out_path = out.unwrap_or_else(|| {
                PathBuf::from("bench-artifacts").join(profile.default_filename())
            });
            let receipt = generate_stress_gds(profile, &out_path, size_mib, seed)?;
            let json = serde_json::to_string_pretty(&receipt)?;
            #[expect(clippy::print_stdout, reason = "CLI emits JSON receipt to stdout")]
            {
                println!("{json}");
            }
        }
    }
    Ok(())
}
