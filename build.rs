use std::path::Path;

fn main() {
    let dist_dir = Path::new("web/dist");
    if !dist_dir.exists() {
        std::fs::create_dir_all(dist_dir).expect("failed to create web/dist directory");
    }
    println!("cargo:rerun-if-changed=web/dist");
}
