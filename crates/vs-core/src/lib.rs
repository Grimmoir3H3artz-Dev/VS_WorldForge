use anyhow::{Context, Result};
use chrono::Local;
use oxipng::Options;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const MAX_SNAPSHOTS: usize = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModInfo {
    pub modid: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default, rename = "type")]
    pub mod_type: String,
    #[serde(default)]
    pub side: String,
    #[serde(default)]
    pub dependencies: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonPatchEntry {
    pub op: String,
    pub path: String,
    pub file: String,
    #[serde(default)]
    pub side: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScannedMod {
    pub info: ModInfo,
    pub source_path: PathBuf,
    pub is_zip: bool,
    pub file_size_bytes: u64,
    pub sha256: String,
    pub patches: Vec<JsonPatchEntry>,
    pub png_count: usize,
    pub total_png_bytes: u64,
    pub has_code_dll: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatchConflict {
    pub target_file: String,
    pub json_path: String,
    pub mods_involved: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanReport {
    pub mods: Vec<ScannedMod>,
    pub load_order: Vec<String>,
    pub dependency_cycles: bool,
    pub missing_dependencies: Vec<(String, String, String)>,
    pub suspected_duplicates: Vec<(String, String)>,
    pub patch_conflicts: Vec<PatchConflict>,
    pub total_mods_size_mb: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptimizeSummary {
    pub archives_processed: usize,
    pub pngs_optimized: usize,
    pub junk_files_stripped: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupSnapshotInfo {
    pub id: String,
    pub created_at: String,
    pub label: String,
    pub mod_count: usize,
    pub total_bytes: u64,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadOrderProfile {
    /// Mods in desired load priority (earlier entries load before later entries)
    pub priority_order: Vec<String>,
    /// Mod IDs to quarantine/disable (moves to _worldforge_disabled)
    pub disabled_mods: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackManifestEntry {
    pub modid: String,
    pub version: String,
    pub filename: String,
    pub sha256: String,
    pub side: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorldforgeManifest {
    pub generated_by: String,
    pub mods: Vec<PackManifestEntry>,
    /// Relative path inside ModConfig -> file contents
    pub configs: HashMap<String, String>,
}

fn is_internal_worldforge_artifact(name: &str) -> bool {
    matches!(
        name.to_lowercase().as_str(),
        "_worldforge_backups"
            | "_worldforge_disabled"
            | "_worldforge_quarantine"
            | "_worldforge_loadorder.zip"
    )
}

fn normalize_json_keys(val: Value) -> Value {
    match val {
        Value::Object(map) => {
            let normalized = map
                .into_iter()
                .map(|(k, v)| (k.to_lowercase(), normalize_json_keys(v)))
                .collect();
            Value::Object(normalized)
        }
        Value::Array(arr) => Value::Array(arr.into_iter().map(normalize_json_keys).collect()),
        other => other,
    }
}

fn parse_vs_json<T: for<'de> Deserialize<'de>>(raw: &str) -> Result<T> {
    let clean = raw.trim_start_matches('\u{feff}');
    let val: Value = json5::from_str(clean)?;
    let normalized = normalize_json_keys(val);
    Ok(serde_json::from_value(normalized)?)
}

/// Deterministic Kahn's Topological Sort matching Vintage Story's ModLoader:
/// dependencies always load before dependents, and ties break alphabetically by modid.
fn compute_deterministic_load_order(mods: &[ScannedMod]) -> (Vec<String>, bool) {
    let mut in_degree: HashMap<String, usize> = HashMap::new();
    let mut dependents: HashMap<String, Vec<String>> = HashMap::new();

    for m in mods {
        let id = m.info.modid.to_lowercase();
        in_degree.entry(id.clone()).or_insert(0);
        dependents.entry(id).or_default();
    }

    for m in mods {
        let mod_id = m.info.modid.to_lowercase();
        for dep_id in m.info.dependencies.keys() {
            let dep_lower = dep_id.to_lowercase();
            if in_degree.contains_key(&dep_lower) && dep_lower != mod_id {
                dependents.entry(dep_lower).or_default().push(mod_id.clone());
                *in_degree.entry(mod_id.clone()).or_insert(0) += 1;
            }
        }
    }

    let mut ready = BinaryHeap::new();
    for (id, &deg) in &in_degree {
        if deg == 0 {
            ready.push(Reverse(id.clone()));
        }
    }

    let mut order = Vec::with_capacity(mods.len());
    while let Some(Reverse(curr)) = ready.pop() {
        order.push(curr.clone());
        if let Some(deps) = dependents.get(&curr) {
            for next in deps {
                if let Some(deg) = in_degree.get_mut(next) {
                    *deg -= 1;
                    if *deg == 0 {
                        ready.push(Reverse(next.clone()));
                    }
                }
            }
        }
    }

    let has_cycle = order.len() < mods.len();
    if has_cycle {
        for m in mods {
            let id = m.info.modid.to_lowercase();
            if !order.contains(&id) {
                order.push(id);
            }
        }
    }

    (order, has_cycle)
}

pub fn scan_mods_dir(mods_dir: &Path) -> Result<ScanReport> {
    let entries: Vec<PathBuf> = fs::read_dir(mods_dir)
        .with_context(|| format!("Failed to read mods directory: {:?}", mods_dir))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if is_internal_worldforge_artifact(name) {
                return false;
            }
            p.is_dir()
                || p.extension()
                    .map(|ext| ext.eq_ignore_ascii_case("zip"))
                    .unwrap_or(false)
        })
        .collect();

    let mods: Vec<ScannedMod> = entries
        .par_iter()
        .filter_map(|path| match inspect_mod(path) {
            Ok(m) => Some(m),
            Err(err) => {
                eprintln!("[WARN] Skipping {:?}: {:#}", path, err);
                None
            }
        })
        .collect();

    let vanilla_ids: HashSet<String> = ["game", "creative", "survival"]
        .into_iter()
        .map(String::from)
        .collect();

    let installed_ids: HashSet<String> = mods
        .iter()
        .map(|m| m.info.modid.to_lowercase())
        .chain(vanilla_ids.iter().cloned())
        .collect();

    let mut missing_dependencies = Vec::new();
    for m in &mods {
        for (dep_id, req_ver) in &m.info.dependencies {
            if !installed_ids.contains(&dep_id.to_lowercase()) {
                missing_dependencies.push((
                    m.info.modid.clone(),
                    dep_id.clone(),
                    req_ver.clone(),
                ));
            }
        }
    }

    let mut suspected_duplicates = Vec::new();
    for i in 0..mods.len() {
        for j in (i + 1)..mods.len() {
            let a = mods[i].info.modid.to_lowercase();
            let b = mods[j].info.modid.to_lowercase();
            if a == b
                || (a.len() >= 5 && b.starts_with(&a))
                || (b.len() >= 5 && a.starts_with(&b))
            {
                suspected_duplicates.push((mods[i].info.modid.clone(), mods[j].info.modid.clone()));
            }
        }
    }

    let (mut load_order, dependency_cycles) = compute_deterministic_load_order(&mods);

    // If a persistent profile exists in VintagestoryData/, merge its saved priority order
    if let Some(game_data_dir) = mods_dir.parent() {
        if let Some(saved_profile) = load_persistent_profile(game_data_dir) {
            let mut merged = Vec::with_capacity(load_order.len());
            for id in &saved_profile.priority_order {
                let lower = id.to_lowercase();
                if load_order.contains(&lower) && !merged.contains(&lower) {
                    merged.push(lower);
                }
            }
            for id in load_order {
                if !merged.contains(&id) {
                    merged.push(id);
                }
            }
            load_order = merged;
        }
    }

    let mut patch_map: HashMap<(String, String), Vec<(String, String)>> = HashMap::new();
    for m in &mods {
        for patch in &m.patches {
            let key = (patch.file.to_lowercase(), patch.path.to_lowercase());
            patch_map
                .entry(key)
                .or_default()
                .push((m.info.modid.clone(), patch.op.clone()));
        }
    }

    let mut patch_conflicts: Vec<PatchConflict> = patch_map
        .into_iter()
        .filter(|(_, hitters)| {
            let unique_mods: HashSet<_> = hitters.iter().map(|(id, _)| id).collect();
            unique_mods.len() > 1
        })
        .map(|((target_file, json_path), mods_involved)| PatchConflict {
            target_file,
            json_path,
            mods_involved,
        })
        .collect();

    patch_conflicts.sort_by(|a, b| a.target_file.cmp(&b.target_file));

    let total_bytes: u64 = mods.iter().map(|m| m.file_size_bytes).sum();

    Ok(ScanReport {
        mods,
        load_order,
        dependency_cycles,
        missing_dependencies,
        suspected_duplicates,
        patch_conflicts,
        total_mods_size_mb: total_bytes as f64 / (1024.0 * 1024.0),
    })
}

pub fn save_persistent_profile(game_data_dir: &Path, profile: &LoadOrderProfile) -> Result<()> {
    let profile_path = game_data_dir.join("worldforge-profile.json");
    fs::write(profile_path, serde_json::to_string_pretty(profile)?)?;
    Ok(())
}

pub fn load_persistent_profile(game_data_dir: &Path) -> Option<LoadOrderProfile> {
    let profile_path = game_data_dir.join("worldforge-profile.json");
    fs::read_to_string(profile_path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
}

/// Applies a LoadOrderProfile: saves it to VintagestoryData/worldforge-profile.json,
/// quarantines disabled mods, and generates `_worldforge_loadorder.zip` for active mods.
pub fn apply_load_order_profile(mods_dir: &Path, profile: &LoadOrderProfile) -> Result<PathBuf> {
    if let Some(game_data_dir) = mods_dir.parent() {
        let _ = save_persistent_profile(game_data_dir, profile);
    }

    let report = scan_mods_dir(mods_dir)?;
    let installed_set: HashSet<String> = report
        .mods
        .iter()
        .map(|m| m.info.modid.to_lowercase())
        .collect();

    let disabled_set: HashSet<String> = profile
        .disabled_mods
        .iter()
        .map(|s| s.to_lowercase())
        .collect();

    if !disabled_set.is_empty() {
        let disabled_dir = mods_dir.join("_worldforge_disabled");
        fs::create_dir_all(&disabled_dir)?;
        for m in &report.mods {
            if disabled_set.contains(&m.info.modid.to_lowercase()) {
                if let Some(fname) = m.source_path.file_name() {
                    let dest = disabled_dir.join(fname);
                    fs::rename(&m.source_path, &dest)?;
                }
            }
        }
    }

    // Build dependency map for the synthetic bridge mod using only currently installed, non-disabled mods
    let mut deps = serde_json::Map::new();
    deps.insert("game".to_string(), Value::String("*".to_string()));
    for modid in &profile.priority_order {
        let lower = modid.to_lowercase();
        if installed_set.contains(&lower) && !disabled_set.contains(&lower) {
            deps.insert(lower, Value::String("*".to_string()));
        }
    }

    let bridge_modinfo = serde_json::json!({
        "type": "content",
        "modid": "worldforgeloadorder",
        "name": "VS Worldforge Load Order Bridge",
        "authors": ["VS Worldforge"],
        "description": "Auto-generated dependency anchor ensuring deterministic mod load order.",
        "version": "1.0.0",
        "dependencies": deps
    });

    let bridge_path = mods_dir.join("_worldforge_loadorder.zip");
    let file = File::create(&bridge_path)?;
    let mut writer = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    writer.start_file("modinfo.json", options)?;
    writer.write_all(serde_json::to_string_pretty(&bridge_modinfo)?.as_bytes())?;
    writer.finish()?;

    Ok(bridge_path)
}

/// Builds a deterministic multiplayer manifest from a server/host VintagestoryData directory.
pub fn build_pack_manifest(game_data_dir: &Path) -> Result<WorldforgeManifest> {
    let mods_dir = game_data_dir.join("Mods");
    let config_dir = game_data_dir.join("ModConfig");
    let report = scan_mods_dir(&mods_dir)?;

    let mut mods: Vec<PackManifestEntry> = report
        .mods
        .into_iter()
        .filter(|m| m.is_zip)
        .map(|m| PackManifestEntry {
            modid: m.info.modid,
            version: m.info.version,
            filename: m
                .source_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string(),
            sha256: m.sha256,
            side: if m.info.side.is_empty() {
                "Universal".to_string()
            } else {
                m.info.side
            },
        })
        .collect();

    mods.sort_by(|a, b| a.modid.to_lowercase().cmp(&b.modid.to_lowercase()));

    let mut configs = HashMap::new();
    if config_dir.exists() {
        for entry in WalkDir::new(&config_dir).into_iter().filter_map(|e| e.ok()) {
            if entry.file_type().is_file() {
                if let Ok(rel) = entry.path().strip_prefix(&config_dir) {
                    if let Ok(content) = fs::read_to_string(entry.path()) {
                        let rel_str = rel.to_string_lossy().replace('\\', "/");
                        configs.insert(rel_str, content);
                    }
                }
            }
        }
    }

    Ok(WorldforgeManifest {
        generated_by: "VS Worldforge 0.1.0".to_string(),
        mods,
        configs,
    })
}

/// Syncs a client's Mods and ModConfig folders against a server manifest.
pub fn sync_client_with_manifest(
    game_data_dir: &Path,
    manifest: &WorldforgeManifest,
    apply_configs: bool,
) -> Result<(Vec<String>, Vec<String>, usize)> {
    let mods_dir = game_data_dir.join("Mods");
    let config_dir = game_data_dir.join("ModConfig");
    let quarantine_dir = mods_dir.join("_worldforge_quarantine");

    let current_report = scan_mods_dir(&mods_dir)?;
    let expected_hashes: HashSet<String> = manifest.mods.iter().map(|m| m.sha256.clone()).collect();
    let expected_ids: HashSet<String> = manifest
        .mods
        .iter()
        .map(|m| m.modid.to_lowercase())
        .collect();

    let mut quarantined = Vec::new();
    for m in &current_report.mods {
        let id_lower = m.info.modid.to_lowercase();
        if !expected_ids.contains(&id_lower) || (m.is_zip && !expected_hashes.contains(&m.sha256)) {
            fs::create_dir_all(&quarantine_dir)?;
            if let Some(fname) = m.source_path.file_name() {
                fs::rename(&m.source_path, quarantine_dir.join(fname))?;
                quarantined.push(format!("{} ({})", m.info.modid, fname.to_string_lossy()));
            }
        }
    }

    let post_report = scan_mods_dir(&mods_dir)?;
    let present_hashes: HashSet<String> = post_report.mods.iter().map(|m| m.sha256.clone()).collect();
    let mut missing = Vec::new();
    for req in &manifest.mods {
        if !present_hashes.contains(&req.sha256) {
            missing.push(format!("{} v{} ({})", req.modid, req.version, req.filename));
        }
    }

    let mut configs_written = 0;
    if apply_configs {
        fs::create_dir_all(&config_dir)?;
        for (rel_path, content) in &manifest.configs {
            let dest = config_dir.join(rel_path);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&dest, content)?;
            configs_written += 1;
        }
    }

    Ok((quarantined, missing, configs_written))
}

/// Creates a full timestamped snapshot of active .zip mods inside `_worldforge_backups/`
/// and automatically prunes snapshots older than the 3 most recent (latest + 2 previous).
pub fn create_backup_snapshot(mods_dir: &Path, label: &str) -> Result<BackupSnapshotInfo> {
    let backups_root = mods_dir.join("_worldforge_backups");
    fs::create_dir_all(&backups_root)?;

    let now = Local::now();
    let id = format!("snapshot_{}", now.format("%Y-%m-%d_%H-%M-%S"));
    let snap_dir = backups_root.join(&id);
    fs::create_dir_all(&snap_dir)?;

    let zip_paths: Vec<PathBuf> = fs::read_dir(mods_dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            !is_internal_worldforge_artifact(name)
                && p.is_file()
                && p.extension()
                    .map(|ext| ext.eq_ignore_ascii_case("zip"))
                    .unwrap_or(false)
        })
        .collect();

    let mut mod_count = 0;
    let mut total_bytes = 0;

    for src in &zip_paths {
        if let Some(fname) = src.file_name() {
            let dest = snap_dir.join(fname);
            fs::copy(src, &dest)?;
            mod_count += 1;
            total_bytes += fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
        }
    }

    let info = BackupSnapshotInfo {
        id: id.clone(),
        created_at: now.format("%Y-%m-%d %H:%M:%S").to_string(),
        label: label.to_string(),
        mod_count,
        total_bytes,
        path: snap_dir.clone(),
    };

    fs::write(
        snap_dir.join("snapshot.json"),
        serde_json::to_string_pretty(&info)?,
    )?;

    prune_old_snapshots(&backups_root, MAX_SNAPSHOTS)?;
    Ok(info)
}

/// Lists all available backup snapshots sorted newest-first.
pub fn list_backup_snapshots(mods_dir: &Path) -> Result<Vec<BackupSnapshotInfo>> {
    let backups_root = mods_dir.join("_worldforge_backups");
    if !backups_root.exists() {
        return Ok(Vec::new());
    }

    let mut snapshots = Vec::new();
    for entry in fs::read_dir(&backups_root)?.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let meta_path = path.join("snapshot.json");
        if meta_path.exists() {
            if let Ok(raw) = fs::read_to_string(&meta_path) {
                if let Ok(mut info) = serde_json::from_str::<BackupSnapshotInfo>(&raw) {
                    info.path = path;
                    snapshots.push(info);
                    continue;
                }
            }
        }

        let id = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let mut mod_count = 0;
        let mut total_bytes = 0;
        for f in fs::read_dir(&path)?.filter_map(|e| e.ok()) {
            if f.path()
                .extension()
                .map(|ext| ext.eq_ignore_ascii_case("zip"))
                .unwrap_or(false)
            {
                mod_count += 1;
                total_bytes += f.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        snapshots.push(BackupSnapshotInfo {
            created_at: id.trim_start_matches("snapshot_").to_string(),
            id,
            label: "Snapshot".to_string(),
            mod_count,
            total_bytes,
            path,
        });
    }

    snapshots.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(snapshots)
}

/// Deletes a specific backup snapshot folder.
pub fn delete_backup_snapshot(snapshot_path: &Path) -> Result<()> {
    if snapshot_path.exists() && snapshot_path.is_dir() {
        fs::remove_dir_all(snapshot_path)?;
    }
    Ok(())
}

/// Restores all mods from a snapshot back into `mods_dir` and self-heals the load-order bridge.
pub fn restore_backup_snapshot(mods_dir: &Path, snapshot_path: &Path) -> Result<usize> {
    if !snapshot_path.exists() {
        anyhow::bail!("Snapshot directory no longer exists: {:?}", snapshot_path);
    }

    for entry in fs::read_dir(mods_dir)?.filter_map(|e| e.ok()) {
        let p = entry.path();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !is_internal_worldforge_artifact(name)
            && p.is_file()
            && p.extension()
                .map(|ext| ext.eq_ignore_ascii_case("zip"))
                .unwrap_or(false)
        {
            fs::remove_file(&p)?;
        }
    }

    let mut restored_count = 0;
    for entry in fs::read_dir(snapshot_path)?.filter_map(|e| e.ok()) {
        let p = entry.path();
        if p.is_file()
            && p.extension()
                .map(|ext| ext.eq_ignore_ascii_case("zip"))
                .unwrap_or(false)
        {
            if let Some(fname) = p.file_name() {
                fs::copy(&p, mods_dir.join(fname))?;
                restored_count += 1;
            }
        }
    }

    if let Some(game_data_dir) = mods_dir.parent() {
        if let Some(saved_profile) = load_persistent_profile(game_data_dir) {
            let _ = apply_load_order_profile(mods_dir, &saved_profile);
        }
    }

    Ok(restored_count)
}

fn prune_old_snapshots(backups_root: &Path, keep_count: usize) -> Result<()> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(backups_root)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();

    dirs.sort_by(|a, b| b.file_name().cmp(&a.file_name()));

    for old_dir in dirs.into_iter().skip(keep_count) {
        let _ = fs::remove_dir_all(old_dir);
    }
    Ok(())
}

pub fn optimize_mods_dir(mods_dir: &Path, dry_run: bool) -> Result<OptimizeSummary> {
    if !dry_run {
        create_backup_snapshot(mods_dir, "Pre-Optimization Auto-Backup")?;
    }

    let zip_paths: Vec<PathBuf> = fs::read_dir(mods_dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            !is_internal_worldforge_artifact(name)
                && p.is_file()
                && p.extension()
                    .map(|ext| ext.eq_ignore_ascii_case("zip"))
                    .unwrap_or(false)
        })
        .collect();

    let results: Vec<Result<(usize, usize, u64, u64)>> = zip_paths
        .par_iter()
        .map(|zip_path| optimize_single_zip(zip_path, dry_run))
        .collect();

    let mut summary = OptimizeSummary {
        archives_processed: 0,
        pngs_optimized: 0,
        junk_files_stripped: 0,
        bytes_before: 0,
        bytes_after: 0,
    };

    for res in results {
        let (pngs, junk, before, after) = res?;
        summary.archives_processed += 1;
        summary.pngs_optimized += pngs;
        summary.junk_files_stripped += junk;
        summary.bytes_before += before;
        summary.bytes_after += after;
    }

    Ok(summary)
}

fn is_junk_entry(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".ds_store")
        || lower.ends_with("thumbs.db")
        || lower.ends_with(".psd")
        || lower.contains("__macosx/")
        || lower.contains("/.git/")
}

fn optimize_single_zip(zip_path: &Path, dry_run: bool) -> Result<(usize, usize, u64, u64)> {
    let bytes_before = fs::metadata(zip_path)?.len();
    let file = File::open(zip_path)?;
    let mut archive = ZipArchive::new(BufReader::new(file))?;

    let mut out_buf = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(&mut out_buf);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    let mut pngs_optimized = 0;
    let mut junk_stripped = 0;
    let oxipng_opts = Options::from_preset(2);

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name().to_string();

        if entry.is_dir() {
            writer.add_directory(&name, options)?;
            continue;
        }

        if is_junk_entry(&name) {
            junk_stripped += 1;
            continue;
        }

        let mut data = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut data)?;

        if name.to_lowercase().ends_with(".png") && data.len() > 4096 {
            if let Ok(optimized) = oxipng::optimize_from_memory(&data, &oxipng_opts) {
                if optimized.len() < data.len() {
                    data = optimized;
                    pngs_optimized += 1;
                }
            }
        }

        writer.start_file(&name, options)?;
        writer.write_all(&data)?;
    }

    writer.finish()?;
    let final_bytes = out_buf.into_inner();
    let bytes_after = final_bytes.len() as u64;

    if !dry_run && bytes_after < bytes_before {
        fs::write(zip_path, &final_bytes)?;
    }

    Ok((
        pngs_optimized,
        junk_stripped,
        bytes_before,
        bytes_after.min(bytes_before),
    ))
}

fn inspect_mod(path: &Path) -> Result<ScannedMod> {
    if path.is_dir() {
        inspect_unpacked_mod(path)
    } else {
        inspect_zip_mod(path)
    }
}

fn inspect_zip_mod(path: &Path) -> Result<ScannedMod> {
    let metadata = fs::metadata(path)?;
    let file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut reader = BufReader::new(file);
    let mut buf = [0u8; 65536];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let sha256 = format!("{:x}", hasher.finalize());

    let file = File::open(path)?;
    let mut archive = ZipArchive::new(BufReader::new(file))?;

    let mut mod_info: Option<ModInfo> = None;
    let mut patches = Vec::new();
    let mut png_count = 0;
    let mut total_png_bytes = 0;
    let mut has_code_dll = false;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().to_string();
        let lower = name.to_lowercase();

        if lower == "modinfo.json" || lower.ends_with("/modinfo.json") {
            let mut content = String::new();
            entry.read_to_string(&mut content)?;
            mod_info = Some(
                parse_vs_json(&content)
                    .with_context(|| format!("Invalid modinfo.json inside {:?}", path))?,
            );
        } else if lower.contains("/patches/") && lower.ends_with(".json") {
            let mut content = String::new();
            if entry.read_to_string(&mut content).is_ok() {
                if let Ok(mut file_patches) = parse_vs_json::<Vec<JsonPatchEntry>>(&content) {
                    patches.append(&mut file_patches);
                }
            }
        } else if lower.ends_with(".png") {
            png_count += 1;
            total_png_bytes += entry.size();
        } else if lower.ends_with(".dll") {
            has_code_dll = true;
        }
    }

    let info = mod_info.with_context(|| format!("No modinfo.json found in {:?}", path))?;

    Ok(ScannedMod {
        info,
        source_path: path.to_path_buf(),
        is_zip: true,
        file_size_bytes: metadata.len(),
        sha256,
        patches,
        png_count,
        total_png_bytes,
        has_code_dll,
    })
}

