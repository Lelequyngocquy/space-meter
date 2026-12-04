use spacemeter_core::{
    sha256_hex, AppConfig, AutoUpdateMode, ClusterCount, CoreError, EstimateStatus, Frn, FrnEntry, ReleaseManifest,
    Result, SemVer, Storage, SyncKind, UpdateManager, UpdateOutcome, UpdateTransport, VolumeInfo, VolumeSnapshot,
    UPDATE_CHECK_INTERVAL_SECS,
};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use tempfile::tempdir;

#[derive(Clone)]
struct LocalHttpTransport {
    requests: Arc<AtomicUsize>,
    downloads: Arc<AtomicUsize>,
}

impl LocalHttpTransport {
    fn new() -> Self {
        Self { requests: Arc::new(AtomicUsize::new(0)), downloads: Arc::new(AtomicUsize::new(0)) }
    }
}

fn http_get_bytes(url: &str) -> Result<Vec<u8>> {
    let stripped = url.strip_prefix("http://").ok_or_else(|| CoreError::Storage("expected http:// url".to_string()))?;
    let (host_port, path) = stripped.split_once('/').unwrap_or((stripped, ""));
    let mut stream = std::net::TcpStream::connect(host_port)?;
    write!(stream, "GET /{path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n")?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let header_end = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| CoreError::Storage("malformed HTTP response".to_string()))?;
    let head = String::from_utf8_lossy(&raw[..header_end]);
    if !head.starts_with("HTTP/1.1 200") {
        return Err(CoreError::Storage(format!("HTTP error: {}", head.lines().next().unwrap_or(""))));
    }
    Ok(raw[header_end + 4..].to_vec())
}

impl UpdateTransport for LocalHttpTransport {
    fn fetch_manifest(&self, url: &str) -> Result<String> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let bytes = http_get_bytes(url)?;
        String::from_utf8(bytes).map_err(|e| CoreError::Storage(e.to_string()))
    }

    fn download_asset(&self, url: &str, dest_path: &Path) -> Result<()> {
        self.downloads.fetch_add(1, Ordering::SeqCst);
        let bytes = http_get_bytes(url)?;
        if let Some(parent) = dest_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(dest_path, bytes)?;
        Ok(())
    }
}

