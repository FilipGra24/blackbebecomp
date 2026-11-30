
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

pub const PAIRS: usize = 256;
const SPANS_MAX: usize = 1 << 17;

static ENABLED: std::sync::OnceLock<AtomicBool> = std::sync::OnceLock::new();

fn enabled_flag() -> &'static AtomicBool {
    ENABLED.get_or_init(|| AtomicBool::new(std::env::var("BLACKBEBE_GPU_GAPS").map_or(true, |v| v != "0")))
}

pub fn enabled() -> bool {
    enabled_flag().load(Relaxed)
}

pub fn set_enabled(on: bool) {
    enabled_flag().store(on, Relaxed);
}

pub struct QueueStats {
    pub name: String,
    pub timed: AtomicU64,
    pub untimed: AtomicU64,
    pub busy_ns: AtomicU64,
    pub idle_ns: AtomicU64,
    pub gaps: AtomicU64,
    pub largest: Mutex<[u64; 3]>,
    pub cpu_ns: AtomicU64,
}

static QUEUES: Mutex<Vec<Arc<QueueStats>>> = Mutex::new(Vec::new());
static SPANS: Mutex<Vec<(i64, i64)>> = Mutex::new(Vec::new());
static SPANS_DROPPED: AtomicU64 = AtomicU64::new(0);
static FRAME_IDLE_US: AtomicU64 = AtomicU64::new(0);
static FRAME_BUSY_US: AtomicU64 = AtomicU64::new(0);

pub fn take_frame() -> (u64, u64) {
    (FRAME_IDLE_US.swap(0, Relaxed), FRAME_BUSY_US.swap(0, Relaxed))
}

fn qpc() -> i64 {
    let mut t = 0i64;
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut t) };
    t
}

fn qpc_hz() -> i64 {
    static HZ: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *HZ.get_or_init(|| {
        let mut f = 0i64;
        unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut f) };
        f.max(1)
    })
}

pub struct Stamps {
    queue: ID3D12CommandQueue,
    _heap: ID3D12QueryHeap,
    _readback: ID3D12Resource,
    _allocators: Vec<ID3D12CommandAllocator>,
    data: *const u64,
    begin: Vec<ID3D12CommandList>,
    end: Vec<ID3D12CommandList>,
    used_until: Vec<u64>,
    next: usize,
    pending: VecDeque<(usize, u64)>,
    tick_hz: u64,
    calibration: (u64, i64),
    calibrated_at: Instant,
    last_end: u64,
    stats: Arc<QueueStats>,
}

unsafe impl Send for Stamps {}

impl Stamps {
    pub fn new(name: &str, queue: &ID3D12CommandQueue, dev: &ID3D12Device) -> Option<Stamps> {
        if !enabled() {
            return None;
        }
        match Self::make(name, queue, dev) {
            Ok(s) => Some(s),
            Err(e) => {
                crate::warn(format_args!("GPU idle gaps: queue {name} not timed: {e}"));
                None
            }
        }
    }

