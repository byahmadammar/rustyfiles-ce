/// "b241ace" (plus "+" when the tree had uncommitted changes) and a time, shown next to the
/// version so every copy says which code it is. The time is the commit's, so the stamp only
/// changes with a commit or a checkout; RUSTYFILES_STAMP_BUILD=1 stamps the build time instead.
///
/// Git runs with --no-optional-locks: a plain `git status` rewrites .git/index, and anything
/// watching it (as this script used to) then rebuilt rf-app on every build.
fn build_info() {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("--no-optional-locks")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let hash = git(&["rev-parse", "--short=7", "HEAD"]).unwrap_or_else(|| "unknown".into());
    let dirty =
        git(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    };
    let secs = if std::env::var_os("RUSTYFILES_STAMP_BUILD").is_some() {
        now()
    } else {
        git(&["log", "-1", "--format=%ct"])
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(now)
    };
    println!(
        "cargo:rustc-env=RUSTYFILES_COMMIT={hash}{}",
        if dirty { "+" } else { "" }
    );
    println!("cargo:rustc-env=RUSTYFILES_BUILT={secs}");
    println!("cargo:rerun-if-env-changed=RUSTYFILES_STAMP_BUILD");
    // a new commit or a checkout rebuilds the stamp: HEAD, the branch it points at, packed refs
    // (refs live in the common dir when this is a worktree)
    if let Some(dir) = git(&["rev-parse", "--git-dir"]) {
        println!("cargo:rerun-if-changed={dir}/HEAD");
    }
    // only files that exist: Cargo counts a missing one as changed on every build
    if let Some(common) = git(&["rev-parse", "--git-common-dir"]) {
        let branch = git(&["symbolic-ref", "-q", "HEAD"]);
        for f in std::iter::once("packed-refs".to_string()).chain(branch) {
            let path = format!("{common}/{f}");
            if std::path::Path::new(&path).exists() {
                println!("cargo:rerun-if-changed={path}");
            }
        }
    }
}

/// `locales/<code>.json` (UI translations, `{"<id>": "text"}`) embedded as
/// `LOCALES: &[(code, json)]`, sorted by code. Files starting with "_" are not locales.
fn locales() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("locales");
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut found: Vec<(String, std::path::PathBuf)> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| {
            let code = p.file_stem()?.to_str()?.to_string();
            (!code.starts_with('_')).then_some((code, p))
        })
        .collect();
    found.sort();
    // A `static`, not a `const`: a const is written out again where it is used, and the release build came to hold every translation
    // twice (6.8 MB more in rustyfiles.exe and in directlook.exe, seen in 0.9.8 against 0.9.4, and a start some 14 ms longer: issue 289).
    let mut out = String::from("pub static LOCALES: &[(&str, &str)] = &[\n");
    for (code, path) in &found {
        out += &format!(
            "    ({code:?}, include_str!({:?})),\n",
            path.display().to_string()
        );
    }
    out += "];\n";
    let dest = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("locales.rs");
    std::fs::write(dest, out).expect("write locales.rs");
}

/// A debug build gets a main-thread stack of 8 MB instead of the linker's 1 MB.
///
/// WHY (issue 3304). Unoptimized, three frames of the first render (`Workspace::render` and the sidebar's two) take about 0.9 MB
/// between them, so the debug program overflowed its stack while drawing the first frame and ended before a window showed: the
/// command in AGENTS.md for trying a change did nothing. It is not a recursion, and the optimized builds keep those frames small,
/// so they are left as they are.
fn debug_stack() {
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
        && std::env::var("OPT_LEVEL").as_deref() == Ok("0")
    {
        println!("cargo:rustc-link-arg-bin=rustyfiles=/STACK:8388608");
    }
}

