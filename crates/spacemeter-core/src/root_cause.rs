use crate::path_filter::{default_data_dir, normalize_windows_path};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// High-level grouping for root-cause explanations shown in the Root-Cause View.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootCauseCategory {
    Virtualization,
    GpuAndGames,
    DevArtifacts,
    WindowsSystem,
    AppCache,
    Custom,
}

/// Declarative rule mapping raw Windows paths to bilingual human-readable root causes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootCauseRule {
    pub id: String,
    pub category: RootCauseCategory,
    pub patterns: Vec<String>,
    pub title_en: String,
    pub title_vi: String,
    pub safe_hint_en: String,
    pub safe_hint_vi: String,
    #[serde(default = "default_user_priority")]
    pub priority: u16,
    #[serde(default)]
    pub process_hint: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UserRulesFile {
    #[serde(default)]
    rules: Vec<RootCauseRule>,
}

const fn default_user_priority() -> u16 {
    500
}

/// Returns default custom rules path (`%ProgramData%\SpaceMeter\rules.toml`).
pub fn default_rules_path() -> PathBuf {
    default_data_dir().join("rules.toml")
}

/// Matches Windows file and directory paths against built-in and user TOML root-cause rules.
#[derive(Debug, Clone)]
pub struct RootCauseMatcher {
    rules: Vec<RootCauseRule>,
}

impl Default for RootCauseMatcher {
    fn default() -> Self {
        Self::builtin()
    }
}

impl RootCauseMatcher {
    /// Creates a matcher initialized with all canonical built-in Windows root-cause rules.
    pub fn builtin() -> Self {
        let mut rules = builtin_rules();
        rules.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.id.cmp(&b.id)));
        Self { rules }
    }

    /// Loads built-in rules merged with an optional user `rules.toml`, falling back safely on errors.
    pub fn load_with_user_toml(path: &Path) -> (Self, Option<String>) {
        let mut matcher = Self::builtin();
        if !path.exists() {
            return (matcher, None);
        }
        let raw = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(err) => return (matcher, Some(format!("failed to read {}: {err}", path.display()))),
        };
        let parsed: UserRulesFile = match toml::from_str(&raw) {
            Ok(doc) => doc,
            Err(err) => return (matcher, Some(format!("invalid TOML in {}: {err}", path.display()))),
        };
        for user_rule in parsed.rules {
            if user_rule.id.trim().is_empty() || user_rule.patterns.is_empty() {
                continue;
            }
            if let Some(slot) = matcher.rules.iter_mut().find(|r| r.id == user_rule.id) {
                *slot = user_rule;
            } else {
                matcher.rules.push(user_rule);
            }
        }
        matcher.rules.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.id.cmp(&b.id)));
        (matcher, None)
    }

    /// Returns all active rules ordered by descending match priority.
    pub fn rules(&self) -> &[RootCauseRule] {
        &self.rules
    }

    /// Finds the highest-priority rule matching `raw_path`, if any.
    pub fn match_path(&self, raw_path: &str) -> Option<&RootCauseRule> {
        let norm = normalize_windows_path(raw_path).replace('\\', "/").to_ascii_lowercase();
        self.rules.iter().find(|rule| rule.patterns.iter().any(|pat| glob_match_ci(&pat.replace('\\', "/").to_ascii_lowercase(), &norm)))
    }

    /// Looks up a rule definition by its canonical identifier.
    pub fn rule_by_id(&self, id: &str) -> Option<&RootCauseRule> {
        self.rules.iter().find(|r| r.id == id)
    }
}

/// Matches a lowercase normalized path against a glob supporting `*`, `?`, and `**`.
fn glob_match_ci(pattern: &str, text: &str) -> bool {
    let p_segs: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let t_segs: Vec<&str> = text.split('/').filter(|s| !s.is_empty()).collect();
    match_segments(&p_segs, &t_segs)
}

