use crate::config::AutoUpdateMode;
use crate::error::{CoreError, Result};
use crate::ntfs::priority::BackgroundPriorityGuard;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Default check interval (once every 24 hours, zero telemetry).
pub const UPDATE_CHECK_INTERVAL_SECS: i64 = 86_400;

/// Default GitHub Releases manifest URL for SpaceMeter.
pub const DEFAULT_MANIFEST_URL: &str =
    "https://github.com/Lelequyngocquy/space-meter/releases/latest/download/release-manifest.json";

const H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const K256: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Streaming FIPS 180-4 SHA-256 hasher using fixed stack state (zero heap allocations).
#[derive(Debug, Clone)]
pub struct Sha256Hasher {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Default for Sha256Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256Hasher {
    /// Initializes a fresh SHA-256 digest state.
    pub const fn new() -> Self {
        Self { state: H0, buf: [0u8; 64], buf_len: 0, total_bytes: 0 }
    }

    /// Feeds arbitrary byte slices into the rolling SHA-256 state.
    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                compress_block(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            compress_block(&mut self.state, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    /// Finalizes padding and returns the 32-byte SHA-256 digest.
    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            compress_block(&mut self.state, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let final_block = self.buf;
        compress_block(&mut self.state, &final_block);
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    /// Finalizes and formats the digest as a lowercase 64-character hex string.
    pub fn finalize_hex(self) -> String {
        let digest = self.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }
}

fn compress_block(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*chunk);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K256[i]).wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Computes lowercase SHA-256 hex digest of an in-memory byte slice.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256Hasher::new();
    hasher.update(bytes);
    hasher.finalize_hex()
}

/// Computes lowercase SHA-256 hex digest of a file on disk using a 64 KiB streaming buffer.
pub fn sha256_file_hex(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256Hasher::new();
    let mut buf = vec![0u8; 65_536];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hasher.finalize_hex())
}

/// Parsed `major.minor.patch` semantic version for deterministic upgrade comparisons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SemVer {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl SemVer {
    /// Parses `"0.2.1"` or `"v0.2.1-rc1"` into `SemVer`.
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().trim_start_matches(['v', 'V']);
        let core = trimmed.split(['-', '+']).next()?;
        let mut parts = core.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self { major, minor, patch })
    }
}

/// Signed/checksummed release manifest automatically built and published by GitHub Actions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub version: String,
    pub download_url: String,
    pub sha256: String,
    #[serde(default)]
    pub file_name: String,
    #[serde(default)]
    pub require_authenticode: bool,
    #[serde(default)]
    pub commit_sha: String,
    #[serde(default)]
    pub workflow_run_id: String,
    #[serde(default)]
    pub release_notes_en: String,
    #[serde(default)]
    pub release_notes_vi: String,
}

/// Persistent metadata written once a downloaded package passes 100% SHA-256 verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingUpdate {
    pub version: String,
    pub staged_path: PathBuf,
    pub sha256: String,
    pub verified_ts: i64,
}

/// Outcome returned by `UpdateManager::check_and_stage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    Disabled,
    NotDueYet,
    UpToDate,
    NotifyAvailable { version: String, download_url: String },
    StagedReady(PendingUpdate),
}

/// Dependency-inverted transport for fetching release manifests and packages (zero telemetry).
pub trait UpdateTransport: Send + Sync {
    /// Fetches raw UTF-8 JSON manifest text from `url`.
    fn fetch_manifest(&self, url: &str) -> Result<String>;
    /// Streams binary asset from `url` to `dest_path`.
    fn download_asset(&self, url: &str, dest_path: &Path) -> Result<()>;
}

/// Native Windows transport invoking built-in Schannel `System32\curl.exe` with zero telemetry headers.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemCurlTransport;

impl UpdateTransport for SystemCurlTransport {
    fn fetch_manifest(&self, url: &str) -> Result<String> {
        let out = Command::new(system_curl_path())
            .args(["--silent", "--show-error", "--fail", "--location", "--max-time", "25", "-H", "User-Agent: SpaceMeter-Updater", url])
            .output()?;
        if !out.status.success() {
            return Err(CoreError::Storage(format!("manifest fetch failed: {}", String::from_utf8_lossy(&out.stderr).trim())));
        }
        String::from_utf8(out.stdout).map_err(|e| CoreError::Storage(format!("invalid UTF-8 manifest: {e}")))
    }

    fn download_asset(&self, url: &str, dest_path: &Path) -> Result<()> {
        if let Some(parent) = dest_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let status = Command::new(system_curl_path())
            .args(["--silent", "--show-error", "--fail", "--location", "--max-time", "300", "-H", "User-Agent: SpaceMeter-Updater", "-o"])
            .arg(dest_path)
            .arg(url)
            .status()?;
        if !status.success() {
            let _ = fs::remove_file(dest_path);
            return Err(CoreError::Storage(format!("asset download failed with status {status}")));
        }
        Ok(())
    }
}

