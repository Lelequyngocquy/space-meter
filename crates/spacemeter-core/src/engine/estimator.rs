use crate::engine::coalesce::CoalescedFrnChange;
use crate::engine::SyncConfig;
use crate::model::Frn;
use std::collections::{HashMap, HashSet};

/// Single source of truth for extensions always measured exactly even during file storms.
const LARGE_FILE_EXTENSIONS: &[&str] = &[
    "vhdx", "vmdk", "iso", "pak", "zip", "7z", "rar", "tar", "gz", "zst", "mp4", "mkv", "avi", "mov", "bin", "img",
    "wim", "esd", "msi", "exe", "dmp", "log", "db", "sqlite",
];

/// Returns true if filename has an extension commonly associated with large files.
pub fn is_large_file_candidate(file_name: &str) -> bool {
    let Some((_, ext)) = file_name.rsplit_once('.') else { return false; };
    let lower = ext.to_ascii_lowercase();
    LARGE_FILE_EXTENSIONS.contains(&lower.as_str())
}

/// Returns true when a sync cycle should activate Estimate-First mode.
pub const fn should_use_estimation(change_count: usize, force_exact: bool, config: &SyncConfig) -> bool {
    !force_exact && change_count >= config.estimation_frn_threshold
}

/// Partitioned plan separating exact-measured FRNs from sampled storm directories.
#[derive(Debug, Default)]
pub struct EstimationPlan {
    pub exact_indices: Vec<usize>,
    pub storm_dirs: HashMap<Frn, StormDirPlan>,
}

/// Sampling plan for a single directory experiencing a file storm.
#[derive(Debug)]
pub struct StormDirPlan {
    pub sample_indices: Vec<usize>,
    pub unsampled_indices: Vec<usize>,
}

/// Partitions coalesced changes into exact measurements and per-directory statistical samples.
pub fn build_estimation_plan(changes: &[CoalescedFrnChange], config: &SyncConfig) -> EstimationPlan {
    let mut plan = EstimationPlan::default();
    let mut per_dir_small: HashMap<Frn, Vec<usize>> = HashMap::new();
    for (idx, change) in changes.iter().enumerate() {
        if change.deleted || change.is_dir || change.renamed || is_large_file_candidate(&change.latest_name) {
            plan.exact_indices.push(idx);
        } else {
            per_dir_small.entry(change.latest_parent).or_default().push(idx);
        }
    }
    let sample_limit = config.estimation_sample_per_dir.max(1);
    for (dir_frn, indices) in per_dir_small {
        if indices.len() <= sample_limit {
            plan.exact_indices.extend(indices);
        } else {
            let (sample_indices, unsampled_indices) = pick_evenly_spaced_samples(&indices, sample_limit);
            plan.storm_dirs.insert(dir_frn, StormDirPlan { sample_indices, unsampled_indices });
        }
    }
    plan
}

/// Computes a bounded volume-space calibration scale for estimated clusters.
pub fn compute_calibration_scale(os_used_delta: Option<i64>, exact_delta: i64, raw_est_delta: i64) -> f64 {
    let Some(os_delta) = os_used_delta else { return 1.0; };
    if raw_est_delta <= 0 {
        return 1.0;
    }
    let residual = os_delta - exact_delta;
    if residual <= 0 {
        return 1.0;
    }
    (residual as f64 / raw_est_delta as f64).clamp(0.5, 2.0)
}

fn pick_evenly_spaced_samples(indices: &[usize], sample_count: usize) -> (Vec<usize>, Vec<usize>) {
    let len = indices.len();
    let mut chosen = HashSet::with_capacity(sample_count);
    for i in 0..sample_count {
        let pos = (i * len) / sample_count;
        chosen.insert(pos);
    }
    let mut sampled = Vec::with_capacity(chosen.len());
    let mut unsampled = Vec::with_capacity(len.saturating_sub(chosen.len()));
    for (pos, &idx) in indices.iter().enumerate() {
        if chosen.contains(&pos) {
            sampled.push(idx);
        } else {
            unsampled.push(idx);
        }
    }
    (sampled, unsampled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_change(frn: u64, parent: u64, name: &str) -> CoalescedFrnChange {
        CoalescedFrnChange {
            frn: Frn(frn),
            initial_parent: None,
            latest_parent: Frn(parent),
            latest_name: name.to_string(),
            is_dir: false,
            is_reparse_point: false,
            created: true,
            deleted: false,
            closed: true,
            data_mutated: true,
            renamed: false,
            hardlink_changed: false,
            last_timestamp: 1000,
        }
    }

    #[test]
    fn keeps_large_candidates_exact_and_samples_storm_directories() {
        let mut changes = Vec::new();
        for i in 0..600u64 {
            changes.push(mk_change(1000 + i, 50, &format!("f_{i}.txt")));
        }
        changes.push(mk_change(9999, 50, "big_archive.bin"));
        let config = SyncConfig::default();
        assert!(should_use_estimation(changes.len(), false, &config));
        assert!(!should_use_estimation(changes.len(), true, &config));
        let plan = build_estimation_plan(&changes, &config);
        assert_eq!(plan.exact_indices, vec![600]);
        let storm = plan.storm_dirs.get(&Frn(50)).unwrap();
        assert_eq!(storm.sample_indices.len(), 40);
        assert_eq!(storm.unsampled_indices.len(), 560);
    }

    #[test]
    fn clamps_calibration_scale_to_safe_bounds() {
        assert!((compute_calibration_scale(Some(1000), 200, 800) - 1.0).abs() < 1e-6);
        assert!((compute_calibration_scale(Some(10_000), 0, 1000) - 2.0).abs() < 1e-6);
        assert!((compute_calibration_scale(Some(100), 0, 1000) - 0.5).abs() < 1e-6);
    }
}
