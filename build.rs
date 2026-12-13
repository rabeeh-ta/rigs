// Embeds assets/icons/*.svg so the app is one self-contained binary.
use std::fmt::Write;

fn main() {
    println!("cargo:rerun-if-changed=assets/icons");
    let mut out = String::from("pub static ICONS: &[(&str, &[u8])] = &[\n");
    let mut names: Vec<_> = std::fs::read_dir("assets/icons")
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "svg"))
        .collect();
    names.sort();
    for p in names {
        let abs = std::fs::canonicalize(&p).unwrap();
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        writeln!(out, "    (\"icons/{name}\", include_bytes!({:?})),", abs.display().to_string()).unwrap();
    }
    out.push_str("];\n");
    let dest = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("icons.rs");
    std::fs::write(dest, out).unwrap();
}
