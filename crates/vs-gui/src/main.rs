#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use vs_core::{
    apply_load_order_profile, build_pack_manifest, create_backup_snapshot, delete_backup_snapshot,
    list_backup_snapshots, optimize_mods_dir, restore_backup_snapshot, scan_mods_dir,
    sync_client_with_manifest, BackupSnapshotInfo, LoadOrderProfile, OptimizeSummary, ScanReport,
    WorldforgeManifest,
};

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    LoadOrder,
    Optimizer,
    Backups,
    MultiplayerSync,
}

enum BgMessage {
    ScanComplete(Result<(ScanReport, Vec<BackupSnapshotInfo>), String>),
    OptimizeComplete(Result<(OptimizeSummary, Vec<BackupSnapshotInfo>), String>),
}

struct WorldforgeApp {
    game_data_dir: String,
    active_tab: Tab,
    report: Option<ScanReport>,
    ordered_mods: Vec<String>,
    disabled_mods: HashSet<String>,
    snapshots: Vec<BackupSnapshotInfo>,
    new_snapshot_label: String,
    last_optimize: Option<OptimizeSummary>,
    status_banner: String,
    is_busy: bool,
    rx: Option<Receiver<BgMessage>>,
}

impl Default for WorldforgeApp {
    fn default() -> Self {
        let default_dir = std::env::var("APPDATA")
            .map(|appdata| format!("{}\\VintagestoryData", appdata))
            .unwrap_or_else(|_| "C:\\Users\\Guard\\AppData\\Roaming\\VintagestoryData".to_string());

        let mut app = Self {
            game_data_dir: default_dir,
            active_tab: Tab::LoadOrder,
            report: None,
            ordered_mods: Vec::new(),
            disabled_mods: HashSet::new(),
            snapshots: Vec::new(),
            new_snapshot_label: "Manual Snapshot".to_string(),
            last_optimize: None,
            status_banner: "Ready. Scanning Vintage Story directory...".to_string(),
            is_busy: false,
            rx: None,
        };
        app.trigger_scan();
        app
    }
}

impl WorldforgeApp {
    fn mods_dir(&self) -> PathBuf {
        PathBuf::from(&self.game_data_dir).join("Mods")
    }

    fn refresh_snapshots(&mut self) {
        if let Ok(list) = list_backup_snapshots(&self.mods_dir()) {
            self.snapshots = list;
        }
    }

    fn trigger_scan(&mut self) {
        if self.is_busy {
            return;
        }
        let mods_dir = self.mods_dir();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.is_busy = true;
        self.status_banner = format!("Scanning {:?}...", mods_dir);

        thread::spawn(move || {
            let res = (|| -> anyhow::Result<(ScanReport, Vec<BackupSnapshotInfo>)> {
                let rep = scan_mods_dir(&mods_dir)?;
                let snaps = list_backup_snapshots(&mods_dir)?;
                Ok((rep, snaps))
            })()
            .map_err(|e| format!("{:#}", e));
            let _ = tx.send(BgMessage::ScanComplete(res));
        });
    }

    fn trigger_optimize(&mut self, dry_run: bool) {
        if self.is_busy {
            return;
        }
        let mods_dir = self.mods_dir();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.is_busy = true;
        self.status_banner = if dry_run {
            "Running lossless PNG dry-run across CPU cores...".to_string()
        } else {
            "Creating backup snapshot & optimizing PNG textures...".to_string()
        };

        thread::spawn(move || {
            let res = (|| -> anyhow::Result<(OptimizeSummary, Vec<BackupSnapshotInfo>)> {
                let summary = optimize_mods_dir(&mods_dir, dry_run)?;
                let snaps = list_backup_snapshots(&mods_dir)?;
                Ok((summary, snaps))
            })()
            .map_err(|e| format!("{:#}", e));
            let _ = tx.send(BgMessage::OptimizeComplete(res));
        });
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.rx {
            if let Ok(msg) = rx.try_recv() {
                self.is_busy = false;
                self.rx = None;
                match msg {
                    BgMessage::ScanComplete(Ok((rep, snaps))) => {
                        self.ordered_mods = rep.load_order.clone();
                        self.snapshots = snaps;
                        self.status_banner = format!(
                            "Loaded {} mods ({:.2} MB) — {} patch collision(s), {} duplicate warning(s).",
                            rep.mods.len(),
                            rep.total_mods_size_mb,
                            rep.patch_conflicts.len(),
                            rep.suspected_duplicates.len()
                        );
                        self.report = Some(rep);
                    }
                    BgMessage::ScanComplete(Err(err)) => {
                        self.status_banner = format!("Scan error: {}", err);
                    }
                    BgMessage::OptimizeComplete(Ok((summary, snaps))) => {
                        let saved = summary.bytes_before.saturating_sub(summary.bytes_after);
                        self.snapshots = snaps;
                        self.status_banner = format!(
                            "Optimization finished: crushed {} PNGs, saved {:.2} MB.",
                            summary.pngs_optimized,
                            saved as f64 / (1024.0 * 1024.0)
                        );
                        self.last_optimize = Some(summary);
                    }
                    BgMessage::OptimizeComplete(Err(err)) => {
                        self.status_banner = format!("Optimize error: {}", err);
                    }
                }
            } else {
                ctx.request_repaint();
            }
        }
    }
}