    fn make(name: &str, queue: &ID3D12CommandQueue, dev: &ID3D12Device) -> Result<Stamps, String> {
        let e = |what: &'static str| move |err: windows::core::Error| format!("{what}: {err}");
        unsafe {
            let t = queue.GetDesc().Type;
            let heap_type = if t == D3D12_COMMAND_LIST_TYPE_COPY {
                let mut o3 = D3D12_FEATURE_DATA_D3D12_OPTIONS3::default();
                dev.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS3, &mut o3 as *mut _ as *mut _, std::mem::size_of_val(&o3) as u32).map_err(e("OPTIONS3"))?;
                if !o3.CopyQueueTimestampQueriesSupported.as_bool() {
                    return Err("copy queue timestamps not supported by this card".into());
                }
                D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP
            } else {
                D3D12_QUERY_HEAP_TYPE_TIMESTAMP
            };
            let tick_hz = queue.GetTimestampFrequency().map_err(e("GetTimestampFrequency"))?;
            let mut heap: Option<ID3D12QueryHeap> = None;
            dev.CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: heap_type, Count: (PAIRS * 2) as u32, NodeMask: 0 }, &mut heap).map_err(e("CreateQueryHeap"))?;
            let heap = heap.ok_or("no query heap")?;
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: (PAIRS * 2 * 8) as u64,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let mut readback: Option<ID3D12Resource> = None;
            dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut readback)
                .map_err(e("read-back buffer"))?;
            let readback = readback.ok_or("no read-back buffer")?;
            let mut p: *mut std::ffi::c_void = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut p)).map_err(e("Map"))?;
            std::ptr::write_bytes(p as *mut u8, 0, PAIRS * 2 * 8);
            let mut allocators = Vec::new();
            let mut lists = Vec::with_capacity(PAIRS * 2);
            let a: ID3D12CommandAllocator = dev.CreateCommandAllocator(t).map_err(e("CreateCommandAllocator"))?;
            for q in 0..(PAIRS * 2) as u32 {
                let l: ID3D12GraphicsCommandList = dev.CreateCommandList(0, t, &a, None).map_err(e("CreateCommandList"))?;
                l.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, q);
                l.ResolveQueryData(&heap, D3D12_QUERY_TYPE_TIMESTAMP, q, 1, &readback, q as u64 * 8);
                l.Close().map_err(e("Close"))?;
                lists.push(l.cast::<ID3D12CommandList>().map_err(e("cast"))?);
            }
            allocators.push(a);
            let (begin, end): (Vec<_>, Vec<_>) = lists.into_iter().enumerate().partition(|(i, _)| i % 2 == 0);
            let stats = Arc::new(QueueStats {
                name: name.to_owned(),
                timed: AtomicU64::new(0),
                untimed: AtomicU64::new(0),
                busy_ns: AtomicU64::new(0),
                idle_ns: AtomicU64::new(0),
                gaps: AtomicU64::new(0),
                largest: Mutex::new([0; 3]),
                cpu_ns: AtomicU64::new(0),
            });
            QUEUES.lock().unwrap().push(stats.clone());
            let mut s = Stamps {
                queue: queue.clone(),
                _heap: heap,
                _readback: readback,
                _allocators: allocators,
                data: p as *const u64,
                begin: begin.into_iter().map(|(_, l)| l).collect(),
                end: end.into_iter().map(|(_, l)| l).collect(),
                used_until: vec![0; PAIRS],
                next: 0,
                pending: VecDeque::new(),
                tick_hz: tick_hz.max(1),
                calibration: (0, 0),
                calibrated_at: Instant::now(),
                last_end: 0,
                stats,
            };
            s.calibrate();
            Ok(s)
        }
    }

    fn calibrate(&mut self) {
        let (mut g, mut c) = (0u64, 0u64);
        if unsafe { self.queue.GetClockCalibration(&mut g, &mut c) }.is_ok() {
            self.calibration = (g, c as i64);
        }
        self.calibrated_at = Instant::now();
    }

    fn ticks_ns(&self, ticks: u64) -> u64 {
        (ticks as u128 * 1_000_000_000 / self.tick_hz as u128) as u64
    }

    fn to_qpc(&self, ticks: u64) -> i64 {
        let d = ticks as i128 - self.calibration.0 as i128;
        self.calibration.1 + (d * qpc_hz() as i128 / self.tick_hz as i128) as i64
    }

    pub fn harvest(&mut self, done: u64) {
        if done == u64::MAX {
            return;
        }
        if self.calibrated_at.elapsed().as_secs() >= 1 {
            self.calibrate();
        }
        let mut spans = Vec::new();
        while let Some(&(k, v)) = self.pending.front() {
            if v > done {
                break;
            }
            self.pending.pop_front();
            let (start, end) = unsafe { (self.data.add(2 * k).read_volatile(), self.data.add(2 * k + 1).read_volatile()) };
            if start == 0 || end < start {
                continue;
            }
            let busy = self.ticks_ns(end - start);
            self.stats.timed.fetch_add(1, Relaxed);
            self.stats.busy_ns.fetch_add(busy, Relaxed);
            FRAME_BUSY_US.fetch_add(busy / 1000, Relaxed);
            if self.last_end != 0 && start > self.last_end {
                let gap = self.ticks_ns(start - self.last_end);
                self.stats.idle_ns.fetch_add(gap, Relaxed);
                self.stats.gaps.fetch_add(1, Relaxed);
                FRAME_IDLE_US.fetch_add(gap / 1000, Relaxed);
                let mut l = self.stats.largest.lock().unwrap();
                if gap > l[2] {
                    l[2] = gap;
                    l.sort_unstable_by(|a, b| b.cmp(a));
                }
            }
            self.last_end = self.last_end.max(end);
            spans.push((self.to_qpc(start), self.to_qpc(end)));
        }
        if !spans.is_empty() {
            let mut s = SPANS.lock().unwrap();
            if s.len() + spans.len() <= SPANS_MAX {
                s.extend(spans);
            } else {
                SPANS_DROPPED.fetch_add(spans.len() as u64, Relaxed);
            }
        }
    }

    pub fn take(&mut self, done: u64) -> Option<usize> {
        let k = self.next;
        if self.used_until[k] > done {
            self.stats.untimed.fetch_add(1, Relaxed);
            return None;
        }
        self.next = (k + 1) % PAIRS;
        Some(k)
    }

    pub fn lists(&self, k: usize) -> (&ID3D12CommandList, &ID3D12CommandList) {
        (&self.begin[k], &self.end[k])
    }

    pub fn submitted(&mut self, k: usize, value: u64) {
        self.used_until[k] = value;
        self.pending.push_back((k, value));
    }

    pub fn add_cpu(&self, ns: u64) {
        self.stats.cpu_ns.fetch_add(ns, Relaxed);
    }
}

