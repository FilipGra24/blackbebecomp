
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

static LOW: AtomicBool = AtomicBool::new(false);
static AVAIL: AtomicU64 = AtomicU64::new(u64::MAX);
pub static GUARD_ON: AtomicU64 = AtomicU64::new(0);
pub static COMPILES_HELD: AtomicU64 = AtomicU64::new(0);
pub static RESIDENT_HELD: AtomicU64 = AtomicU64::new(0);

const LEAN_BELOW: u64 = 4 << 30;
const LEAN_COMPILES: usize = 1;
const HYSTERESIS: u64 = 512 << 20;

pub fn line() -> u64 {
    static L: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *L.get_or_init(|| std::env::var("BLACKBEBE_LOW_MEMORY_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(1536) << 20)
}

pub fn low() -> bool {
    LOW.load(Relaxed)
}

pub fn compiles_allowed(max: usize) -> usize {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("BLACKBEBE_COMPILE_LIMITS").is_some_and(|v| v == "1")) {
        return max;
    }
    allowed_for(max, low(), AVAIL.load(Relaxed))
}

pub fn allowed_for(max: usize, low: bool, avail: u64) -> usize {
    if low {
        0
    } else if avail < LEAN_BELOW {
        max.min(LEAN_COMPILES)
    } else {
        max
    }
}

pub fn next_state(was_low: bool, avail: u64, line: u64) -> bool {
    if line == 0 {
        false
    } else if was_low {
        avail < line + HYSTERESIS
    } else {
        avail < line
    }
}

fn avail_phys() -> Option<(u64, u32, u64, u64)> {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut m = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    unsafe { GlobalMemoryStatusEx(&mut m) }.ok()?;
    Some((m.ullAvailPhys, m.dwMemoryLoad, m.ullTotalPageFile - m.ullAvailPageFile, m.ullTotalPageFile))
}

fn look() -> Option<(u64, u32, u64, u64)> {
    let got = avail_phys()?;
    AVAIL.store(got.0, Relaxed);
    let was = LOW.load(Relaxed);
    let now = next_state(was, got.0, line());
    if now != was {
        LOW.store(now, Relaxed);
        if now {
            GUARD_ON.fetch_add(1, Relaxed);
        }
        crate::warn(format_args!(
            "low-memory guard {} at frame {}: {:.2} GB available (line {:.2} GB, BLACKBEBE_LOW_MEMORY_MB): {}; compiles held so far {}, resident copies not made so far {}",
            if now { "ON" } else { "off" },
            crate::present::PRESENTS.load(Relaxed),
            got.0 as f64 / (1u64 << 30) as f64,
            line() as f64 / (1u64 << 30) as f64,
            if now { "new compiles and new resident copies wait (draws go on through the ring)" } else { "compiles and resident copies go on" },
            COMPILES_HELD.load(Relaxed),
            RESIDENT_HELD.load(Relaxed)
        ));
    }
    Some(got)
}

fn process() -> (u64, u64, u64) {
    use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut pm = PROCESS_MEMORY_COUNTERS_EX { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
    unsafe {
        let _ = K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pm as *mut _ as *mut PROCESS_MEMORY_COUNTERS, pm.cb);
    }
    (pm.WorkingSetSize as u64, pm.PeakWorkingSetSize as u64, pm.PrivateUsage as u64)
}

fn file_path() -> Option<std::path::PathBuf> {
    if let Some(p) = std::env::var_os("BLACKBEBE_MEM_LOG") {
        return Some(p.into());
    }
    std::env::var_os("BLACKBEBE_RUNS_DIR").map(|d| std::path::PathBuf::from(d).join("memory-samples.txt"))
}

pub const HEADER: &str = "seconds frame avail_mb load_pct pc_commit_mb pc_commit_limit_mb ws_mb peak_ws_mb private_mb card_sysmem_mb card_local_mb ring_held_mb ring_high_mb ring_chunks ring_mb_per_s ring_forced resident_mb dxc_running dxc_waiting guard";

pub fn start() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Relaxed) || std::env::var_os("BLACKBEBE_MEM_SAMPLER").is_some_and(|v| v == "0") {
        return;
    }
    let _ = std::thread::Builder::new().name("blackbebe memory sampler".into()).spawn(run);
    if file_path().is_some() || std::env::var_os("BLACKBEBE_WS_WALK_SECS").is_some() {
        crate::wsmap::start(std::time::Instant::now());
    }
}