#[test]
fn auto_updater_verifies_sha256_stages_clean_upgrade_blocks_1byte_tamper_and_honors_disabled_mode() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("ProgramData_SpaceMeter");
    let install_dir = dir.path().join("ProgramFiles_SpaceMeter");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();
    std::fs::write(install_dir.join("spacemeter-service.exe"), b"OLD_BINARY_V0_1_0").unwrap();
    let db_path = data_dir.join("spacemeter.db");
    let cfg_path = data_dir.join("config.toml");
    let mut cfg = AppConfig::default();
    cfg.user.sync_interval_secs = 1800;
    cfg.save(&cfg_path).unwrap();
    {
        let mut storage = Storage::open(&db_path).unwrap();
        let vol = VolumeInfo { volume_id: 0, drive_letter: "C:".to_string(), volume_guid: "guid-upd".to_string(), journal_id: 77, last_usn: 500, cluster_size: 4096, enabled: true, last_sync_ts: 1_700_000_000 };
        let snap = VolumeSnapshot { volume_id: 0, ts: 1_700_000_000, total_bytes: 100_000_000, free_bytes: 50_000_000, tracked_delta_bytes: 0, hidden_delta_bytes: 0, sync_kind: SyncKind::Scheduled };
        let baseline = vec![FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }];
        storage.replace_baseline(&vol, &baseline, &snap).unwrap();
    }
    let valid_binary = b"NEW_SIGNED_BINARY_PAYLOAD_V0_2_0_RUST_ENGINE".to_vec();
    let valid_sha = sha256_hex(&valid_binary);
    let served_asset: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(valid_binary.clone()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let manifest = ReleaseManifest {
        version: "0.2.0".to_string(),
        download_url: format!("http://{addr}/spacemeter-0.2.0.bin"),
        sha256: valid_sha.clone(),
        file_name: "spacemeter-0.2.0.bin".to_string(),
        require_authenticode: false,
        commit_sha: "abc1234".to_string(),
        workflow_run_id: "42001".to_string(),
        release_notes_en: "Performance & Fluent UI update".to_string(),
        release_notes_vi: "Cập nhật hiệu năng & giao diện Fluent".to_string(),
    };
    let manifest_json = serde_json::to_string(&manifest).unwrap();
    let asset_ref = served_asset.clone();
    let server_thread = thread::spawn(move || {
        for stream_res in listener.incoming() {
            let Ok(mut stream) = stream_res else { break; };
            let mut req_bytes = Vec::new();
            let _ = stream.read_to_end(&mut req_bytes);
            let req_line = String::from_utf8_lossy(&req_bytes);
            if req_line.starts_with("GET /stop ") {
                let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK");
                let _ = stream.flush();
                break;
            } else if req_line.starts_with("GET /release-manifest.json ") {
                let body = manifest_json.as_bytes();
                let mut resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
                resp.extend_from_slice(body);
                let _ = stream.write_all(&resp);
                let _ = stream.flush();
            } else if !req_bytes.is_empty() {
                let body = asset_ref.lock().unwrap().clone();
                let mut resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
                resp.extend_from_slice(&body);
                let _ = stream.write_all(&resp);
                let _ = stream.flush();
            }
        }
    });
    let transport = LocalHttpTransport::new();
    let manifest_url = format!("http://{addr}/release-manifest.json");
    let mut updater = UpdateManager::new(transport.clone(), &manifest_url, SemVer { major: 0, minor: 1, patch: 0 }, &data_dir);
    let disabled_res = updater.check_and_stage(AutoUpdateMode::Disabled, 1_700_000_100).unwrap();
    assert_eq!(disabled_res, UpdateOutcome::Disabled);
    assert_eq!(transport.requests.load(Ordering::SeqCst), 0, "Disabled mode must make zero network connections");
    let notify_res = updater.check_and_stage(AutoUpdateMode::NotifyOnly, 1_700_000_200).unwrap();
    assert!(matches!(notify_res, UpdateOutcome::NotifyAvailable { ref version, .. } if version == "0.2.0"));
    assert_eq!(transport.requests.load(Ordering::SeqCst), 1);
    assert_eq!(transport.downloads.load(Ordering::SeqCst), 0);
    let throttled = updater.check_and_stage(AutoUpdateMode::Auto, 1_700_000_200 + 3600).unwrap();
    assert_eq!(throttled, UpdateOutcome::NotDueYet);
    assert_eq!(transport.requests.load(Ordering::SeqCst), 1);
    {
        let mut tampered = valid_binary.clone();
        tampered[12] ^= 0x01;
        *served_asset.lock().unwrap() = tampered;
    }
    let tamper_ts = 1_700_000_200 + UPDATE_CHECK_INTERVAL_SECS + 10;
    let tamper_err = updater.check_and_stage(AutoUpdateMode::Auto, tamper_ts).unwrap_err();
    assert!(tamper_err.to_string().contains("SHA-256 verification failed"), "unexpected tamper_err: {tamper_err}");
    assert!(updater.load_verified_pending().unwrap().is_none());
    assert_eq!(std::fs::read(install_dir.join("spacemeter-service.exe")).unwrap(), b"OLD_BINARY_V0_1_0");
    *served_asset.lock().unwrap() = valid_binary.clone();
    let valid_ts = tamper_ts + UPDATE_CHECK_INTERVAL_SECS + 10;
    let staged = updater.check_and_stage(AutoUpdateMode::Auto, valid_ts).unwrap();
    assert!(matches!(staged, UpdateOutcome::StagedReady(ref p) if p.version == "0.2.0" && p.sha256 == valid_sha));
    let applied_ver = updater.apply_staged_to_install_dir(&install_dir, "spacemeter-service.exe").unwrap();
    assert_eq!(applied_ver.as_deref(), Some("0.2.0"));
    assert_eq!(std::fs::read(install_dir.join("spacemeter-service.exe")).unwrap(), valid_binary);
    let preserved_cfg = AppConfig::load_or_default(&cfg_path);
    assert_eq!(preserved_cfg.user.sync_interval_secs, 1800);
    let preserved_db = Storage::open(&db_path).unwrap();
    assert_eq!(preserved_db.get_volume_by_drive("C:").unwrap().unwrap().last_usn, 500);
    let _ = http_get_bytes(&format!("http://{addr}/stop"));
    let _ = server_thread.join();
}