pub fn union_len(spans: &mut [(i64, i64)], from: i64, to: i64) -> i64 {
    spans.sort_unstable();
    let mut total = 0i64;
    let mut cur: Option<(i64, i64)> = None;
    for &(a, b) in spans.iter() {
        let (a, b) = (a.max(from), b.min(to));
        if b <= a {
            continue;
        }
        cur = match cur {
            Some((ca, cb)) if a <= cb => Some((ca, cb.max(b))),
            Some((ca, cb)) => {
                total += cb - ca;
                Some((a, b))
            }
            None => Some((a, b)),
        };
    }
    if let Some((a, b)) = cur {
        total += b - a;
    }
    total
}

pub fn report_text(frames: u64) -> String {
    static LAST: Mutex<Option<i64>> = Mutex::new(None);
    let now = qpc();
    let from = LAST.lock().unwrap().replace(now);
    let ms = |ns: u64| ns as f64 / 1e6;
    let mut parts = Vec::new();
    for q in QUEUES.lock().unwrap().iter() {
        let timed = q.timed.swap(0, Relaxed);
        let untimed = q.untimed.swap(0, Relaxed);
        let busy = q.busy_ns.swap(0, Relaxed);
        let idle = q.idle_ns.swap(0, Relaxed);
        let gaps = q.gaps.swap(0, Relaxed);
        let cpu = q.cpu_ns.swap(0, Relaxed);
        let largest = std::mem::take(&mut *q.largest.lock().unwrap());
        if timed + untimed == 0 {
            continue;
        }
        parts.push(format!(
            "{}: {timed} timed ({untimed} not), busy {:.0} ms, idle {:.0} ms in {gaps} gaps (largest {:.1}, {:.1}, {:.1} ms), timing {:.2} ms",
            q.name,
            ms(busy),
            ms(idle),
            ms(largest[0]),
            ms(largest[1]),
            ms(largest[2]),
            ms(cpu)
        ));
    }
    let mut spans = std::mem::take(&mut *SPANS.lock().unwrap());
    let dropped = SPANS_DROPPED.swap(0, Relaxed);
    let whole = match from {
        Some(from) if now > from => {
            let busy = union_len(&mut spans, from, now);
            let wall = now - from;
            let to_ms = |t: i64| t as f64 * 1000.0 / qpc_hz() as f64;
            format!(
                "all queues: GPU busy on some queue {:.0} ms of {:.0} ms wall, idle on every queue {:.0} ms ({:.0} %, {:.1} ms a frame){}",
                to_ms(busy),
                to_ms(wall),
                to_ms(wall - busy),
                100.0 * (wall - busy) as f64 / wall as f64,
                to_ms(wall - busy) / frames.max(1) as f64,
                if dropped > 0 { format!(" ({dropped} spans not kept)") } else { String::new() }
            )
        }
        _ => "all queues: from the next report on".to_owned(),
    };
    format!(
        "GPU idle gaps over the last {frames} frames: {}; {whole}",
        if parts.is_empty() { "no timed submissions".to_owned() } else { parts.join("; ") }
    )
}

pub fn report(frames: u64) {
    let text = report_text(frames);
    crate::report(format_args!("{text}"));
}

#[cfg(test)]
mod tests {
    use super::union_len;

    #[test]
    fn union_merges_and_clips() {
        let mut s = vec![(10, 20), (15, 30), (40, 50), (0, 5), (45, 60)];
        assert_eq!(union_len(&mut s, 0, 100), 5 + 20 + 20);
        assert_eq!(union_len(&mut s, 12, 48), 18 + 8);
        assert_eq!(union_len(&mut [], 0, 10), 0);
    }
}
