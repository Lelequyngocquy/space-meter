use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=../assets/spacemeter.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let ico_path = manifest_dir.join("..").join("assets").join("spacemeter.ico");
    if !ico_path.exists() {
        println!("cargo:warning=Missing icon asset: {}", ico_path.display());
        return;
    }
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rc_file = out_dir.join("spacemeter_icon.rc");
    let res_file = out_dir.join("spacemeter_icon.res");
    let escaped = ico_path.to_string_lossy().replace('\\', "\\\\");
    fs::write(&rc_file, format!("1 ICON \"{escaped}\"\n")).expect("write rc file");
    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=Windows rc.exe not found; skipping EXE icon embedding");
        return;
    };
    let status = Command::new(&rc_exe).arg("/nologo").arg("/fo").arg(&res_file).arg(&rc_file).status();
    match status {
        Ok(s) if s.success() => println!("cargo:rustc-link-arg-bin=spacemeter-ui={}", res_file.display()),
        Ok(s) => println!("cargo:warning=rc.exe exited with {s}; skipping EXE icon embedding"),
        Err(e) => println!("cargo:warning=failed to run rc.exe ({e}); skipping EXE icon embedding"),
    }
}

fn find_rc_exe() -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86") => "x86",
        Ok("aarch64") => "arm64",
        _ => "x64",
    };
    let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = fs::read_dir(kits).ok()?.filter_map(|e| e.ok().map(|d| d.path())).collect();
    versions.sort();
    for ver in versions.into_iter().rev() {
        let candidate = ver.join(arch).join("rc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