impl eframe::App for WorldforgeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_background(ctx);

        let mut visuals = egui::Visuals::dark();
        visuals.window_corner_radius = 8.0.into();
        ctx.set_visuals(visuals);

        // Top Bar
        egui::TopBottomPanel::top("top_bar").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading(
                    egui::RichText::new("⚒ VS Worldforge")
                        .strong()
                        .color(egui::Color32::from_rgb(235, 175, 75)),
                );
                ui.separator();

                ui.label("VintagestoryData:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.game_data_dir)
                        .desired_width(360.0)
                        .hint_text("Path to VintagestoryData"),
                );

                if ui.button("Browse...").clicked() {
                    if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                        self.game_data_dir = folder.display().to_string();
                        self.trigger_scan();
                    }
                }

                if ui
                    .add_enabled(!self.is_busy, egui::Button::new("🔄 Rescan"))
                    .clicked()
                {
                    self.trigger_scan();
                }
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.active_tab, Tab::LoadOrder, "📋 Load Order & Conflicts");
                ui.selectable_value(&mut self.active_tab, Tab::Optimizer, "⚡ Asset Optimizer");
                ui.selectable_value(
                    &mut self.active_tab,
                    Tab::Backups,
                    format!("💾 Backups ({}/3)", self.snapshots.len()),
                );
                ui.selectable_value(&mut self.active_tab, Tab::MultiplayerSync, "🌐 Multiplayer Sync");
            });
            ui.add_space(4.0);
        });

        // Bottom Status Bar
        egui::TopBottomPanel::bottom("status_bar").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if self.is_busy {
                    ui.spinner();
                }
                ui.label(&self.status_banner);
            });
            ui.add_space(4.0);
        });

        // Main Workspace Area
        egui::CentralPanel::default().show(ctx, |ui| match self.active_tab {
            Tab::LoadOrder => self.render_load_order_tab(ui),
            Tab::Optimizer => self.render_optimizer_tab(ui),
            Tab::Backups => self.render_backups_tab(ui),
            Tab::MultiplayerSync => self.render_sync_tab(ui),
        });
    }
}