fn system_curl_path() -> PathBuf {
    if let Ok(root) = std::env::var("SystemRoot") {
        let candidate = PathBuf::from(root).join("System32").join("curl.exe");
        if candidate.exists() {
            return candidate;
        }
    }
    PathBuf::from("curl.exe")
}

/// Verifies Windows Authenticode digital signature via PowerShell `Get-AuthenticodeSignature` when required.
pub fn verify_authenticode_signature(path: &Path) -> Result<bool> {
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!("(Get-AuthenticodeSignature -LiteralPath '{}').Status -eq 'Valid'", path.display().to_string().replace('\'', "''")))
        .output()?;
    if !out.status.success() {
        return Ok(false);
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().eq_ignore_ascii_case("true"))
}

/// Manages daily update checks, SHA-256 verification, staging, and safe restart application.
pub struct UpdateManager<T: UpdateTransport> {
    transport: T,
    manifest_url: String,
    current_version: SemVer,
    data_dir: PathBuf,
    last_check_ts: i64,
}

impl<T: UpdateTransport> UpdateManager<T> {
    /// Creates an updater anchored at `data_dir` (`%ProgramData%\SpaceMeter`) for `current_version`.
    pub fn new(transport: T, manifest_url: impl Into<String>, current_version: SemVer, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            transport,
            manifest_url: manifest_url.into(),
            current_version,
            data_dir: data_dir.into(),
            last_check_ts: 0,
        }
    }

    /// Returns path to `pending_update.toml` inside `data_dir/updates/`.
    pub fn pending_metadata_path(&self) -> PathBuf {
        self.data_dir.join("updates").join("pending_update.toml")
    }

    /// Loads a previously staged and re-verified pending update if available.
    pub fn load_verified_pending(&self) -> Result<Option<PendingUpdate>> {
        let meta_path = self.pending_metadata_path();
        if !meta_path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&meta_path)?;
        let pending: PendingUpdate = toml::from_str(&raw).map_err(|e| CoreError::Storage(format!("invalid pending_update.toml: {e}")))?;
        if !pending.staged_path.exists() {
            let _ = fs::remove_file(&meta_path);
            return Ok(None);
        }
        let actual_hash = sha256_file_hex(&pending.staged_path)?;
        if !actual_hash.eq_ignore_ascii_case(pending.sha256.trim()) {
            let _ = fs::remove_file(&pending.staged_path);
            let _ = fs::remove_file(&meta_path);
            return Err(CoreError::Storage(format!("staged update SHA-256 mismatch: expected {}, got {actual_hash}", pending.sha256)));
        }
        Ok(Some(pending))
    }

    /// Checks for updates at most once per 24h, enforcing `mode` and 100% SHA-256 verification before staging.
    pub fn check_and_stage(&mut self, mode: AutoUpdateMode, now_ts: i64) -> Result<UpdateOutcome> {
        if mode == AutoUpdateMode::Disabled {
            return Ok(UpdateOutcome::Disabled);
        }
        if self.last_check_ts > 0 && now_ts.saturating_sub(self.last_check_ts) < UPDATE_CHECK_INTERVAL_SECS {
            return Ok(UpdateOutcome::NotDueYet);
        }
        let _bg = BackgroundPriorityGuard::enter_thread_background();
        self.last_check_ts = now_ts;
        let raw_manifest = self.transport.fetch_manifest(&self.manifest_url)?;
        let manifest: ReleaseManifest = serde_json::from_str(&raw_manifest).map_err(|e| CoreError::Storage(format!("invalid release manifest JSON: {e}")))?;
        let remote_ver = SemVer::parse(&manifest.version).ok_or_else(|| CoreError::Storage(format!("invalid semver in manifest: {}", manifest.version)))?;
        if remote_ver <= self.current_version {
            return Ok(UpdateOutcome::UpToDate);
        }
        if mode == AutoUpdateMode::NotifyOnly {
            return Ok(UpdateOutcome::NotifyAvailable { version: manifest.version, download_url: manifest.download_url });
        }
        let expected_sha = manifest.sha256.trim().to_ascii_lowercase();
        if expected_sha.len() != 64 || !expected_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(CoreError::Storage("manifest missing valid 64-char SHA-256 hex digest".to_string()));
        }
        let updates_dir = self.data_dir.join("updates");
        fs::create_dir_all(&updates_dir)?;
        let asset_name = sanitize_asset_filename(&manifest.file_name, &manifest.version);
        let part_path = updates_dir.join(format!("{asset_name}.part"));
        let staged_path = updates_dir.join(&asset_name);
        self.transport.download_asset(&manifest.download_url, &part_path)?;
        let actual_sha = match sha256_file_hex(&part_path) {
            Ok(h) => h,
            Err(err) => {
                let _ = fs::remove_file(&part_path);
                return Err(err);
            }
        };
        if actual_sha != expected_sha {
            let _ = fs::remove_file(&part_path);
            return Err(CoreError::Storage(format!("SHA-256 verification failed: expected {expected_sha}, got {actual_sha}")));
        }
        if manifest.require_authenticode && !verify_authenticode_signature(&part_path)? {
            let _ = fs::remove_file(&part_path);
            return Err(CoreError::Storage("Authenticode signature verification failed".to_string()));
        }
        fs::rename(&part_path, &staged_path)?;
        let pending = PendingUpdate { version: manifest.version, staged_path, sha256: expected_sha, verified_ts: now_ts };
        let body = toml::to_string_pretty(&pending).map_err(|e| CoreError::Storage(e.to_string()))?;
        let mut meta_file = File::create(self.pending_metadata_path())?;
        meta_file.write_all(body.as_bytes())?;
        meta_file.sync_all()?;
        Ok(UpdateOutcome::StagedReady(pending))
    }

    /// Re-verifies a staged `.exe`/`.msi` installer via SHA-256 and launches a silent upgrade preserving user data.
    pub fn launch_verified_installer_if_pending(&self) -> Result<Option<String>> {
        let Some(pending) = self.load_verified_pending()? else { return Ok(None); };
        let Some((program, args)) = build_silent_installer_command(&pending.staged_path) else { return Ok(None); };
        let _ = fs::remove_file(self.pending_metadata_path());
        let _ = Command::new(program).args(args).spawn()?;
        Ok(Some(pending.version))
    }

    /// Applies a verified staged binary/bundle into `install_dir` on restart while preserving `data_dir` DB/config.
    pub fn apply_staged_to_install_dir(&self, install_dir: &Path, target_binary_name: &str) -> Result<Option<String>> {
        let Some(pending) = self.load_verified_pending()? else { return Ok(None); };
        fs::create_dir_all(install_dir)?;
        let dest = install_dir.join(target_binary_name);
        let backup = install_dir.join(format!("{target_binary_name}.old"));
        if dest.exists() {
            let _ = fs::remove_file(&backup);
            fs::rename(&dest, &backup)?;
        }
        if let Err(err) = fs::copy(&pending.staged_path, &dest) {
            if backup.exists() {
                let _ = fs::rename(&backup, &dest);
            }
            return Err(CoreError::Io(err));
        }
        let _ = fs::remove_file(&backup);
        let _ = fs::remove_file(&pending.staged_path);
        let _ = fs::remove_file(self.pending_metadata_path());
        Ok(Some(pending.version))
    }
}

