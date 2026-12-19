// The icon and the version resource of rustyfiles-launcher.exe. It sits at the root of the install folder and of the portable zip as
// rustyfiles.exe, so it shows the app's icon; its version resource says plainly that it is the launcher (Velopack's stub was given the
// app's own identity while packing, the shape antivirus engines flag).
fn main() {
    #[cfg(windows)]
    resources();
}

#[cfg(windows)]
fn resources() {
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let ver = std::env::var("CARGO_PKG_VERSION").unwrap();
    let n: Vec<u32> = ver
        .split(['.', '-', '+'])
        .take(3)
        .map(|p| p.parse().unwrap_or(0))
        .collect();
    let commas = format!(
        "{},{},{},0",
        n.first().unwrap_or(&0),
        n.get(1).unwrap_or(&0),
        n.get(2).unwrap_or(&0)
    );
    let icon = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("../rf-app/assets/rustyfiles.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    let icon = icon.display().to_string().replace('\\', "/");
    let rc = format!(
        "1 ICON \"{icon}\"\n1 VERSIONINFO\nFILEVERSION {commas}\nPRODUCTVERSION {commas}\nFILEOS 0x40004\nFILETYPE 0x1\nBEGIN\n  BLOCK \"StringFileInfo\"\n  BEGIN\n    BLOCK \"040904B0\"\n    BEGIN\n      VALUE \"CompanyName\", \"Gelen Medya\"\n      VALUE \"FileDescription\", \"rustyfiles launcher\"\n      VALUE \"ProductName\", \"rustyfiles\"\n      VALUE \"FileVersion\", \"{ver}\"\n      VALUE \"ProductVersion\", \"{ver}\"\n      VALUE \"OriginalFilename\", \"rustyfiles-launcher.exe\"\n      VALUE \"LegalCopyright\", \"MIT License\"\n    END\n  END\n  BLOCK \"VarFileInfo\"\n  BEGIN\n    VALUE \"Translation\", 0x0409, 0x04B0\n  END\nEND\n"
    );
    let path = out.join("launcher.rc");
    std::fs::write(&path, rc).expect("write launcher.rc");
    embed_resource::compile(&path, embed_resource::NONE)
        .manifest_optional()
        .expect("embed the launcher's resources");
}
