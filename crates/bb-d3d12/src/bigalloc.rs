
use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Mutex;

pub const BIG: usize = 1 << 20;
const DEPTH: usize = 6;

pub struct Tracking;

static LIVE: Mutex<Option<HashMap<usize, (usize, [usize; DEPTH])>>> = Mutex::new(None);

thread_local! {
    static INSIDE: Cell<bool> = const { Cell::new(false) };
    static PENDING: Cell<(i64, u32)> = const { Cell::new((0, 0)) };
}

static TOTAL: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

static SAMPLES: Mutex<Option<HashMap<[usize; 12], u64>>> = Mutex::new(None);

#[cold]
fn sample() {
    if INSIDE.try_with(|i| i.replace(true)).unwrap_or(true) {
        return;
    }
    let mut frames = [std::ptr::null_mut(); 12];
    unsafe { windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace(3, 12, frames.as_mut_ptr(), std::ptr::null_mut()) };
    if let Ok(mut g) = SAMPLES.lock() {
        *g.get_or_insert_with(HashMap::new).entry(frames.map(|f| f as usize)).or_insert(0) += 1;
    }
    let _ = INSIDE.try_with(|i| i.set(false));
}

#[inline]
fn count(delta: i64) {
    let _ = PENDING.try_with(|p| {
        let (b, n) = p.get();
        if n >= 1023 {
            TOTAL.fetch_add(b + delta, std::sync::atomic::Ordering::Relaxed);
            CALLS.fetch_add(n as u64 + 1, std::sync::atomic::Ordering::Relaxed);
            p.set((0, 0));
            sample();
        } else {
            p.set((b + delta, n + 1));
        }
    });
}

fn note(p: *mut u8, size: usize) {
    if p.is_null() || INSIDE.try_with(|i| i.replace(true)).unwrap_or(true) {
        return;
    }
    let mut frames = [std::ptr::null_mut(); DEPTH];
    unsafe { windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace(2, DEPTH as u32, frames.as_mut_ptr(), std::ptr::null_mut()) };
    if let Ok(mut g) = LIVE.lock() {
        g.get_or_insert_with(HashMap::new).insert(p as usize, (size, frames.map(|f| f as usize)));
    }
    let _ = INSIDE.try_with(|i| i.set(false));
}

fn forget(p: *mut u8) {
    if INSIDE.try_with(|i| i.replace(true)).unwrap_or(true) {
        return;
    }
    if let Ok(mut g) = LIVE.lock() {
        if let Some(m) = g.as_mut() {
            m.remove(&(p as usize));
        }
    }
    let _ = INSIDE.try_with(|i| i.set(false));
}

const SMALL_SHIFT: u32 = 12;
static SMALL: Mutex<Option<HashMap<usize, (usize, [usize; DEPTH])>>> = Mutex::new(None);

#[inline]
fn small_sampled(p: *mut u8) -> bool {
    ((p as usize >> 4) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - SMALL_SHIFT) == 0
}

#[cold]
fn note_small(p: *mut u8, size: usize) {
    if INSIDE.try_with(|i| i.replace(true)).unwrap_or(true) {
        return;
    }
    let mut frames = [std::ptr::null_mut(); DEPTH];
    unsafe { windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace(2, DEPTH as u32, frames.as_mut_ptr(), std::ptr::null_mut()) };
    if let Ok(mut g) = SMALL.lock() {
        g.get_or_insert_with(HashMap::new).insert(p as usize, (size, frames.map(|f| f as usize)));
    }
    let _ = INSIDE.try_with(|i| i.set(false));
}

#[cold]
fn forget_small(p: *mut u8) {
    if INSIDE.try_with(|i| i.replace(true)).unwrap_or(true) {
        return;
    }
    if let Ok(mut g) = SMALL.lock() {
        if let Some(m) = g.as_mut() {
            m.remove(&(p as usize));
        }
    }
    let _ = INSIDE.try_with(|i| i.set(false));
}

#[inline]
fn noted(p: *mut u8, size: usize) {
    if p.is_null() {
        return;
    }
    if size >= BIG {
        note(p, size);
    } else if small_sampled(p) {
        note_small(p, size);
    }
}

#[inline]
fn forgotten(p: *mut u8, size: usize) {
    if size >= BIG {
        forget(p);
    } else if small_sampled(p) {
        forget_small(p);
    }
}

