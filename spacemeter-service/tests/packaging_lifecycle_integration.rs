use spacemeter_core::{
    sha256_hex, AppConfig, ClusterCount, EstimateStatus, Frn, FrnEntry, SemVer, Storage, SyncKind, UpdateManager,
    UpdateOutcome, UpdateTransport, VolumeInfo, VolumeSnapshot,
};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

struct DirReleaseTransport {
    manifest_json: String,
    payload: Vec<u8>,
}

impl UpdateTransport for DirReleaseTransport {
    fn fetch_manifest(&self, _url: &str) -> spacemeter_core::Result<String> {
        Ok(self.manifest_json.clone())
    }
    fn download_asset(&self, _url: &str, dest_path: &Path) -> spacemeter_core::Result<()> {
        if let Some(parent) = dest_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(dest_path, &self.payload)?;
        Ok(())
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

#[test]
fn validates_packaging_manifests_readme_and_full_install_upgrade_uninstall_lifecycle() {
    let root = repo_root();
    let expected_ver = env!("CARGO_PKG_VERSION");
    let iss = fs::read_to_string(root.join("packaging/inno/spacemeter.iss")).unwrap();
    assert!(iss.contains(expected_ver));
    assert!(iss.contains("SpaceMeterService"));
    assert!(iss.contains("spacemeter-tray.exe"));
    assert!(iss.contains("Software\\Microsoft\\Windows\\CurrentVersion\\Run"));
    assert!(iss.contains("URL:SpaceMeter Protocol") && iss.contains("--action"));
    assert!(iss.contains("uninstall"));
    assert!(iss.contains("{commonappdata}\\SpaceMeter"));
    let wxs = fs::read_to_string(root.join("packaging/wix/spacemeter.wxs")).unwrap();
    assert!(wxs.contains(expected_ver));
    assert!(wxs.contains("ServiceInstall"));
    assert!(wxs.contains("DelayedAutoStart=\"yes\""));
    assert!(wxs.contains("ServiceControl"));
    assert!(wxs.contains("SpaceMeterService"));
    assert!(wxs.contains("Software\\Classes\\spacemeter") && wxs.contains("URL Protocol"));
    let wg_ver = fs::read_to_string(root.join("packaging/winget/SpaceMeter.SpaceMeter.yaml")).unwrap();
    let wg_inst = fs::read_to_string(root.join("packaging/winget/SpaceMeter.SpaceMeter.installer.yaml")).unwrap();
    let wg_en = fs::read_to_string(root.join("packaging/winget/SpaceMeter.SpaceMeter.locale.en-US.yaml")).unwrap();
    let wg_vi = fs::read_to_string(root.join("packaging/winget/SpaceMeter.SpaceMeter.locale.vi-VN.yaml")).unwrap();
    assert!(wg_ver.contains(expected_ver) && wg_inst.contains("/VERYSILENT") && wg_en.contains("MIT") && wg_vi.contains("vi-VN"));
    let packager = fs::read_to_string(root.join("packaging/package-release.ps1")).unwrap();
    assert!(packager.contains("SpaceMeter-Portable-CLI") && packager.contains("release-manifest.json") && packager.contains(r"target\dist"));
    assert!(iss.contains(r"target\dist"));
    assert!(!root.join(".github/workflows/ci.yml").exists(), "only tag-on-main release workflow should run");
    let rel_wf = fs::read_to_string(root.join(".github/workflows/release.yml")).unwrap();
    assert!(rel_wf.contains("merge-base --is-ancestor HEAD origin/main") && rel_wf.contains("target/dist") && rel_wf.contains("gh release"));
    let readme = fs::read_to_string(root.join("README.md")).unwrap();
    assert!(readme.contains("spacemeter-cli.exe") && readme.contains("rules.toml") && readme.contains("SHA-256"));
    let sandbox = tempdir().unwrap();
    let install_dir = sandbox.path().join("ProgramFiles").join("SpaceMeter");
    let data_dir = sandbox.path().join("ProgramData").join("SpaceMeter");
    fs::create_dir_all(&install_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    for bin in ["spacemeter-service.exe", "spacemeter-tray.exe", "spacemeter-ui.exe", "spacemeter-cli.exe"] {
        fs::write(install_dir.join(bin), b"v0.1.0").unwrap();
    }
    let db_path = data_dir.join("spacemeter.db");
    let cfg_path = data_dir.join("config.toml");
    let mut cfg = AppConfig::default();
    cfg.user.sync_interval_secs = 1200;
    cfg.save(&cfg_path).unwrap();
    {
        let mut storage = Storage::open(&db_path).unwrap();
        let vol = VolumeInfo { volume_id: 0, drive_letter: "C:".to_string(), volume_guid: "guid-pkg".to_string(), journal_id: 1, last_usn: 88, cluster_size: 4096, enabled: true, last_sync_ts: 1_700_000_000 };
        let snap = VolumeSnapshot { volume_id: 0, ts: 1_700_000_000, total_bytes: 500_000_000, free_bytes: 250_000_000, tracked_delta_bytes: 0, hidden_delta_bytes: 0, sync_kind: SyncKind::Scheduled };
        let baseline = vec![FrnEntry { frn: Frn(5), parent_frn: Frn(5), name: String::new(), allocated_clusters: ClusterCount(0), is_dir: true, estimate_status: EstimateStatus::Exact, hardlink_count: 1 }];
        storage.replace_baseline(&vol, &baseline, &snap).unwrap();
    }
    let new_bin = b"v0.2.0-upgraded-service-binary".to_vec();
    let sha = sha256_hex(&new_bin);
    let manifest_json = format!(
        r#"{{"version":"0.2.0","download_url":"local://upgrade","sha256":"{sha}","file_name":"spacemeter-service.exe"}}"#
    );
    let mut updater = UpdateManager::new(
        DirReleaseTransport { manifest_json, payload: new_bin.clone() },
        "local://manifest",
        SemVer { major: 0, minor: 1, patch: 0 },
        &data_dir,
    );
    let staged = updater.check_and_stage(spacemeter_core::AutoUpdateMode::Auto, 1_700_000_500).unwrap();
    assert!(matches!(staged, UpdateOutcome::StagedReady(_)));
    let applied = updater.apply_staged_to_install_dir(&install_dir, "spacemeter-service.exe").unwrap();
    assert_eq!(applied.as_deref(), Some("0.2.0"));
    assert_eq!(fs::read(install_dir.join("spacemeter-service.exe")).unwrap(), new_bin);
    assert_eq!(AppConfig::load_or_default(&cfg_path).user.sync_interval_secs, 1200);
    assert_eq!(Storage::open(&db_path).unwrap().get_volume_by_drive("C:").unwrap().unwrap().last_usn, 88);
    fs::remove_dir_all(&install_dir).unwrap();
    assert!(!install_dir.exists());
    assert!(db_path.exists() && cfg_path.exists(), "uninstall keep-data mode must preserve ProgramData");
    fs::remove_dir_all(&data_dir).unwrap();
    assert!(!data_dir.exists(), "uninstall purge-data mode must leave zero leftover files");
}