/// The libraries the program loads only when the first call into them is made (`/DELAYLOAD`), not while the process is made.
///
/// WHY. The program is linked against 50 libraries (Direct3D, DirectWrite, Media Foundation, GDI+, WinINet, UI Automation...), and the
/// loader maps and starts each of them before `main` runs, in every process of it. That was 12 of the 59 ms and a third of the CPU of
/// a start that only hands a folder to the running window and ends: most of those libraries are first used by the window itself, in
/// the process that stays. Only what the loader needs anyway (kernel32, ntdll) and what every early step calls (advapi32 for the
/// registry, user32, the random numbers of std) stays out of the list.
fn delay_load() {
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    const LIBRARIES: &[&str] = &[
        "oleaut32",
        "ws2_32",
        "netapi32",
        "version",
        "combase",
        "shell32",
        "ole32",
        "icuuc",
        "comctl32",
        "shlwapi",
        "userenv",
        "uiautomationcore",
        "bcrypt",
        "gdiplus",
        "gdi32",
        "api-ms-win-core-winrt-error-l1-1-0",
        "winmm",
        "api-ms-win-core-winrt-l1-1-0",
        "imm32",
        "api-ms-win-shcore-scaling-l1-1-1",
        "dwmapi",
        "dcomp",
        "dxgi",
        "d3d11",
        "dwrite",
        "pdh",
        "iphlpapi",
        "dxva2",
        "psapi",
        "wlanapi",
        "mpr",
        "powrprof",
        "d3dcompiler_47",
        "propsys",
        "oleacc",
        "mfplat",
        "setupapi",
        "cfgmgr32",
        "mf",
        "mfreadwrite",
        "wininet",
        "crypt32",
        "wintrust",
        "winhttp",
        "rstrtmgr",
        "secur32",
    ];
    // Emit `/DELAYLOAD` for BOTH `rustyfiles` and `directlook` so neither binary carries static
    // PE imports of Media Foundation (`mfplat.dll`, `mf.dll`, `mfreadwrite.dll`) on Windows N/KN (Codex A13).
    for bin in ["rustyfiles", "directlook"] {
        println!("cargo:rustc-link-arg-bin={bin}=delayimp.lib");
        for dll in LIBRARIES {
            println!("cargo:rustc-link-arg-bin={bin}=/DELAYLOAD:{dll}.dll");
        }
    }
}

fn main() {
    build_info();
    delay_load();
    debug_stack();
    locales();
    println!("cargo:rerun-if-changed=rustyfiles.rc");
    println!("cargo:rerun-if-changed=directlook.rc");
    println!("cargo:rerun-if-changed=assets/rustyfiles.ico");
    println!("cargo:rerun-if-changed=assets/directlook.ico");
    // each exe gets its own name (Windows shows FileDescription in Open with / Task Manager)
    // The .rc files say 0.1.0 as a placeholder: the version resource (Task Manager, Properties →
    // Details, Apps & features) gets the crate's real version, written into a copy in OUT_DIR.
    #[cfg(windows)]
    {
        let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
        let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
        let ver = std::env::var("CARGO_PKG_VERSION").unwrap();
        let nums: Vec<u32> = ver
            .split(['.', '-', '+'])
            .take(3)
            .map(|p| p.parse().unwrap_or(0))
            .collect();
        let commas = format!(
            "{},{},{},0",
            nums.first().unwrap_or(&0),
            nums.get(1).unwrap_or(&0),
            nums.get(2).unwrap_or(&0)
        );
        let out_assets = out.join("assets");
        let _ = std::fs::create_dir_all(&out_assets);
        let _ = std::fs::copy(
            dir.join("assets/rustyfiles.ico"),
            out_assets.join("rustyfiles.ico"),
        );
        let _ = std::fs::copy(
            dir.join("assets/directlook.ico"),
            out_assets.join("directlook.ico"),
        );
        for (rc, bin) in [
            ("rustyfiles.rc", "rustyfiles"),
            ("directlook.rc", "directlook"),
        ] {
            let text = std::fs::read_to_string(dir.join(rc))
                .expect("read .rc")
                .replace("0,1,0,0", &commas)
                .replace("\"0.1.0\"", &format!("\"{ver}\""));
            let copy = out.join(rc);
            std::fs::write(&copy, text).expect("write .rc");
            embed_resource::compile_for(&copy, [bin], embed_resource::NONE)
                .manifest_optional()
                .expect("embed resources");
        }
    }
}
