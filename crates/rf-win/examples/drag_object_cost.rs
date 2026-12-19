//! How long the data object of a big drag takes to build (issue 674: 38,000 pictures froze the window for 8 s and the drag never
//! began). Makes N empty files in a temp folder, times `dnd::data_object` over them, removes them.
//! `cargo run --release -p rf-win --example drag_object_cost -- 20000`

fn main() {
    let n: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(20_000);
    let dir = std::env::temp_dir().join(format!("rf-drag-cost-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let items: Vec<_> = (0..n)
        .map(|i| dir.join(format!("picture {i:05}.jpg")))
        .collect();
    for p in &items {
        std::fs::write(p, b"").unwrap();
    }
    rf_win::shell::ensure_com();
    let t = std::time::Instant::now();
    let r = rf_win::dnd::data_object(&items);
    println!(
        "{n} items: data object {} in {:.2} s",
        if r.is_ok() { "made" } else { "failed" },
        t.elapsed().as_secs_f64()
    );
    // what a drop target reads: the file list (CF_HDROP), every item, the right names
    if let Ok(o) = &r {
        use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
        use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
        let f = FORMATETC {
            cfFormat: 15,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        match unsafe { o.GetData(&f) } {
            Ok(m) => unsafe {
                let h = HDROP(m.u.hGlobal.0);
                let count = DragQueryFileW(h, u32::MAX, None);
                let mut buf = [0u16; 520];
                let len = DragQueryFileW(h, count - 1, Some(&mut buf)) as usize;
                let last = String::from_utf16_lossy(&buf[..len]);
                println!("file list: {count} files, last {last}");
                assert_eq!(count as usize, n);
                assert_eq!(std::path::Path::new(&last), items[n - 1].as_path());
            },
            Err(e) => println!("no file list: {e}"),
        }
    }
    drop(r);
    let _ = std::fs::remove_dir_all(&dir);
}
