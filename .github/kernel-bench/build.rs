use std::{env, fs, path::Path};
fn main() {
    let out = env::var("OUT_DIR").unwrap();
    for name in ["color_rows", "video_color"] {
        let src = format!("../../apps/desktop/src-tauri/src/{name}.rs");
        println!("cargo:rerun-if-changed={src}");
        let text: String = fs::read_to_string(&src).unwrap().lines().filter(|l| !l.starts_with("//!")).map(|l| format!("{l}\n")).collect();
        fs::write(Path::new(&out).join(format!("{name}.rs")), text).unwrap();
    }
}
