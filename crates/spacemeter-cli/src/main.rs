use spacemeter_core::default_data_dir;

fn main() {
    println!("SpaceMeter CLI v{} (data dir: {})", env!("CARGO_PKG_VERSION"), default_data_dir().display());
}
