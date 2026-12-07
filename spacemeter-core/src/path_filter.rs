use crate::model::{Frn, FrnEntry};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// Returns default SpaceMeter data directory (%ProgramData%\SpaceMeter).
pub fn default_data_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("SpaceMeter")
}

/// Normalizes a Windows path for consistent prefix comparisons.
pub fn normalize_windows_path(raw: &str) -> String {
    let stripped = raw.strip_prefix(r"\\?\").or_else(|| raw.strip_prefix(r"\??\")).unwrap_or(raw);
    let mut normalized = String::with_capacity(stripped.len());
    let mut prev_sep = false;
    for ch in stripped.chars() {
        let mapped = if ch == '/' { '\\' } else { ch };
        if mapped == '\\' {
            if !prev_sep {
                normalized.push('\\');
                prev_sep = true;
            }
        } else {
            normalized.push(mapped);
            prev_sep = false;
        }
    }
    while normalized.len() > 3 && normalized.ends_with('\\') {
        normalized.pop();
    }
    normalized
}

/// Filters paths excluded from delta aggregation (including SpaceMeter's own DB directory).
#[derive(Debug, Clone)]
pub struct PathExcluder {
    excluded_lower: Vec<String>,
}

impl PathExcluder {
    /// Creates an excluder initialized with SpaceMeter's default data directory.
    pub fn with_default_data_dir() -> Self {
        let mut excluder = Self { excluded_lower: Vec::new() };
        excluder.add_prefix(&default_data_dir().to_string_lossy());
        excluder
    }

    /// Creates an excluder from an explicit list of directory prefixes.
    pub fn from_prefixes<I, S>(prefixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut excluder = Self { excluded_lower: Vec::new() };
        for prefix in prefixes {
            excluder.add_prefix(prefix.as_ref());
        }
        excluder
    }

    /// Adds a directory prefix to exclude (case-insensitive on Windows).
    pub fn add_prefix(&mut self, prefix: &str) {
        let norm = normalize_windows_path(prefix).to_lowercase();
        if !norm.is_empty() && !self.excluded_lower.contains(&norm) {
            self.excluded_lower.push(norm);
        }
    }

    /// Returns true if `path` matches or lies beneath any excluded directory prefix.
    pub fn is_excluded(&self, path: &str) -> bool {
        let candidate = normalize_windows_path(path).to_lowercase();
        for prefix in &self.excluded_lower {
            if candidate == *prefix {
                return true;
            }
            if candidate.starts_with(prefix) && candidate.as_bytes().get(prefix.len()) == Some(&b'\\') {
                return true;
            }
        }
        false
    }

    /// Returns true if either `full_path` is under an excluded prefix or `file_name` is an internal DB file.
    pub fn is_excluded_entry(&self, full_path: &str, file_name: &str) -> bool {
        self.is_excluded(full_path) || is_internal_spacemeter_file(file_name)
    }

    /// Filters out baseline entries whose resolved paths lie under excluded prefixes without allocating per-file strings.
    pub fn filter_baseline_entries(&self, drive_letter: &str, entries: Vec<FrnEntry>) -> Vec<FrnEntry> {
        if self.excluded_lower.is_empty() {
            return entries.into_iter().filter(|e| e.is_dir || !is_internal_spacemeter_file(&e.name)).collect();
        }
        let dir_lookup: HashMap<Frn, (Frn, &str)> = entries.iter().filter(|e| e.is_dir).map(|e| (e.frn, (e.parent_frn, e.name.as_str()))).collect();
        let mut dir_cache: HashMap<Frn, String> = HashMap::with_capacity(dir_lookup.len() / 2 + 1);
        let mut excluded_dirs: HashSet<Frn> = HashSet::new();
        let mut partial_dirs: HashMap<Frn, String> = HashMap::new();
        for &dir_frn in dir_lookup.keys() {
            let resolved = resolve_in_memory_path(drive_letter, dir_frn, &dir_lookup, &mut dir_cache);
            let lower = normalize_windows_path(&resolved).to_lowercase();
            if self.is_excluded(&lower) {
                excluded_dirs.insert(dir_frn);
            } else if self.excluded_lower.iter().any(|p| p.len() > lower.len() && p.starts_with(&lower)) {
                partial_dirs.insert(dir_frn, lower);
            }
        }
        entries
            .into_iter()
            .filter(|e| {
                if e.is_dir {
                    !excluded_dirs.contains(&e.frn)
                } else if excluded_dirs.contains(&e.parent_frn) || is_internal_spacemeter_file(&e.name) {
                    false
                } else if let Some(parent_lower) = partial_dirs.get(&e.parent_frn) {
                    let full = if parent_lower.ends_with('\\') { format!("{parent_lower}{}", e.name) } else { format!(r"{parent_lower}\{}", e.name) };
                    !self.is_excluded(&full)
                } else {
                    true
                }
            })
            .collect()
    }
}

fn is_internal_spacemeter_file(file_name: &str) -> bool {
    let lower = file_name.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "spacemeter.db" | "spacemeter.db-wal" | "spacemeter.db-shm" | "spacemeter.db-journal")
}

fn resolve_in_memory_path(drive_letter: &str, target: Frn, lookup: &HashMap<Frn, (Frn, &str)>, cache: &mut HashMap<Frn, String>) -> String {
    if let Some(hit) = cache.get(&target) {
        return hit.clone();
    }
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut curr = target;
    while visited.insert(curr) {
        let Some(&(parent, name)) = lookup.get(&curr) else { break; };
        if !name.is_empty() && name != "." && name != "\\" {
            chain.push(name);
        }
        if parent == curr || parent.0 == 0 {
            break;
        }
        curr = parent;
    }
    chain.reverse();
    let full = if chain.is_empty() { format!(r"{drive_letter}\") } else { format!(r"{drive_letter}\{}", chain.join(r"\")) };
    cache.insert(target, full.clone());
    full
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_slashes_prefixes_and_trailing_separators() {
        assert_eq!(normalize_windows_path(r"\\?\C:\ProgramData\\SpaceMeter\"), r"C:\ProgramData\SpaceMeter");
        assert_eq!(normalize_windows_path("c:/ProgramData/SpaceMeter///"), r"c:\ProgramData\SpaceMeter");
        assert_eq!(normalize_windows_path(r"C:\"), r"C:\");
    }

    #[test]
    fn excludes_db_directory_and_children_without_false_positives() {
        let excluder = PathExcluder::from_prefixes([r"C:\ProgramData\SpaceMeter"]);
        assert!(excluder.is_excluded(r"C:\ProgramData\SpaceMeter"));
        assert!(excluder.is_excluded(r"c:\programdata\spacemeter\spacemeter.db-wal"));
        assert!(excluder.is_excluded(r"\\?\C:\ProgramData\SpaceMeter\rules.toml"));
        assert!(!excluder.is_excluded(r"C:\ProgramData\SpaceMeter2\data.bin"));
        assert!(!excluder.is_excluded(r"C:\ProgramData\OtherApp"));
    }

    #[test]
    fn default_excluder_covers_programdata_spacemeter() {
        let excluder = PathExcluder::with_default_data_dir();
        let db_path = default_data_dir().join("spacemeter.db");
        assert!(excluder.is_excluded(&db_path.to_string_lossy()));
        assert!(excluder.is_excluded_entry(r"C:\spacemeter.db", "spacemeter.db"));
        assert!(excluder.is_excluded_entry(r"C:\spacemeter.db-wal", "SpaceMeter.db-wal"));
        assert!(!excluder.is_excluded_entry(r"C:\Work\notes.db", "notes.db"));
    }
}