fn small_holders() -> Vec<([usize; DEPTH], u64, u64)> {
    let snapshot: Vec<(usize, [usize; DEPTH])> = SMALL.lock().unwrap().as_ref().map(|m| m.values().copied().collect()).unwrap_or_default();
    let mut by: HashMap<[usize; DEPTH], (u64, u64)> = HashMap::new();
    for (size, stack) in &snapshot {
        let e = by.entry(*stack).or_insert((0, 0));
        e.0 += 1;
        e.1 += (*size as u64) << SMALL_SHIFT;
    }
    let mut top: Vec<_> = by.into_iter().map(|(s, (n, b))| (s, n, b)).collect();
    top.sort_by_key(|t| std::cmp::Reverse(t.2));
    top
}

const MIN_ALIGN: usize = 16;
const LEARN_ALWAYS: usize = 256 << 10;
static HEAP: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn heap() -> windows_sys::Win32::Foundation::HANDLE {
    use std::sync::atomic::Ordering::Relaxed;
    use windows_sys::Win32::System::Memory::{HeapCreate, HeapDestroy};
    let h = HEAP.load(Relaxed);
    if h != 0 {
        return h as _;
    }
    let n = unsafe { HeapCreate(0, 0, 0) } as usize;
    match HEAP.compare_exchange(0, n, Relaxed, Relaxed) {
        Ok(_) => {
            crate::wsmap::learn(n, crate::wsmap::Owner::RustHeap);
            n as _
        }
        Err(e) => {
            unsafe { HeapDestroy(n as _) };
            e as _
        }
    }
}

pub fn heap_handle() -> usize {
    HEAP.load(std::sync::atomic::Ordering::Relaxed)
}

