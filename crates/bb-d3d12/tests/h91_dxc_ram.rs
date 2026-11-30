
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

fn peak_during(f: impl FnOnce() + Send) -> (u64, u64, f64) {
    let base = counters();
    let done = std::sync::atomic::AtomicBool::new(false);
    let t = std::time::Instant::now();
    let peak = std::thread::scope(|s| {
        let h = s.spawn(|| {
            let mut p = (0u64, 0u64);
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                let c = counters();
                p = (p.0.max(c.0.saturating_sub(base.0)), p.1.max(c.1.saturating_sub(base.1)));
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            p
        });
        f();
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        h.join().unwrap()
    });
    (peak.0, peak.1, t.elapsed().as_secs_f64())
}

#[test]
#[ignore]
fn one_compile_costs() {
    if free() < 3 << 30 {
        println!("skipped: under 3 GB free");
        return;
    }
    unsafe { std::env::set_var("BLACKBEBE_DXIL_CACHE", "0") };
    let srcs = largest(3);
    assert!(!srcs.is_empty(), "no cached sources");
    let mb = |b: u64| b as f64 / 1048576.0;
    let (prof, src) = &srcs[0];
    let (ws, private, s) = peak_during(|| {
        bb_d3d12::dxc::WAIT_FULLY.with(|w| w.set(true));
        bb_d3d12::dxc::compile(src, prof).unwrap();
    });
    println!("one {prof} compile of {} lines ({:.2} MB of HLSL): peak working set +{:.0} MB, private +{:.0} MB, {s:.1} s", src.lines().count(), mb(src.len() as u64), mb(ws), mb(private));
    if srcs.len() >= 3 {
        let (ws, private, s) = peak_during(|| {
            std::thread::scope(|sc| {
                for (prof, src) in &srcs[1..3] {
                    sc.spawn(move || {
                        bb_d3d12::dxc::WAIT_FULLY.with(|w| w.set(true));
                        bb_d3d12::dxc::compile(src, prof).unwrap()
                    });
                }
            });
        });
        println!("two compiles at once: peak working set +{:.0} MB, private +{:.0} MB, {s:.1} s", mb(ws), mb(private));
    }
}