fn inspect_unpacked_mod(dir: &Path) -> Result<ScannedMod> {
    let modinfo_path = dir.join("modinfo.json");
    let content = fs::read_to_string(&modinfo_path)
        .with_context(|| format!("Missing modinfo.json in {:?}", dir))?;
    let info: ModInfo = parse_vs_json(&content)?;

    let mut patches = Vec::new();
    let mut png_count = 0;
    let mut total_png_bytes = 0;
    let mut file_size_bytes = 0;
    let mut has_code_dll = false;

    for entry in WalkDir::new(dir).into_iter().filter_map(|e| e.ok()) {
        if !entry.file_type().is_file() {
            continue;
        }
        let p = entry.path();
        let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
        file_size_bytes += len;
        let lower = p.to_string_lossy().to_lowercase();

        if lower.contains("patches") && lower.ends_with(".json") {
            if let Ok(c) = fs::read_to_string(p) {
                if let Ok(mut fp) = parse_vs_json::<Vec<JsonPatchEntry>>(&c) {
                    patches.append(&mut fp);
                }
            }
        } else if lower.ends_with(".png") {
            png_count += 1;
            total_png_bytes += len;
        } else if lower.ends_with(".dll") {
            has_code_dll = true;
        }
    }

    Ok(ScannedMod {
        info,
        source_path: dir.to_path_buf(),
        is_zip: false,
        file_size_bytes,
        sha256: "unpacked-dir".to_string(),
        patches,
        png_count,
        total_png_bytes,
        has_code_dll,
    })
}