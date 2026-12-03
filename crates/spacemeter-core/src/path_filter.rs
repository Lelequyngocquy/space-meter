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
    }
}
