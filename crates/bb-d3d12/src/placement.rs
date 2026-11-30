
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum What {
    TitlePlacedX = 0,
    TitlePlacedX1,
    TitleCommitted,
    PcForTitle,
    PcResidentCopy,
    PcMirror,
    PcHeapOverTitle,
    PcPlacedOverTitle,
    PcOther,
}

pub const KINDS: usize = 9;
const NAMES: [&str; KINDS] = [
    "title CreatePlacedResourceX",
    "title CreatePlacedResourceX1",
    "title CreateCommittedResource*",
    "PC resources for title resources",
    "PC resident copies (upload heap)",
    "PC mirror resources",
    "PC heaps opened over title memory",
    "PC placed buffers over title memory",
    "PC other",
];
const SHORT: [&str; KINDS] = ["placedX", "placedX1", "committed", "pcTitle", "pcResident", "pcMirror", "pcHeapOver", "pcPlacedOver", "pcOther"];

static N: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static NS: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static BYTES: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static FAILED: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static TOTAL_N: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static TOTAL_BYTES: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static FRAME_N: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static FRAME_NS: AtomicU64 = AtomicU64::new(0);
static FRAME_BYTES: AtomicU64 = AtomicU64::new(0);

pub fn count(what: What, ns: u64, bytes: u64, ok: bool) {
    let k = what as usize;
    N[k].fetch_add(1, Relaxed);
    NS[k].fetch_add(ns, Relaxed);
    BYTES[k].fetch_add(bytes, Relaxed);
    TOTAL_N[k].fetch_add(1, Relaxed);
    TOTAL_BYTES[k].fetch_add(bytes, Relaxed);
    FRAME_N[k].fetch_add(1, Relaxed);
    FRAME_NS.fetch_add(ns, Relaxed);
    FRAME_BYTES.fetch_add(bytes, Relaxed);
    if !ok {
        FAILED[k].fetch_add(1, Relaxed);
    }
}

pub struct Timed {
    what: What,
    at: Instant,
    pub bytes: u64,
    pub failed: bool,
}

pub fn timed(what: What) -> Timed {
    Timed { what, at: Instant::now(), bytes: 0, failed: false }
}

impl Drop for Timed {
    fn drop(&mut self) {
        count(self.what, self.at.elapsed().as_nanos() as u64, self.bytes, !self.failed);
    }
}

pub fn time<T>(what: What, bytes: u64, f: impl FnOnce() -> windows::core::Result<T>) -> windows::core::Result<T> {
    let at = Instant::now();
    let r = f();
    count(what, at.elapsed().as_nanos() as u64, bytes, r.is_ok());
    r
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FrameRow {
    pub frame: u64,
    pub n: [u64; KINDS],
    pub ns: u64,
    pub bytes: u64,
    pub gpu_idle_us: u64,
    pub gpu_busy_us: u64,
}

pub const RING: usize = 64;
static ROWS: Mutex<Option<std::collections::VecDeque<FrameRow>>> = Mutex::new(None);

pub fn presented(n: u64) {
    let mut row = FrameRow { frame: n, ..Default::default() };
    for (k, c) in FRAME_N.iter().enumerate() {
        row.n[k] = c.swap(0, Relaxed);
    }
    row.ns = FRAME_NS.swap(0, Relaxed);
    row.bytes = FRAME_BYTES.swap(0, Relaxed);
    (row.gpu_idle_us, row.gpu_busy_us) = crate::gpugaps::take_frame();
    let mut g = ROWS.lock().unwrap();
    let rows = g.get_or_insert_with(|| std::collections::VecDeque::with_capacity(RING));
    if rows.len() == RING {
        rows.pop_front();
    }
    rows.push_back(row);
    if crate::framenotes::on() {
        let lines: Vec<String> = rows.iter().map(row_text).collect();
        drop(g);
        crate::framenotes::note(format!("placement and GPU idle, the last {} frames (H84; GPU idle/busy = queue time harvested in that frame, all queues summed):", lines.len()));
        for l in lines {
            crate::framenotes::note(l);
        }
    }
}

fn row_text(r: &FrameRow) -> String {
    let made: Vec<String> = (0..KINDS).filter(|k| r.n[*k] > 0).map(|k| format!("{} {}", SHORT[k], r.n[k])).collect();
    format!(
        "placement frame {}: {} in {:.3} ms, {:.1} MB; GPU idle {:.2} ms, busy {:.2} ms",
        r.frame,
        if made.is_empty() { "nothing made".to_owned() } else { made.join(", ") },
        r.ns as f64 / 1e6,
        r.bytes as f64 / 1048576.0,
        r.gpu_idle_us as f64 / 1000.0,
        r.gpu_busy_us as f64 / 1000.0
    )
}

pub fn rows() -> Vec<FrameRow> {
    ROWS.lock().unwrap().as_ref().map(|r| r.iter().copied().collect()).unwrap_or_default()
}

pub fn video_memory() -> Option<([u64; 3], [u64; 3])> {
    use windows::Win32::Graphics::Dxgi::{DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3};
    static ADAPTER: std::sync::OnceLock<Option<IDXGIAdapter3>> = std::sync::OnceLock::new();
    let a = ADAPTER.get_or_init(crate::overlay::adapter).as_ref()?;
    let (mut l, mut nl) = (DXGI_QUERY_VIDEO_MEMORY_INFO::default(), DXGI_QUERY_VIDEO_MEMORY_INFO::default());
    unsafe {
        a.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut l).ok()?;
        a.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut nl).ok()?;
    }
    Some(([l.CurrentUsage, l.Budget, l.CurrentReservation], [nl.CurrentUsage, nl.Budget, nl.CurrentReservation]))
}