fn run() {
    use std::io::Write;
    let mut out = file_path().and_then(|p| std::fs::File::create(&p).ok()).map(std::io::BufWriter::new);
    if let Some(o) = out.as_mut() {
        let _ = writeln!(o, "{HEADER} {}", crate::wsmap::header());
        let _ = o.flush();
    }
    let started = std::time::Instant::now();
    let mut adapter = None;
    let mut tick = 0u64;
    let mut handed = crate::ring::HANDED.load(Relaxed);
    let mb = |b: u64| b >> 20;
    loop {
        let sys = look();
        if tick % 4 == 0 {
            if let Some(o) = out.as_mut() {
                let (ws, peak, private) = process();
                let (mut sysmem, mut local) = (0u64, 0u64);
                if adapter.is_none() {
                    adapter = crate::overlay::adapter();
                }
                if let Some(a) = adapter.as_ref() {
                    use windows::Win32::Graphics::Dxgi::{DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO};
                    let mut m = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                    unsafe {
                        if a.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut m).is_ok() {
                            sysmem = m.CurrentUsage;
                        }
                        if a.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut m).is_ok() {
                            local = m.CurrentUsage;
                        }
                    }
                }
                let h = crate::ring::HANDED.load(Relaxed);
                let (avail, load, commit, limit) = sys.unwrap_or_default();
                let (running, waiting) = crate::dxc::turns();
                let _ = writeln!(
                    o,
                    "{:.1} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {}",
                    started.elapsed().as_secs_f64(),
                    crate::present::PRESENTS.load(Relaxed),
                    mb(avail),
                    load,
                    mb(commit),
                    mb(limit),
                    mb(ws),
                    mb(peak),
                    mb(private),
                    mb(sysmem),
                    mb(local),
                    mb(crate::ring::HELD.load(Relaxed)),
                    mb(crate::ring::HIGH.load(Relaxed)),
                    crate::ring::CHUNKS.load(Relaxed),
                    mb(h.saturating_sub(handed)),
                    crate::ring::FORCED.load(Relaxed),
                    mb(crate::draw::RESIDENT_BYTES.load(Relaxed)),
                    running,
                    waiting,
                    u8::from(low()),
                    crate::wsmap::columns(crate::wsmap::last().as_ref())
                );
                let _ = o.flush();
                handed = h;
            }
        }
        tick += 1;
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const GB: u64 = 1 << 30;

    #[test]
    fn guard_turns_on_under_the_line_and_off_past_the_margin() {
        let line = 1536 << 20;
        assert!(!next_state(false, 2 * GB, line));
        assert!(next_state(false, GB, line), "under 1.5 GB: on");
        assert!(next_state(true, line + (100 << 20), line), "just over the line: still on (margin)");
        assert!(!next_state(true, line + HYSTERESIS, line), "past the margin: off");
        assert!(!next_state(false, 0, 0), "line 0: never on");
    }

    #[test]
    fn compiles_wait_while_low_and_narrow_when_lean() {
        assert_eq!(allowed_for(8, true, 10 * GB), 0);
        assert_eq!(allowed_for(8, false, 3 * GB), LEAN_COMPILES);
        assert_eq!(allowed_for(1, false, 3 * GB), 1);
        assert_eq!(allowed_for(8, false, 10 * GB), 8);
    }

    #[test]
    fn the_sampler_reads_the_pc() {
        let (avail, load, commit, limit) = avail_phys().expect("GlobalMemoryStatusEx");
        assert!(avail > 0 && load <= 100 && commit <= limit);
        let (ws, peak, private) = process();
        assert!(ws > 0 && peak >= ws && private > 0);
    }
}