fn match_segments(p_segs: &[&str], t_segs: &[&str]) -> bool {
    let m = p_segs.len();
    let n = t_segs.len();
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if p_segs[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=m {
        for j in 1..=n {
            if p_segs[i - 1] == "**" {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if dp[i - 1][j - 1] && wildcard_segment_match(p_segs[i - 1], t_segs[j - 1]) {
                dp[i][j] = true;
            }
        }
    }
    dp[m][n]
}

fn wildcard_segment_match(pat: &str, seg: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let s: Vec<char> = seg.chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = si;
            pi += 1;
        } else if let Some(star) = star_idx {
            pi = star + 1;
            match_idx += 1;
            si = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn rule(id: &str, category: RootCauseCategory, patterns: &[&str], titles: (&str, &str), hints: (&str, &str), priority: u16) -> RootCauseRule {
    RootCauseRule {
        id: id.to_string(),
        category,
        patterns: patterns.iter().map(|s| (*s).to_string()).collect(),
        title_en: titles.0.to_string(),
        title_vi: titles.1.to_string(),
        safe_hint_en: hints.0.to_string(),
        safe_hint_vi: hints.1.to_string(),
        priority,
        process_hint: None,
    }
}

fn builtin_rules() -> Vec<RootCauseRule> {
    vec![
        rule(
            "wsl_docker_vhdx",
            RootCauseCategory::Virtualization,
            &["**/ext4.vhdx", "**/docker_data.vhdx", "**/appdata/local/docker/wsl/**", "**/appdata/local/packages/*ubuntu*/localstate/**"],
            ("WSL2 / Docker Virtual Disk", "Đĩa ảo WSL2 / Docker"),
            (
                "Run `wsl --shutdown` and `docker system prune` or compact VHDX with `Optimize-VHD`.",
                "Chạy `wsl --shutdown` và `docker system prune`, hoặc thu gọn file `.vhdx` bằng `Optimize-VHD`.",
            ),
            300,
        ),
        rule(
            "gpu_shader_cache",
            RootCauseCategory::GpuAndGames,
            &["**/nvidia/dxcache/**", "**/nvidia/glcache/**", "**/nvidia corporation/nv_cache/**", "**/amd/dxcache/**", "**/amd/glcache/**", "**/appdata/local/d3dscache/**"],
            ("GPU / DirectX Shader Cache", "Bộ nhớ đệm Shader GPU / DirectX"),
            (
                "Safe to clean via Windows Disk Cleanup (DirectX Shader Cache); shaders rebuild automatically.",
                "Có thể dọn an toàn qua Windows Disk Cleanup (DirectX Shader Cache); shader sẽ tự tạo lại khi chơi game.",
            ),
            260,
        ),
        rule(
            "steam_epic_games",
            RootCauseCategory::GpuAndGames,
            &["**/steam/steamapps/**", "**/steamlibrary/steamapps/**", "**/epic games/**"],
            ("PC Games (Steam / Epic)", "Dữ liệu Game (Steam / Epic)"),
            (
                "Manage or move installed titles via Steam or Epic Games Launcher storage settings.",
                "Quản lý hoặc di chuyển game qua phần Cài đặt lưu trữ trong Steam hoặc Epic Games Launcher.",
            ),
            220,
        ),
        rule(
            "rust_target",
            RootCauseCategory::DevArtifacts,
            &["**/target", "**/target/**"],
            ("Rust Build Artifacts (target/)", "Tệp biên dịch Rust (target/)"),
            (
                "Run `cargo clean` inside inactive Rust projects to reclaim build artifacts safely.",
                "Chạy `cargo clean` trong các dự án Rust không còn làm việc để giải phóng dung lượng biên dịch.",
            ),
            240,
        ),
        rule(
            "node_modules",
            RootCauseCategory::DevArtifacts,
            &["**/node_modules", "**/node_modules/**"],
            ("Node.js Dependencies (node_modules)", "Thư viện Node.js (node_modules)"),
            (
                "Remove unused `node_modules` directories or prune package caches (`pnpm store prune` / `npm cache clean`).",
                "Xóa thư mục `node_modules` ở các dự án cũ hoặc dọn cache (`pnpm store prune` / `npm cache clean`).",
            ),
            240,
        ),
        rule(
            "dev_package_caches",
            RootCauseCategory::DevArtifacts,
            &["**/.cargo/**", "**/.nuget/**", "**/.gradle/**", "**/.venv", "**/.venv/**", "**/appdata/local/pnpm/**", "**/appdata/local/pip/cache/**"],
            ("Developer Package & Virtualenv Caches", "Cache gói lập trình & môi trường ảo"),
            (
                "Clean old caches with `dotnet nuget locals all --clear`, `pip cache purge`, or remove unused `.venv` folders.",
                "Dọn cache cũ bằng `dotnet nuget locals all --clear`, `pip cache purge`, hoặc xóa `.venv` không dùng.",
            ),
            230,
        ),
        rule(
            "windows_update",
            RootCauseCategory::WindowsSystem,
            &["?:/windows/softwaredistribution", "?:/windows/softwaredistribution/**", "?:/windows/servicing/**"],
            ("Windows Update Cache", "Bộ nhớ đệm Windows Update"),
            (
                "Use Windows Settings -> System -> Storage -> Cleanup recommendations -> Windows Update Cleanup.",
                "Mở Windows Settings -> System -> Storage -> Cleanup recommendations để dọn tệp Windows Update an toàn.",
            ),
            250,
        ),
        rule(
            "windows_winsxs",
            RootCauseCategory::WindowsSystem,
            &["?:/windows/winsxs", "?:/windows/winsxs/**"],
            ("Windows Component Store (WinSxS)", "Kho thành phần hệ thống (WinSxS)"),
            (
                "Never delete manually; run `Dism.exe /Online /Cleanup-Image /StartComponentCleanup` as Administrator.",
                "Không tự xóa thủ công; chạy lệnh `Dism.exe /Online /Cleanup-Image /StartComponentCleanup` bằng quyền Admin.",
            ),
            250,
        ),
        rule(
            "windows_page_hiber",
            RootCauseCategory::WindowsSystem,
            &["?:/pagefile.sys", "?:/hiberfil.sys", "?:/swapfile.sys"],
            ("Windows Pagefile / Hibernation File", "Tệp bộ nhớ ảo / Ngủ đông Windows"),
            (
                "Managed by Windows; if hibernation is unused, disable it with `powercfg /h off` as Administrator.",
                "Do Windows quản lý; nếu không dùng chế độ ngủ đông, có thể tắt bằng `powercfg /h off` (Admin).",
            ),
            280,
        ),
        rule(
            "recycle_bin",
            RootCauseCategory::WindowsSystem,
            &["?:/$recycle.bin", "?:/$recycle.bin/**"],
            ("Windows Recycle Bin", "Thùng rác Windows ($Recycle.Bin)"),
            (
                "Empty the Recycle Bin from Desktop or Storage Sense to reclaim deleted files.",
                "Dọn Thùng rác (Empty Recycle Bin) từ màn hình nền hoặc Storage Sense để giải phóng tệp đã xóa.",
            ),
            250,
        ),
        rule(
            "windows_temp",
            RootCauseCategory::WindowsSystem,
            &["?:/windows/temp", "?:/windows/temp/**", "**/appdata/local/temp", "**/appdata/local/temp/**"],
            ("Temporary Files (Temp)", "Tệp tạm hệ thống & ứng dụng (Temp)"),
            (
                "Safe to clean old temporary files via Windows Storage Sense or Disk Cleanup.",
                "Có thể dọn an toàn các tệp tạm cũ qua Windows Storage Sense hoặc Disk Cleanup.",
            ),
            210,
        ),
        rule(
            "browser_cache",
            RootCauseCategory::AppCache,
            &[
                "**/google/chrome/user data/**/cache/**",
                "**/google/chrome/user data/**/code cache/**",
                "**/microsoft/edge/user data/**/cache/**",
                "**/microsoft/edge/user data/**/code cache/**",
                "**/mozilla/firefox/profiles/**/cache2/**",
            ],
            ("Web Browser Cache (Chrome / Edge / Firefox)", "Bộ nhớ đệm trình duyệt (Chrome / Edge / Firefox)"),
            (
                "Clear cached images and files inside your browser's privacy settings.",
                "Xóa bộ nhớ đệm (Cached images and files) ngay trong phần Cài đặt quyền riêng tư của trình duyệt.",
            ),
            200,
        ),
        rule(
            "desktop_app_cache",
            RootCauseCategory::AppCache,
            &[
                "**/appdata/roaming/code/cache/**",
                "**/appdata/roaming/code/cacheddata/**",
                "**/appdata/roaming/discord/cache/**",
                "**/appdata/roaming/telegram desktop/tdata/user_data/**",
                "**/appdata/roaming/adobe/common/media cache*/**",
            ],
            ("Desktop App Cache (VS Code / Discord / Telegram / Adobe)", "Cache ứng dụng (VS Code / Discord / Telegram / Adobe)"),
            (
                "Clear media/cache inside each app's storage settings (e.g. Telegram Data & Storage, Adobe Media Cache).",
                "Dọn cache trong phần Cài đặt lưu trữ của từng ứng dụng (VD: Telegram Data & Storage, Adobe Media Cache).",
            ),
            190,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn matches_over_30_real_windows_paths_accurately() {
        let matcher = RootCauseMatcher::builtin();
        let cases: &[(&str, &str)] = &[
            (r"C:\Users\dev\AppData\Local\Docker\wsl\data\ext4.vhdx", "wsl_docker_vhdx"),
            (r"C:\Users\dev\AppData\Local\Docker\wsl\disk\docker_data.vhdx", "wsl_docker_vhdx"),
            (r"C:\Users\dev\AppData\Local\Packages\CanonicalGroupLimited.Ubuntu_79rhkp1fndgsc\LocalState\ext4.vhdx", "wsl_docker_vhdx"),
            (r"C:\Users\dev\AppData\Local\NVIDIA\DXCache\a1b2c3.bin", "gpu_shader_cache"),
            (r"C:\Users\dev\AppData\Local\NVIDIA\GLCache\shader.toc", "gpu_shader_cache"),
            (r"C:\ProgramData\NVIDIA Corporation\NV_Cache\item.bin", "gpu_shader_cache"),
            (r"C:\Users\dev\AppData\Local\AMD\DxCache\cache.bin", "gpu_shader_cache"),
            (r"C:\Users\dev\AppData\Local\AMD\GLCache\cache.bin", "gpu_shader_cache"),
            (r"C:\Users\dev\AppData\Local\D3DSCache\1234\shader.val", "gpu_shader_cache"),
            (r"C:\Program Files (x86)\Steam\steamapps\common\Cyberpunk 2077\archive.pak", "steam_epic_games"),
            (r"D:\SteamLibrary\steamapps\downloading\1091500\chunk.bin", "steam_epic_games"),
            (r"D:\Epic Games\Fortnite\FortniteGame\Content\Paks\pak0.pak", "steam_epic_games"),
            (r"D:\SpaceMeter\target", "rust_target"),
            (r"D:\SpaceMeter\target\debug\deps\spacemeter.pdb", "rust_target"),
            (r"D:\WebApp\node_modules", "node_modules"),
            (r"D:\WebApp\node_modules\react\index.js", "node_modules"),
            (r"C:\Users\dev\.cargo\registry\cache\crate.crate", "dev_package_caches"),
            (r"C:\Users\dev\.nuget\packages\newtonsoft.json\13.0.3\lib.dll", "dev_package_caches"),
            (r"C:\Users\dev\.gradle\caches\modules-2\files-2.1\jar.jar", "dev_package_caches"),
            (r"D:\ML\.venv\Lib\site-packages\torch\lib.dll", "dev_package_caches"),
            (r"C:\Users\dev\AppData\Local\pnpm\store\v3\files\aa", "dev_package_caches"),
            (r"C:\Users\dev\AppData\Local\pip\Cache\wheels\pkg.whl", "dev_package_caches"),
            (r"C:\Windows\SoftwareDistribution\Download\update.cab", "windows_update"),
            (r"C:\Windows\servicing\LCU\Package.mum", "windows_update"),
            (r"C:\Windows\WinSxS\amd64_microsoft-windows\file.dll", "windows_winsxs"),
            (r"C:\pagefile.sys", "windows_page_hiber"),
            (r"C:\hiberfil.sys", "windows_page_hiber"),
            (r"C:\swapfile.sys", "windows_page_hiber"),
            (r"C:\$Recycle.Bin\S-1-5-21-12345\$RABC.mkv", "recycle_bin"),
            (r"C:\Windows\Temp\installer_dump.tmp", "windows_temp"),
            (r"C:\Users\dev\AppData\Local\Temp\build_123\out.tmp", "windows_temp"),
            (r"C:\Users\dev\AppData\Local\Google\Chrome\User Data\Default\Cache\Cache_Data\f_001", "browser_cache"),
            (r"C:\Users\dev\AppData\Local\Microsoft\Edge\User Data\Default\Code Cache\js\abc", "browser_cache"),
            (r"C:\Users\dev\AppData\Local\Mozilla\Firefox\Profiles\xyz.default\cache2\entries\abc", "browser_cache"),
            (r"C:\Users\dev\AppData\Roaming\Code\Cache\Cache_Data\f_001", "desktop_app_cache"),
            (r"C:\Users\dev\AppData\Roaming\Discord\Cache\Cache_Data\f_001", "desktop_app_cache"),
            (r"C:\Users\dev\AppData\Roaming\Telegram Desktop\tdata\user_data\media_cache\01", "desktop_app_cache"),
            (r"C:\Users\dev\AppData\Roaming\Adobe\Common\Media Cache Files\clip.cfa", "desktop_app_cache"),
        ];
        assert!(cases.len() >= 35);
        for &(path, expected_id) in cases {
            let matched = matcher.match_path(path).unwrap_or_else(|| panic!("expected match for {path}"));
            assert_eq!(matched.id, expected_id, "mismatch for path {path}");
        }
        assert!(matcher.match_path(r"D:\Personal\Photos\holiday.jpg").is_none());
    }

    #[test]
    fn loads_user_toml_overrides_and_falls_back_safely_on_syntax_error() {
        let dir = tempdir().unwrap();
        let valid_path = dir.path().join("rules.toml");
        std::fs::write(
            &valid_path,
            r#"
[[rules]]
id = "custom_render_farm"
category = "custom"
patterns = ["**/blender_renders/**"]
title_en = "Blender Render Output"
title_vi = "Tệp kết xuất Blender"
safe_hint_en = "Archive completed renders."
safe_hint_vi = "Lưu trữ các cảnh render đã xong."
priority = 900

[[rules]]
id = "rust_target"
category = "dev_artifacts"
patterns = ["**/target/**"]
title_en = "Custom Rust Target"
title_vi = "Thư mục build Rust tùy chỉnh"
safe_hint_en = "Run cargo clean."
safe_hint_vi = "Chạy cargo clean."
priority = 800
"#,
        )
        .unwrap();
        let (matcher, warn) = RootCauseMatcher::load_with_user_toml(&valid_path);
        assert!(warn.is_none());
        assert_eq!(matcher.match_path(r"D:\Work\blender_renders\scene01.exr").unwrap().id, "custom_render_farm");
        assert_eq!(matcher.match_path(r"D:\Proj\target\debug\app.exe").unwrap().title_en, "Custom Rust Target");
        let broken_path = dir.path().join("broken_rules.toml");
        std::fs::write(&broken_path, "[[rules]\nthis is = not valid toml !!!").unwrap();
        let (fallback, err_msg) = RootCauseMatcher::load_with_user_toml(&broken_path);
        assert!(err_msg.is_some());
        assert_eq!(fallback.match_path(r"C:\pagefile.sys").unwrap().id, "windows_page_hiber");
    }
}
