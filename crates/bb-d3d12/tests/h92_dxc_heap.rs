
use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::GetCurrentProcess;

fn counters() -> (u64, u64) {
    let mut pm = PROCESS_MEMORY_COUNTERS_EX { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
    unsafe {
        let _ = K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pm as *mut _ as *mut PROCESS_MEMORY_COUNTERS, pm.cb);
    }
    (pm.WorkingSetSize as u64, pm.PrivateUsage as u64)
}

fn free() -> u64 {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut m = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    unsafe { GlobalMemoryStatusEx(&mut m) }.unwrap();
    m.ullAvailPhys
}

fn largest(n: usize) -> Vec<(String, String)> {
    let dir = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap()).join("Blackbebe").join("dxil-cache");
    let mut files: Vec<(u64, std::path::PathBuf)> = std::fs::read_dir(&dir).map(|r| r.flatten().filter_map(|e| Some((e.metadata().ok()?.len(), e.path()))).collect()).unwrap_or_default();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    files
        .into_iter()
        .filter_map(|(_, p)| {
            let b = std::fs::read(&p).ok()?;
            let len = u64::from_le_bytes(b.get(8..16)?.try_into().ok()?) as usize;
            let src = String::from_utf8(b.get(16..16 + len)?.to_vec()).ok()?;
            let name = p.file_stem()?.to_string_lossy().to_string();
            Some((name.rsplit('-').next()?.to_string(), src))
        })
        .take(n)
        .collect()
}

#[test]
#[ignore]
fn own_heap_returns_dxc_memory_after_a_burst() {
    if free() < 3 << 30 {
        println!("skipped: under 3 GB free");
        return;
    }
    unsafe { std::env::set_var("BLACKBEBE_DXIL_CACHE", "0") };
    let own = !std::env::var_os("BLACKBEBE_DXC_OWN_HEAP").is_some_and(|v| v == "0");
    let srcs = largest(std::env::var("H92_N").ok().and_then(|v| v.parse().ok()).unwrap_or(6));
    assert!(!srcs.is_empty(), "no cached sources");
    bb_d3d12::dxc::WAIT_FULLY.with(|w| w.set(true));
    bb_d3d12::dxc::compile("RWByteAddressBuffer o : register(u0);\n[numthreads(1,1,1)] void main() { o.Store(0, 7u); }\n", "cs_6_6").expect("warm-up compile");
    std::thread::sleep(std::time::Duration::from_millis(200));
    let base = counters();
    let mut peak = (0u64, 0u64);
    let mb = |b: u64| b as f64 / (1 << 20) as f64;
    for (prof, src) in &srcs {
        let t = std::time::Instant::now();
        let r = bb_d3d12::dxc::compile(src, prof);
        let c = counters();
        peak = (peak.0.max(c.0), peak.1.max(c.1));
        println!("{prof}: {} bytes, {} in {:.1} s; working set {:.0} MB, private {:.0} MB after it", src.len(), if r.is_ok() { "compiled" } else { "failed" }, t.elapsed().as_secs_f64(), mb(c.0), mb(c.1));
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    let after = counters();
    let held = (after.0 as i64 - base.0 as i64, after.1 as i64 - base.1 as i64);
    use std::sync::atomic::Ordering::Relaxed;
    use bb_d3d12::dxc::ownheap::{COMPACTED, DESTROYED, LIVE_BLOCKS, PEAK_BYTES};
    println!(
        "{}: {} compiles; left in the process after the burst: working set {:+.0} MB, private {:+.0} MB (before {:.0}/{:.0} MB); dxc heap peak {:.0} MB, live blocks {}, heaps destroyed {}, compacted {}",
        if own { "own heap" } else { "process heap (before)" },
        srcs.len(),
        held.0 as f64 / (1 << 20) as f64,
        held.1 as f64 / (1 << 20) as f64,
        mb(base.0),
        mb(base.1),
        mb(PEAK_BYTES.load(Relaxed) as u64),
        LIVE_BLOCKS.load(Relaxed),
        DESTROYED.load(Relaxed),
        COMPACTED.load(Relaxed)
    );
    if own {
        assert_eq!(LIVE_BLOCKS.load(Relaxed), 0, "dxc gave back every block through its IMalloc");
        assert!(DESTROYED.load(Relaxed) >= 1, "the heap went back to Windows after the burst");
        assert!(PEAK_BYTES.load(Relaxed) > 1 << 20, "dxc's allocations went through the IMalloc");
        assert!(held.1 < 32 << 20, "under 32 MB private left after the burst: {} MB", held.1 >> 20);
    }
}