impl WorldforgeApp {
    fn render_load_order_tab(&mut self, ui: &mut egui::Ui) {
        let Some(report) = self.report.clone() else {
            ui.centered_and_justified(|ui| {
                ui.label("No scan data loaded yet. Verify your VintagestoryData path and click Rescan.");
            });
            return;
        };

        if !report.suspected_duplicates.is_empty()
            || !report.missing_dependencies.is_empty()
            || !report.patch_conflicts.is_empty()
        {
            egui::Frame::group(ui.style())
                .fill(egui::Color32::from_rgb(55, 35, 30))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new("⚠ Diagnostics & Conflict Alerts")
                            .strong()
                            .color(egui::Color32::from_rgb(255, 190, 95)),
                    );
                    for (a, b) in &report.suspected_duplicates {
                        ui.label(format!(
                            "• Duplicate / Fork detected: '{}' and '{}' — disable the older one below.",
                            a, b
                        ));
                    }
                    for (modid, dep, ver) in &report.missing_dependencies {
                        ui.label(format!(
                            "• Missing dependency: '{}' requires '{}' ({})",
                            modid, dep, ver
                        ));
                    }
                    for conflict in &report.patch_conflicts {
                        let parties: Vec<String> = conflict
                            .mods_involved
                            .iter()
                            .map(|(m, op)| format!("{} [{}]", m, op))
                            .collect();
                        ui.label(format!(
                            "• Patch collision on {} ({}): {}",
                            conflict.target_file,
                            conflict.json_path,
                            parties.join(" vs ")
                        ));
                    }
                });
            ui.add_space(8.0);
        }

        let mut apply_clicked = false;
        ui.horizontal(|ui| {
            ui.heading(format!("Mod Load Priority ({} mods)", self.ordered_mods.len()));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        !self.is_busy,
                        egui::Button::new("✅ Apply Load Order & Quarantine Disabled"),
                    )
                    .clicked()
                {
                    apply_clicked = true;
                }
            });
        });

        if apply_clicked {
            let profile = LoadOrderProfile {
                priority_order: self.ordered_mods.clone(),
                disabled_mods: self.disabled_mods.iter().cloned().collect(),
            };
            match apply_load_order_profile(&self.mods_dir(), &profile) {
                Ok(bridge_path) => {
                    self.status_banner = format!(
                        "Applied! Generated {:?} and quarantined {} disabled mod(s).",
                        bridge_path.file_name().unwrap_or_default(),
                        profile.disabled_mods.len()
                    );
                    self.trigger_scan();
                }
                Err(e) => {
                    self.status_banner = format!("Failed to apply load order: {:#}", e);
                }
            }
        }
        ui.separator();

        let mut swap_indices: Option<(usize, usize)> = None;
        let len = self.ordered_mods.len();

        egui::ScrollArea::vertical().show(ui, |ui| {
            for idx in 0..len {
                let modid = &self.ordered_mods[idx];
                let mod_meta = report
                    .mods
                    .iter()
                    .find(|m| m.info.modid.eq_ignore_ascii_case(modid));

                let mut is_enabled = !self.disabled_mods.contains(modid);

                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!("{:>2}.", idx + 1))
                                .monospace()
                                .weak(),
                        );

                        if ui.checkbox(&mut is_enabled, "").changed() {
                            if is_enabled {
                                self.disabled_mods.remove(modid);
                            } else {
                                self.disabled_mods.insert(modid.clone());
                            }
                        }

                        let title_text = if is_enabled {
                            egui::RichText::new(modid).strong()
                        } else {
                            egui::RichText::new(format!("{} (QUARANTINE)", modid))
                                .strikethrough()
                                .color(egui::Color32::from_rgb(220, 100, 100))
                        };
                        ui.label(title_text);

                        if let Some(m) = mod_meta {
                            ui.label(egui::RichText::new(format!("v{}", m.info.version)).weak());
                            if m.has_code_dll {
                                ui.label(
                                    egui::RichText::new("[C# DLL]")
                                        .small()
                                        .color(egui::Color32::from_rgb(130, 190, 255)),
                                );
                            }
                            if !m.patches.is_empty() {
                                ui.label(
                                    egui::RichText::new(format!("[{} patches]", m.patches.len()))
                                        .small()
                                        .color(egui::Color32::from_rgb(150, 230, 160)),
                                );
                            }
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add_enabled(idx + 1 < len, egui::Button::new("⬇")).clicked() {
                                swap_indices = Some((idx, idx + 1));
                            }
                            if ui.add_enabled(idx > 0, egui::Button::new("⬆")).clicked() {
                                swap_indices = Some((idx, idx - 1));
                            }
                        });
                    });
                });
            }
        });

        if let Some((a, b)) = swap_indices {
            self.ordered_mods.swap(a, b);
        }
    }

    fn render_optimizer_tab(&mut self, ui: &mut egui::Ui) {
        ui.heading("Lossless Texture & Archive Optimizer");
        ui.label("Automatically creates a backup snapshot, recompresses bloated mod PNGs in parallel using oxipng, and strips OS junk files.");
        ui.add_space(10.0);

        ui.horizontal(|ui| {
            if ui
                .add_enabled(!self.is_busy, egui::Button::new("🔍 Run Dry-Run Preview"))
                .clicked()
            {
                self.trigger_optimize(true);
            }
            if ui
                .add_enabled(
                    !self.is_busy,
                    egui::Button::new("⚡ Snapshot & Optimize All Mods"),
                )
                .clicked()
            {
                self.trigger_optimize(false);
            }
        });

        if let Some(summary) = &self.last_optimize {
            ui.add_space(10.0);
            let saved = summary.bytes_before.saturating_sub(summary.bytes_after);
            let pct = if summary.bytes_before > 0 {
                (saved as f64 / summary.bytes_before as f64) * 100.0
            } else {
                0.0
            };

            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label(egui::RichText::new("Optimization Results").strong());
                ui.label(format!("Archives processed: {}", summary.archives_processed));
                ui.label(format!("PNGs crushed: {}", summary.pngs_optimized));
                ui.label(format!("Junk files stripped: {}", summary.junk_files_stripped));
                ui.label(format!(
                    "Size: {:.2} MB → {:.2} MB (Saved {:.2} MB / {:.1}%)",
                    summary.bytes_before as f64 / (1024.0 * 1024.0),
                    summary.bytes_after as f64 / (1024.0 * 1024.0),
                    saved as f64 / (1024.0 * 1024.0),
                    pct
                ));
            });
        }

        ui.add_space(12.0);
        ui.separator();
        ui.heading("Top Texture-Heavy Mods");

        if let Some(report) = &self.report {
            let mut by_png = report.mods.clone();
            by_png.sort_by(|a, b| b.total_png_bytes.cmp(&a.total_png_bytes));

            egui::ScrollArea::vertical().show(ui, |ui| {
                for m in by_png.iter().take(10) {
                    let mb = m.total_png_bytes as f64 / (1024.0 * 1024.0);
                    ui.horizontal(|ui| {
                        ui.label(format!("{:<26}", m.info.modid));
                        ui.label(format!("{:>3} PNGs", m.png_count));
                        ui.label(format!("{:>6.2} MB", mb));
                    });
                }
            });
        }
    }

    fn render_backups_tab(&mut self, ui: &mut egui::Ui) {
        ui.heading("Rolling Backup Snapshots");
        ui.label("Automatically retains the latest snapshot plus the 2 previous snapshots inside _worldforge_backups/.");
        ui.add_space(10.0);

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label("Snapshot Label:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_snapshot_label)
                        .desired_width(240.0)
                        .hint_text("e.g. Before adding Combat Overhaul"),
                );

                if ui
                    .add_enabled(!self.is_busy, egui::Button::new("➕ Create Snapshot Now"))
                    .clicked()
                {
                    let label = if self.new_snapshot_label.trim().is_empty() {
                        "Manual Snapshot"
                    } else {
                        self.new_snapshot_label.trim()
                    };
                    match create_backup_snapshot(&self.mods_dir(), label) {
                        Ok(snap) => {
                            self.status_banner = format!(
                                "Created snapshot '{}' ({} mods, {:.2} MB).",
                                snap.id,
                                snap.mod_count,
                                snap.total_bytes as f64 / (1024.0 * 1024.0)
                            );
                            self.refresh_snapshots();
                        }
                        Err(e) => {
                            self.status_banner = format!("Snapshot failed: {:#}", e);
                        }
                    }
                }
            });
        });

        ui.add_space(10.0);
        ui.separator();

        if self.snapshots.is_empty() {
            ui.add_space(20.0);
            ui.label("No backup snapshots exist yet. Click 'Create Snapshot Now' or run the Optimizer to create your first snapshot.");
            return;
        }

        let mut action_restore: Option<BackupSnapshotInfo> = None;
        let mut action_delete: Option<BackupSnapshotInfo> = None;

        egui::ScrollArea::vertical().show(ui, |ui| {
            for (idx, snap) in self.snapshots.iter().enumerate() {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (badge_text, badge_color) = match idx {
                            0 => ("LATEST", egui::Color32::from_rgb(110, 220, 140)),
                            1 => ("PREVIOUS #1", egui::Color32::from_rgb(130, 190, 255)),
                            2 => ("PREVIOUS #2", egui::Color32::from_rgb(200, 180, 120)),
                            _ => ("ARCHIVE", egui::Color32::GRAY),
                        };

                        ui.label(
                            egui::RichText::new(format!("[{}]", badge_text))
                                .strong()
                                .color(badge_color),
                        );
                        ui.label(egui::RichText::new(&snap.label).strong());
                        ui.label(egui::RichText::new(format!("({})", snap.created_at)).weak());

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_enabled(!self.is_busy, egui::Button::new("🗑 Delete"))
                                .clicked()
                            {
                                action_delete = Some(snap.clone());
                            }
                            if ui
                                .add_enabled(!self.is_busy, egui::Button::new("⏪ Restore Mods"))
                                .clicked()
                            {
                                action_restore = Some(snap.clone());
                            }
                            ui.label(format!(
                                "{} mods • {:.2} MB",
                                snap.mod_count,
                                snap.total_bytes as f64 / (1024.0 * 1024.0)
                            ));
                        });
                    });
                });
            }
        });

        if let Some(snap) = action_restore {
            match restore_backup_snapshot(&self.mods_dir(), &snap.path) {
                Ok(count) => {
                    self.status_banner = format!(
                        "Restored {} mods from snapshot '{}' ({}).",
                        count, snap.label, snap.created_at
                    );
                    self.trigger_scan();
                }
                Err(e) => {
                    self.status_banner = format!("Restore failed: {:#}", e);
                }
            }
        }

        if let Some(snap) = action_delete {
            match delete_backup_snapshot(&snap.path) {
                Ok(()) => {
                    self.status_banner = format!("Deleted snapshot '{}'.", snap.id);
                    self.refresh_snapshots();
                }
                Err(e) => {
                    self.status_banner = format!("Delete failed: {:#}", e);
                }
            }
        }
    }

    fn render_sync_tab(&mut self, ui: &mut egui::Ui) {
        ui.heading("1-Click Multiplayer Modpack & Config Sync");
        ui.label("Keep your private server and your friends' clients 100% identical in mod versions, hashes, and ModConfig settings.");
        ui.add_space(12.0);

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(egui::RichText::new("1. Host / Server: Export Manifest").strong());
            ui.label("Snapshots your active Mods (with SHA-256 hashes) and all ModConfig files into a single shareable JSON file.");
            if ui.button("📦 Export Server Manifest...").clicked() {
                if let Some(save_path) = rfd::FileDialog::new()
                    .set_file_name("worldforge-manifest.json")
                    .save_file()
                {
                    match build_pack_manifest(&PathBuf::from(&self.game_data_dir)) {
                        Ok(manifest) => match serde_json::to_string_pretty(&manifest) {
                            Ok(json) => {
                                if fs::write(&save_path, json).is_ok() {
                                    self.status_banner = format!(
                                        "Exported {} mods & {} configs to {:?}",
                                        manifest.mods.len(),
                                        manifest.configs.len(),
                                        save_path
                                    );
                                }
                            }
                            Err(e) => self.status_banner = format!("JSON error: {}", e),
                        },
                        Err(e) => self.status_banner = format!("Pack error: {:#}", e),
                    }
                }
            }
        });

        ui.add_space(12.0);

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(egui::RichText::new("2. Client / Friends: Sync to Server Manifest").strong());
            ui.label("Automatically takes a backup snapshot first, quarantines mismatched/extra mods, lists missing archives, and applies the host's ModConfig folder.");
            if ui.button("📥 Load Manifest & Sync Client...").clicked() {
                if let Some(manifest_path) = rfd::FileDialog::new()
                    .add_filter("Worldforge Manifest", &["json"])
                    .pick_file()
                {
                    match fs::read_to_string(&manifest_path)
                        .and_then(|raw| serde_json::from_str::<WorldforgeManifest>(&raw).map_err(Into::into))
                    {
                        Ok(manifest) => {
                            let _ = create_backup_snapshot(&self.mods_dir(), "Pre-Multiplayer Sync");
                            match sync_client_with_manifest(
                                &PathBuf::from(&self.game_data_dir),
                                &manifest,
                                true,
                            ) {
                                Ok((quarantined, missing, configs)) => {
                                    self.status_banner = format!(
                                        "Sync done! Quarantined {} extra mod(s), {} missing mod(s), {} configs updated.",
                                        quarantined.len(),
                                        missing.len(),
                                        configs
                                    );
                                    self.trigger_scan();
                                }
                                Err(e) => self.status_banner = format!("Sync failed: {:#}", e),
                            }
                        }
                        Err(e) => self.status_banner = format!("Invalid manifest file: {}", e),
                    }
                }
            }
        });
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([940.0, 660.0])
            .with_min_inner_size([760.0, 500.0]),
        ..Default::default()
    };

    eframe::run_native(
        "VS Worldforge",
        options,
        Box::new(|_cc| Ok(Box::new(WorldforgeApp::default()))),
    )
}