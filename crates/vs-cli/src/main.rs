use anyhow::Result;
use clap::{Parser, Subcommand};
use std::fs;
use std::path::PathBuf;
use vs_core::{
    apply_load_order_profile, build_pack_manifest, optimize_mods_dir, scan_mods_dir,
    sync_client_with_manifest, LoadOrderProfile, WorldforgeManifest,
};

#[derive(Parser)]
#[command(
    name = "vs-worldforge",
    about = "VS Worldforge — Vintage Story Mod Load Order, Optimizer & Server Sync"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Scan a Mods directory for dependency order, duplicates, JSON patch conflicts, and heavy assets
    Scan {
        #[arg(short, long)]
        mods_dir: PathBuf,
    },
    /// Losslessly optimize mod PNG textures and strip junk files from mod archives
    Optimize {
        #[arg(short, long)]
        mods_dir: PathBuf,
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Export or apply a load-order & mod-disable profile
    Order {
        #[arg(short, long)]
        mods_dir: PathBuf,
        /// Path to worldforge-order.json profile
        #[arg(short, long, default_value = "worldforge-order.json")]
        profile: PathBuf,
        /// Apply the profile (quarantines disabled mods & builds _worldforge_loadorder.zip)
        #[arg(long, default_value_t = false)]
        apply: bool,
    },
    /// Export a server/host modpack + ModConfig manifest for multiplayer sync
    Pack {
        /// Path to VintagestoryData folder (containing Mods and ModConfig)
        #[arg(short, long)]
        game_data: PathBuf,
        #[arg(short, long, default_value = "worldforge-manifest.json")]
        out: PathBuf,
    },
    /// Sync a client's Mods and ModConfig against a server manifest
    Sync {
        #[arg(short, long)]
        game_data: PathBuf,
        #[arg(short, long, default_value = "worldforge-manifest.json")]
        manifest: PathBuf,
        /// Overwrite local ModConfig files with the server's standardized configs
        #[arg(long, default_value_t = true)]
        apply_configs: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Scan { mods_dir } => {
            let report = scan_mods_dir(&mods_dir)?;

            println!("=== VS Worldforge — Mod Scan Report ===");
            println!(
                "Scanned {} mods ({:.2} MB total)\n",
                report.mods.len(),
                report.total_mods_size_mb
            );

            if !report.suspected_duplicates.is_empty() {
                println!(
                    "[!] SUSPECTED DUPLICATE / FORK MODS ({}):",
                    report.suspected_duplicates.len()
                );
                for (a, b) in &report.suspected_duplicates {
                    println!(
                        "  - '{}' and '{}' appear to be variants/duplicates of the same mod!",
                        a, b
                    );
                }
                println!();
            }

            if !report.missing_dependencies.is_empty() {
                println!(
                    "[!] MISSING DEPENDENCIES ({}):",
                    report.missing_dependencies.len()
                );
                for (modid, dep, ver) in &report.missing_dependencies {
                    println!("  - {} requires {} ({})", modid, dep, ver);
                }
                println!();
            }

            if !report.patch_conflicts.is_empty() {
                println!(
                    "[!] JSON PATCH COLLISIONS ({}):",
                    report.patch_conflicts.len()
                );
                for conflict in &report.patch_conflicts {
                    let mods_str: Vec<String> = conflict
                        .mods_involved
                        .iter()
                        .map(|(id, op)| format!("{} [{}]", id, op))
                        .collect();
                    println!(
                        "  - {} @ {}  -->  {}",
                        conflict.target_file,
                        conflict.json_path,
                        mods_str.join(" vs ")
                    );
                }
                println!();
            } else {
                println!("[OK] Zero overlapping JSON patch paths detected.\n");
            }

            println!(
                "Resolved Topological Load Order ({}{}):",
                report.load_order.len(),
                if report.dependency_cycles {
                    " - WARNING: CYCLE DETECTED"
                } else {
                    ""
                }
            );
            for (idx, modid) in report.load_order.iter().enumerate() {
                println!("  {:>2}. {}", idx + 1, modid);
            }
            println!();

            let mut by_png = report.mods.clone();
            by_png.sort_by(|a, b| b.total_png_bytes.cmp(&a.total_png_bytes));
            println!("Top Texture-Heavy Mods (Optimization Candidates):");
            for m in by_png.iter().take(5) {
                println!(
                    "  - {:<25} | {:>4} PNGs | {:>6.2} MB | Code DLL: {}",
                    m.info.modid,
                    m.png_count,
                    m.total_png_bytes as f64 / (1024.0 * 1024.0),
                    if m.has_code_dll { "Yes" } else { "No" }
                );
            }
        }

        Commands::Optimize { mods_dir, dry_run } => {
            let backup_dir = mods_dir.join("_worldforge_backups");
            println!(
                "{}Running parallel lossless PNG & archive optimization on {:?}...",
                if dry_run { "[DRY RUN] " } else { "" },
                mods_dir
            );

            let summary = optimize_mods_dir(
                &mods_dir,
                if dry_run { None } else { Some(&backup_dir) },
                dry_run,
            )?;

            let saved_bytes = summary.bytes_before.saturating_sub(summary.bytes_after);
            let pct = if summary.bytes_before > 0 {
                (saved_bytes as f64 / summary.bytes_before as f64) * 100.0
            } else {
                0.0
            };

            println!("\n=== VS Worldforge — Optimization Summary ===");
            println!("Archives scanned:     {}", summary.archives_processed);
            println!("PNGs crushed:         {}", summary.pngs_optimized);
            println!("Junk files stripped:  {}", summary.junk_files_stripped);
            println!(
                "Total size:           {:.2} MB -> {:.2} MB (Saved {:.2} MB / {:.1}%)",
                summary.bytes_before as f64 / (1024.0 * 1024.0),
                summary.bytes_after as f64 / (1024.0 * 1024.0),
                saved_bytes as f64 / (1024.0 * 1024.0),
                pct
            );
            if !dry_run && saved_bytes > 0 {
                println!("Originals backed up:  {:?}", backup_dir);
            }
        }

        Commands::Order {
            mods_dir,
            profile,
            apply,
        } => {
            if !apply {
                let report = scan_mods_dir(&mods_dir)?;
                let generated = LoadOrderProfile {
                    priority_order: report.load_order,
                    disabled_mods: vec![],
                };
                fs::write(&profile, serde_json::to_string_pretty(&generated)?)?;
                println!(
                    "Exported load-order profile to {:?}.\nEdit 'priority_order' or add duplicate mod IDs to 'disabled_mods', then run with --apply.",
                    profile
                );
            } else {
                let raw = fs::read_to_string(&profile)?;
                let loaded: LoadOrderProfile = serde_json::from_str(&raw)?;
                let bridge = apply_load_order_profile(&mods_dir, &loaded)?;
                println!("Applied load-order profile:");
                println!("  - Quarantined {} disabled mod(s) to _worldforge_disabled/", loaded.disabled_mods.len());
                println!("  - Generated dependency anchor mod at {:?}", bridge);
            }
        }

        Commands::Pack { game_data, out } => {
            let manifest = build_pack_manifest(&game_data)?;
            fs::write(&out, serde_json::to_string_pretty(&manifest)?)?;
            println!(
                "Packed {} mods and {} ModConfig files into {:?}",
                manifest.mods.len(),
                manifest.configs.len(),
                out
            );
        }

        Commands::Sync {
            game_data,
            manifest,
            apply_configs,
        } => {
            let raw = fs::read_to_string(&manifest)?;
            let parsed: WorldforgeManifest = serde_json::from_str(&raw)?;
            let (quarantined, missing, configs_written) =
                sync_client_with_manifest(&game_data, &parsed, apply_configs)?;

            println!("=== VS Worldforge — Client Sync Report ===");
            println!("Quarantined mismatched/extra mods: {}", quarantined.len());
            for q in quarantined {
                println!("  - {}", q);
            }
            println!("Missing required server mods:      {}", missing.len());
            for m in missing {
                println!("  - {}", m);
            }
            println!("Config files synchronized:         {}", configs_written);
        }
    }

    Ok(())
}