pub fn report_text(frames: u64, video: Option<([u64; 3], [u64; 3])>) -> String {
    let mut parts = Vec::new();
    let mut total_ns = 0u64;
    for k in 0..KINDS {
        let n = N[k].swap(0, Relaxed);
        let ns = NS[k].swap(0, Relaxed);
        let b = BYTES[k].swap(0, Relaxed);
        let f = FAILED[k].swap(0, Relaxed);
        total_ns += ns;
        if n > 0 {
            let failed = if f > 0 { format!(", {f} failed") } else { String::new() };
            parts.push(format!("{} {n} in {:.1} ms, {:.0} MB{failed}", NAMES[k], ns as f64 / 1e6, b as f64 / 1048576.0));
        }
    }
    let gb = |b: u64| b as f64 / (1u64 << 30) as f64;
    let mem = match video {
        Some((l, nl)) => format!(
            "card memory {:.2} of {:.2} GB budget (reserved {:.2}), system memory used for the card {:.2} of {:.2} GB budget",
            gb(l[0]),
            gb(l[1]),
            gb(l[2]),
            gb(nl[0]),
            gb(nl[1])
        ),
        None => "card memory not known (no adapter)".to_owned(),
    };
    let totals: Vec<String> = (0..KINDS)
        .filter(|k| TOTAL_N[*k].load(Relaxed) > 0)
        .map(|k| format!("{} {} ({:.0} MB)", SHORT[k], TOTAL_N[k].load(Relaxed), TOTAL_BYTES[k].load(Relaxed) as f64 / 1048576.0))
        .collect();
    format!(
        "placement over the last {frames} frames: {} ({:.1} ms, {:.3} ms a frame); title residency calls (MakeResident, Evict, EnqueueMakeResident, SetResidencyPriority): none (not provided: a call stops the run); {mem}; run totals: {}",
        if parts.is_empty() { "nothing made".to_owned() } else { parts.join("; ") },
        total_ns as f64 / 1e6,
        total_ns as f64 / 1e6 / frames.max(1) as f64,
        if totals.is_empty() { "none".to_owned() } else { totals.join(", ") }
    )
}

pub fn report(frames: u64) {
    let text = report_text(frames, video_memory());
    crate::report(format_args!("{text}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_by_kind_and_ring() {
        count(What::TitlePlacedX, 2_000, 0, true);
        count(What::PcResidentCopy, 1_000_000, 4 << 20, true);
        {
            let mut t = timed(What::PcForTitle);
            t.bytes = 1 << 20;
            t.failed = true;
        }
        presented(7);
        let r = rows().into_iter().find(|r| r.frame == 7).unwrap();
        assert_eq!(r.n[What::TitlePlacedX as usize], 1);
        assert_eq!(r.n[What::PcResidentCopy as usize], 1);
        assert_eq!(r.n[What::PcForTitle as usize], 1);
        assert_eq!(r.bytes, 5 << 20);
        let text = report_text(300, Some(([1 << 30, 8 << 30, 0], [1 << 29, 16 << 30, 0])));
        assert!(text.contains("title CreatePlacedResourceX 1 in"), "{text}");
        assert!(text.contains("PC resources for title resources 1 in") && text.contains("1 failed"), "{text}");
        assert!(text.contains("card memory 1.00 of 8.00 GB"), "{text}");
        assert!(!report_text(300, None).contains("title CreatePlacedResourceX 1 in"));
    }

    #[test]
    fn a_counted_creation_costs_well_under_a_microsecond() {
        const N: u32 = 200_000;
        let t = Instant::now();
        for _ in 0..N {
            let _g = timed(What::PcOther);
        }
        let ns = t.elapsed().as_nanos() as f64 / N as f64;
        println!("placement: {ns:.1} ns a counted creation");
        let _ = report_text(1, None);
        assert!(ns < 1000.0, "{ns} ns");
    }
}