#[inline]
fn learn_block(p: *mut u8, size: usize) {
    let sampled = if size >= LEARN_ALWAYS {
        true
    } else if size >= 4096 {
        ((p as usize >> 4) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58 == 0
    } else {
        small_sampled(p)
    };
    if sampled && !p.is_null() {
        crate::wsmap::learn(p as usize, crate::wsmap::Owner::RustHeap);
    }
}

unsafe fn heap_alloc(l: Layout, zero: bool) -> *mut u8 {
    use windows_sys::Win32::System::Memory::{HEAP_ZERO_MEMORY, HeapAlloc};
    let flags = if zero { HEAP_ZERO_MEMORY } else { 0 };
    let h = heap();
    if l.align() <= MIN_ALIGN {
        return unsafe { HeapAlloc(h, flags, l.size()) } as *mut u8;
    }
    let Some(total) = l.size().checked_add(l.align()) else { return std::ptr::null_mut() };
    let p = unsafe { HeapAlloc(h, flags, total) } as *mut u8;
    if p.is_null() {
        return p;
    }
    unsafe {
        let a = p.add(l.align() - (p as usize & (l.align() - 1)));
        (a as *mut *mut u8).sub(1).write(p);
        a
    }
}

unsafe fn heap_free(p: *mut u8, l: Layout) {
    use windows_sys::Win32::System::Memory::HeapFree;
    let base = if l.size() >= LEARN_ALWAYS { crate::wsmap::base_of(p as usize) } else { 0 };
    unsafe {
        if l.align() <= MIN_ALIGN {
            HeapFree(heap(), 0, p as _);
        } else {
            HeapFree(heap(), 0, (p as *mut *mut u8).sub(1).read() as _);
        }
    }
    if base != 0 {
        crate::wsmap::forget_if_released(base);
    }
}

unsafe impl GlobalAlloc for Tracking {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { heap_alloc(l, false) };
        count(l.size() as i64);
        noted(p, l.size());
        learn_block(p, l.size());
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = unsafe { heap_alloc(l, true) };
        count(l.size() as i64);
        noted(p, l.size());
        learn_block(p, l.size());
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        count(-(l.size() as i64));
        forgotten(p, l.size());
        unsafe { heap_free(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        use windows_sys::Win32::System::Memory::HeapReAlloc;
        forgotten(p, l.size());
        let q = if l.align() <= MIN_ALIGN {
            let base = if l.size() >= LEARN_ALWAYS { crate::wsmap::base_of(p as usize) } else { 0 };
            let q = unsafe { HeapReAlloc(heap(), 0, p as _, new) } as *mut u8;
            if !q.is_null() && q != p && base != 0 {
                crate::wsmap::forget_if_released(base);
            }
            q
        } else {
            unsafe {
                let nl = Layout::from_size_align_unchecked(new, l.align());
                let q = heap_alloc(nl, false);
                if !q.is_null() {
                    std::ptr::copy_nonoverlapping(p, q, l.size().min(new));
                    heap_free(p, l);
                }
                q
            }
        };
        if !q.is_null() {
            count(new as i64 - l.size() as i64);
        }
        if q.is_null() {
            noted(p, l.size());
        } else {
            noted(q, new);
            learn_block(q, new);
        }
        q
    }
}

pub fn live() -> (usize, u64) {
    let g = LIVE.lock().unwrap();
    g.as_ref().map_or((0, 0), |m| (m.len(), m.values().map(|v| v.0 as u64).sum()))
}

fn own_base() -> usize {
    let mut module = std::ptr::null_mut();
    unsafe { windows_sys::Win32::System::LibraryLoader::GetModuleHandleExW(0x4 | 0x2, own_base as *const u16, &mut module) };
    module as usize
}

pub fn report(n: u64) {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *OFF.get_or_init(|| std::env::var_os("BLACKBEBE_BIG_ALLOCS").is_some_and(|v| v == "0")) {
        return;
    }
    let snapshot: Vec<(usize, [usize; DEPTH])> = {
        let g = LIVE.lock().unwrap();
        g.as_ref().map(|m| m.values().copied().collect()).unwrap_or_default()
    };
    let (all, calls) = (TOTAL.load(std::sync::atomic::Ordering::Relaxed), CALLS.load(std::sync::atomic::Ordering::Relaxed));
    crate::warn(format_args!("this layer's heap at frame {n}: {:.2} GB live in all its allocations ({calls} allocation calls so far)", all as f64 / (1u64 << 30) as f64));
    let samples: Vec<([usize; 12], u64)> = SAMPLES.lock().unwrap().take().map(|m| m.into_iter().collect()).unwrap_or_default();
    if !samples.is_empty() {
        let base = own_base();
        let all: u64 = samples.iter().map(|s| s.1).sum();
        let mut top = samples;
        top.sort_by_key(|s| std::cmp::Reverse(s.1));
        let mut text = format!("allocator calls since the last report: {} sampled (1 in 1,024); core base {base:#x}; top callers (share, return addresses as core+offset):", all);
        for (stack, k) in top.iter().take(10) {
            let names: Vec<String> = stack.iter().filter(|a| **a != 0).map(|a| if *a >= base && *a < base + (64 << 20) { format!("+{:#x}", a - base) } else { format!("{a:#x}") }).collect();
            text += &format!(" [{:.1} %: {}]", *k as f64 * 100.0 / all as f64, names.join(" "));
        }
        crate::warn(format_args!("{text}"));
    }
    let small = small_holders();
    if !small.is_empty() {
        let base = own_base();
        let est: u64 = small.iter().map(|t| t.2).sum();
        let mut text = format!("small allocations at frame {n}: about {:.2} GB live (sampled by address, 1 in 4,096); core base {base:#x}; top holders (sampled blocks, estimated GB, return addresses as core+offset):", est as f64 / (1u64 << 30) as f64);
        for (stack, count, bytes) in small.iter().take(8) {
            let names: Vec<String> = stack.iter().filter(|a| **a != 0).map(|a| if *a >= base && *a < base + (64 << 20) { format!("+{:#x}", a - base) } else { format!("{a:#x}") }).collect();
            text += &format!(" [{count} x, {:.3} GB: {}]", *bytes as f64 / (1u64 << 30) as f64, names.join(" "));
        }
        crate::warn(format_args!("{text}"));
    }
    if snapshot.is_empty() {
        return;
    }
    let mut by: HashMap<[usize; DEPTH], (u64, u64)> = HashMap::new();
    for (size, stack) in &snapshot {
        let e = by.entry(*stack).or_insert((0, 0));
        e.0 += 1;
        e.1 += *size as u64;
    }
    let mut top: Vec<_> = by.into_iter().collect();
    top.sort_by_key(|(_, v)| std::cmp::Reverse(v.1));
    let base = own_base();
    let total: u64 = snapshot.iter().map(|s| s.0 as u64).sum();
    let mut text = format!("large allocations at frame {n}: {} live, {:.2} GB; core base {base:#x}; top holders (count, GB, return addresses as core+offset):", snapshot.len(), total as f64 / (1u64 << 30) as f64);
    for (stack, (count, bytes)) in top.iter().take(6) {
        let names: Vec<String> = stack.iter().filter(|a| **a != 0).map(|a| if *a >= base && *a < base + (64 << 20) { format!("+{:#x}", a - base) } else { format!("{a:#x}") }).collect();
        text += &format!(" [{count} x, {:.2} GB: {}]", *bytes as f64 / (1u64 << 30) as f64, names.join(" "));
    }
    crate::warn(format_args!("{text}"));
}

#[cfg(test)]
mod tests {
    use std::alloc::{GlobalAlloc, Layout};

    #[test]
    fn a_large_zeroed_block_is_not_resident_until_written() {
        let ws = || {
            use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
            use windows::Win32::System::Threading::GetCurrentProcess;
            let mut pm = PROCESS_MEMORY_COUNTERS { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
            unsafe {
                let _ = K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pm, pm.cb);
            }
            pm.WorkingSetSize as i64
        };
        let t = super::Tracking;
        let l = Layout::from_size_align(256 << 20, 65536).unwrap();
        let before = ws();
        unsafe {
            let p = t.alloc_zeroed(l);
            assert!(!p.is_null() && p as usize % 65536 == 0);
            let made = ws();
            assert_eq!(p.add(100 << 20).read_volatile(), 0);
            println!("256 MB zeroed block: working set {:+.1} MB at allocation", (made - before) as f64 / 1048576.0);
            assert!(made - before < 16 << 20, "zeroed block resident at allocation: {} MB", (made - before) >> 20);
            t.dealloc(p, l);
        }
    }

    #[test]
    fn large_blocks_are_recorded_while_live() {
        let t = super::Tracking;
        let (n0, _) = super::live();
        let big = Layout::from_size_align(3 << 20, 16).unwrap();
        let small = Layout::from_size_align(4096, 16).unwrap();
        unsafe {
            let p = t.alloc(big);
            let q = t.alloc(small);
            assert!(super::LIVE.lock().unwrap().as_ref().unwrap().get(&(p as usize)).is_some_and(|r| r.0 == 3 << 20 && r.1[0] != 0));
            assert!(super::LIVE.lock().unwrap().as_ref().unwrap().get(&(q as usize)).is_none());
            let p2 = t.realloc(p, big, 5 << 20);
            assert!(super::LIVE.lock().unwrap().as_ref().unwrap().get(&(p2 as usize)).is_some_and(|r| r.0 == 5 << 20));
            t.dealloc(p2, Layout::from_size_align(5 << 20, 16).unwrap());
            t.dealloc(q, small);
            assert!(super::LIVE.lock().unwrap().as_ref().unwrap().get(&(p2 as usize)).is_none());
        }
        assert!(super::live().0 >= n0.saturating_sub(1));
        super::report(0);
    }

    #[test]
    fn small_blocks_sampled_by_address() {
        let t = super::Tracking;
        let l = Layout::from_size_align(256, 16).unwrap();
        unsafe {
            let ps: Vec<*mut u8> = (0..100_000).map(|_| t.alloc(l)).collect();
            let mine = |m: &std::collections::HashMap<usize, (usize, [usize; super::DEPTH])>| ps.iter().filter(|p| m.contains_key(&(**p as usize))).count();
            let want = ps.iter().filter(|p| super::small_sampled(**p)).count();
            let got = mine(super::SMALL.lock().unwrap().as_ref().unwrap());
            assert_eq!(got, want);
            let est = got as f64 * 256.0 * 4096.0;
            println!("sampled {got} of 100000 blocks: estimate {:.1} MB of 25.6 MB", est / 1e6);
            assert!(want > 5 && (est / 25.6e6 - 1.0).abs() < 0.6, "estimate {est}");
            for p in &ps {
                t.dealloc(*p, l);
            }
            assert_eq!(mine(super::SMALL.lock().unwrap().as_ref().unwrap()), 0);
        }
    }
}