/// Maps a verified staged installer file (`.exe` Inno Setup or `.msi` WiX) to its silent upgrade command.
pub fn build_silent_installer_command(staged_path: &Path) -> Option<(String, Vec<String>)> {
    let ext = staged_path.extension()?.to_string_lossy().to_ascii_lowercase();
    let path_str = staged_path.to_string_lossy().to_string();
    match ext.as_str() {
        "exe" => Some((path_str, vec!["/VERYSILENT".to_string(), "/SUPPRESSMSGBOXES".to_string(), "/NORESTART".to_string()])),
        "msi" => Some(("msiexec.exe".to_string(), vec!["/i".to_string(), path_str, "/qn".to_string(), "/norestart".to_string()])),
        _ => None,
    }
}

fn sanitize_asset_filename(raw: &str, version: &str) -> String {
    let candidate: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    if candidate.is_empty() || candidate.starts_with('.') {
        format!("spacemeter-update-{}.bin", version.trim_start_matches(['v', 'V']))
    } else {
        candidate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_exact_fips_180_4_sha256_vectors_and_parses_semver() {
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let long_msg = vec![b'a'; 1_000_000];
        assert_eq!(sha256_hex(&long_msg), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
        assert!(SemVer::parse("v0.10.0").unwrap() > SemVer::parse("0.2.9").unwrap());
        assert_eq!(SemVer::parse("1.2.3-beta.1"), Some(SemVer { major: 1, minor: 2, patch: 3 }));
        let (exe_prog, exe_args) = build_silent_installer_command(Path::new(r"C:\ProgramData\SpaceMeter\updates\SpaceMeter-Setup-v0.2.0-x64.exe")).unwrap();
        assert!(exe_prog.ends_with(".exe") && exe_args.contains(&"/VERYSILENT".to_string()));
        let (msi_prog, msi_args) = build_silent_installer_command(Path::new(r"C:\ProgramData\SpaceMeter\updates\SpaceMeter-v0.2.0-x64.msi")).unwrap();
        assert_eq!(msi_prog, "msiexec.exe");
        assert!(msi_args.contains(&"/qn".to_string()));
        assert!(build_silent_installer_command(Path::new("payload.bin")).is_none());
        let parsed: ReleaseManifest = serde_json::from_str(
            r#"{"version":"0.2.0","download_url":"https://example.com/setup.exe","sha256":"00","commit_sha":"abc123","workflow_run_id":"98765"}"#,
        )
        .unwrap();
        assert_eq!(parsed.commit_sha, "abc123");
        assert_eq!(parsed.workflow_run_id, "98765");
    }
}
