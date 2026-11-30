
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

pub const CHUNK: u64 = 32 << 20;
pub const REUSE_PRESENTS: u64 = 16;
pub const IDLE_PRESENTS: u64 = 60;
pub const KEEP_FREE: usize = 2;
pub const MAX_ONE: u64 = 256 << 20;

pub static HELD: AtomicU64 = AtomicU64::new(0);
pub static HIGH: AtomicU64 = AtomicU64::new(0);
pub static CHUNKS: AtomicU64 = AtomicU64::new(0);
pub static HANDED: AtomicU64 = AtomicU64::new(0);
pub static FORCED: AtomicU64 = AtomicU64::new(0);
pub static RELEASED: AtomicU64 = AtomicU64::new(0);
pub static ANON: AtomicU64 = AtomicU64::new(0);
pub static REUSED: AtomicU64 = AtomicU64::new(0);
pub static LOST: AtomicU64 = AtomicU64::new(0);

pub fn cap() -> u64 {
    static C: OnceLock<u64> = OnceLock::new();
    *C.get_or_init(|| std::env::var("BLACKBEBE_RING_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).filter(|m| (64..=4096).contains(m)).unwrap_or(1024) << 20)
}

thread_local! {
    static USER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub struct Recording(usize);

pub fn recording(key: usize) -> Recording {
    Recording(USER.with(|u| u.replace(key)))
}

impl Drop for Recording {
    fn drop(&mut self) {
        USER.with(|u| u.set(self.0));
    }
}

pub fn user() -> Option<usize> {
    let k = USER.with(|u| u.get());
    (k != 0).then_some(k)
}

pub struct Ticket {
    at: OnceLock<(Option<windows::Win32::Graphics::Direct3D12::ID3D12Fence>, u64)>,
    done: AtomicBool,
}

unsafe impl Send for Ticket {}
unsafe impl Sync for Ticket {}

impl Ticket {
    pub fn new() -> Arc<Ticket> {
        Arc::new(Ticket { at: OnceLock::new(), done: AtomicBool::new(false) })
    }

    pub fn set(&self, fence: &windows::Win32::Graphics::Direct3D12::ID3D12Fence, value: u64) {
        let _ = self.at.set((Some(fence.clone()), value));
    }

    pub fn finish(&self) {
        self.done.store(true, Relaxed);
    }

    pub fn is_done(&self) -> bool {
        if self.done.load(Relaxed) {
            return true;
        }
        let Some((f, v)) = self.at.get() else { return false };
        let ok = f.as_ref().is_none_or(|f| unsafe { f.GetCompletedValue() } >= *v);
        if ok {
            self.done.store(true, Relaxed);
        }
        ok
    }
}

struct Slot<T> {
    item: T,
    size: u64,
    last: u64,
    era: u64,
    holders: u32,
    tickets: Vec<Arc<Ticket>>,
    anon: Option<u64>,
}

pub struct Policy<T> {
    slots: Vec<Option<Slot<T>>>,
    cur: Option<usize>,
    at: u64,
    retired: VecDeque<usize>,
    free: Vec<usize>,
    lists: HashMap<usize, Vec<(usize, u64, bool)>>,
    held: u64,
    cap: u64,
    pub handed: u64,
    pub forced: u64,
    pub released: u64,
    pub reused: u64,
    pub anon: u64,
    pub lost: u64,
    pub high: u64,
}

impl<T> Policy<T> {
    pub fn new(cap: u64) -> Self {
        Policy { slots: Vec::new(), cur: None, at: 0, retired: VecDeque::new(), free: Vec::new(), lists: HashMap::new(), held: 0, cap, handed: 0, forced: 0, released: 0, reused: 0, anon: 0, lost: 0, high: 0 }
    }

    pub fn held(&self) -> u64 {
        self.held
    }

    pub fn chunks(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    pub fn item(&self, id: usize) -> &T {
        &self.slots[id].as_ref().unwrap().item
    }

    pub fn era(&self, id: usize) -> u64 {
        self.slots[id].as_ref().unwrap().era
    }

    pub fn items(&self) -> impl Iterator<Item = &T> {
        self.slots.iter().flatten().map(|s| &s.item)
    }

    pub fn holding_lists(&self) -> usize {
        self.lists.len()
    }

    fn mark(&mut self, c: usize, now: u64, user: Option<usize>) {
        let s = self.slots[c].as_mut().unwrap();
        s.last = now;
        match user {
            Some(k) => {
                let era = s.era;
                let v = self.lists.entry(k).or_default();
                match v.iter_mut().find(|e| e.0 == c && e.1 == era) {
                    Some(e) if e.2 => {}
                    Some(e) => {
                        e.2 = true;
                        s.holders += 1;
                    }
                    None => {
                        v.push((c, era, true));
                        s.holders += 1;
                    }
                }
            }
            None => {
                s.anon = Some(now);
                self.anon += 1;
            }
        }
    }

    fn reusable(&mut self, c: usize, now: u64) -> bool {
        let s = self.slots[c].as_mut().unwrap();
        if s.holders > 0 || s.anon.is_some_and(|a| now < a + REUSE_PRESENTS) {
            return false;
        }
        s.tickets.retain(|t| !t.is_done());
        s.tickets.is_empty()
    }

    pub fn alloc(&mut self, len: u64, align: u64, now: u64, user: Option<usize>, make: &mut dyn FnMut(u64) -> Option<T>) -> Option<(usize, u64)> {
        if len > MAX_ONE {
            return None;
        }
        if let Some(c) = self.cur {
            let size = self.slots[c].as_ref().unwrap().size;
            let off = self.at.next_multiple_of(align);
            if off + len <= size {
                self.at = off + len;
                self.mark(c, now, user);
                self.handed += len;
                return Some((c, off));
            }
            self.retired.push_back(c);
            self.cur = None;
        }
        let mut k = 0;
        while k < self.retired.len() {
            let c = self.retired[k];
            if self.reusable(c, now) {
                self.retired.remove(k);
                self.free.push(c);
            } else {
                k += 1;
            }
        }
        self.release_idle(now);
        let pick = self
            .free
            .iter()
            .enumerate()
            .filter(|(_, c)| self.slots[**c].as_ref().unwrap().size >= len)
            .min_by_key(|(_, c)| {
                let s = self.slots[**c].as_ref().unwrap();
                (s.size, std::cmp::Reverse(s.last))
            })
            .map(|(k, _)| k);
        let c = match pick {
            Some(k) => {
                self.reused += 1;
                self.free.swap_remove(k)
            }
            None => {
                let size = len.next_multiple_of(65536).max(CHUNK);
                let made = if self.held + size <= self.cap { make(size) } else { None };
                match made {
                    Some(item) => {
                        self.held += size;
                        self.high = self.high.max(self.held);
                        let slot = Some(Slot { item, size, last: now, era: 0, holders: 0, tickets: Vec::new(), anon: None });
                        match self.slots.iter().position(|s| s.is_none()) {
                            Some(k) => {
                                self.slots[k] = slot;
                                k
                            }
                            None => {
                                self.slots.push(slot);
                                self.slots.len() - 1
                            }
                        }
                    }
                    None => {
                        let k = self.retired.iter().position(|&c| self.slots[c].as_ref().unwrap().size >= len)?;
                        self.forced += 1;
                        self.retired.remove(k).unwrap()
                    }
                }
            }
        };
        let s = self.slots[c].as_mut().unwrap();
        s.era += 1;
        s.holders = 0;
        s.tickets.clear();
        s.anon = None;
        self.mark(c, now, user);
        self.cur = Some(c);
        self.at = len;
        self.handed += len;
        Some((c, 0))
    }

    pub fn touch(&mut self, c: usize, era: u64, now: u64, user: Option<usize>) -> bool {
        if !self.slots.get(c).and_then(|s| s.as_ref()).is_some_and(|s| s.era == era) {
            return false;
        }
        if let Some(k) = self.free.iter().position(|&f| f == c) {
            self.free.swap_remove(k);
            self.retired.push_back(c);
        }
        self.mark(c, now, user);
        true
    }

    pub fn release_list(&mut self, key: usize) {
        for (c, era, holding) in self.lists.remove(&key).unwrap_or_default() {
            if let Some(s) = self.slots.get_mut(c).and_then(|s| s.as_mut()) {
                if holding && s.era == era {
                    s.holders = s.holders.saturating_sub(1);
                }
            }
        }
    }

    pub fn submit(&mut self, keys: &[usize], t: &Arc<Ticket>) -> bool {
        let mut any = false;
        for k in keys {
            let Some(v) = self.lists.get_mut(k) else { continue };
            for e in v.iter_mut() {
                let c = e.0;
                let Some(s) = self.slots.get_mut(c).and_then(|s| s.as_mut()) else {
                    self.lost += 1;
                    continue;
                };
                if s.era != e.1 {
                    self.lost += 1;
                    e.2 = false;
                    continue;
                }
                if !s.tickets.iter().any(|x| Arc::ptr_eq(x, t)) {
                    s.tickets.push(t.clone());
                    any = true;
                }
                if e.2 {
                    e.2 = false;
                    s.holders = s.holders.saturating_sub(1);
                }
                if let Some(f) = self.free.iter().position(|&f| f == c) {
                    self.free.swap_remove(f);
                    self.retired.push_back(c);
                }
            }
        }
        any
    }

    fn release_idle(&mut self, now: u64) {
        while self.free.len() > KEEP_FREE {
            let Some(k) = self.free.iter().enumerate().filter(|(_, c)| now >= self.slots[**c].as_ref().unwrap().last + IDLE_PRESENTS).min_by_key(|(_, c)| self.slots[**c].as_ref().unwrap().last).map(|(k, _)| k) else { break };
            let c = self.free.swap_remove(k);
            let s = self.slots[c].take().unwrap();
            self.held -= s.size;
            self.released += 1;
        }
    }
}

pub struct Chunk {
    pub res: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    pub cpu: usize,
    pub va: u64,
    pub size: u64,
}

#[derive(Clone)]
pub struct At {
    pub res: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    pub off: u64,
    pub cpu: usize,
    pub va: u64,
    pub chunk: usize,
    pub era: u64,
}

pub struct Ring {
    dev: windows::Win32::Graphics::Direct3D12::ID3D12Device,
    p: Mutex<Policy<Chunk>>,
}

unsafe impl Send for Ring {}
unsafe impl Sync for Ring {}

fn gpu_upload(dev: &windows::Win32::Graphics::Direct3D12::ID3D12Device) -> bool {
    use windows::Win32::Graphics::Direct3D12::*;
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if std::env::var_os("BLACKBEBE_GPU_UPLOAD").is_some_and(|v| v == "0") {
            return false;
        }
        let mut o16 = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
        let ok = unsafe { dev.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS16, &mut o16 as *mut _ as *mut _, std::mem::size_of_val(&o16) as u32) }.is_ok() && o16.GPUUploadHeapSupported.as_bool();
        crate::warn(format_args!("upload ring in {} (GPU upload heaps {})", if ok { "card memory written through Resizable BAR" } else { "system memory" }, if ok { "supported" } else { "not supported or off" }));
        ok
    })
}

fn make_chunk(dev: &windows::Win32::Graphics::Direct3D12::ID3D12Device, size: u64) -> Option<Chunk> {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    let desc = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: size, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..Default::default() };
    let kinds: &[D3D12_HEAP_TYPE] = if gpu_upload(dev) { &[D3D12_HEAP_TYPE_GPU_UPLOAD, D3D12_HEAP_TYPE_UPLOAD] } else { &[D3D12_HEAP_TYPE_UPLOAD] };
    for &kind in kinds {
        let heap = D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() };
        let mut r: Option<ID3D12Resource> = None;
        unsafe {
            if let Err(e) = dev.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_GENERIC_READ, None, &mut r) {
                crate::warn(format_args!("the PC refused a ring chunk of {} MB in heap type {}: {e}", size >> 20, kind.0));
                continue;
            }
            let Some(res) = r else { continue };
            let mut p = std::ptr::null_mut();
            if res.Map(0, None, Some(&mut p)).is_err() {
                continue;
            }
            return Some(Chunk { va: res.GetGPUVirtualAddress(), cpu: p as usize, res, size });
        }
    }
    None
}

impl Ring {
    pub fn new(dev: &windows::Win32::Graphics::Direct3D12::ID3D12Device) -> Ring {
        Ring { dev: dev.clone(), p: Mutex::new(Policy::new(cap())) }
    }

    pub fn alloc(&self, len: u64, align: u64) -> Option<At> {
        let now = crate::present::PRESENTS.load(Relaxed);
        let user = user();
        let mut p = self.p.lock().unwrap();
        let before = p.chunks();
        let (c, off) = p.alloc(len, align, now, user, &mut |size| make_chunk(&self.dev, size))?;
        HANDED.store(p.handed, Relaxed);
        if user.is_none() {
            ANON.store(p.anon, Relaxed);
        }
        if p.chunks() != before || p.released != RELEASED.load(Relaxed) || p.forced != FORCED.load(Relaxed) || p.reused != REUSED.load(Relaxed) {
            HELD.store(p.held(), Relaxed);
            HIGH.store(p.high, Relaxed);
            CHUNKS.store(p.chunks() as u64, Relaxed);
            if p.forced > FORCED.load(Relaxed) && FORCED.load(Relaxed) < 4 {
                crate::warn(format_args!("upload ring at its cap ({} MB, BLACKBEBE_RING_MB): the chunk retired longest ago written again before its readers were seen done", cap() >> 20));
            }
            FORCED.store(p.forced, Relaxed);
            RELEASED.store(p.released, Relaxed);
            REUSED.store(p.reused, Relaxed);
        }
        let era = p.era(c);
        let k = p.item(c);
        Some(At { res: k.res.clone(), off, cpu: k.cpu + off as usize, va: k.va + off, chunk: c, era })
    }

    pub fn touch(&self, chunk: usize, era: u64) -> bool {
        let now = crate::present::PRESENTS.load(Relaxed);
        self.p.lock().unwrap().touch(chunk, era, now, user())
    }

    pub fn release_list(&self, key: usize) {
        self.p.lock().unwrap().release_list(key);
    }

    pub fn submit(&self, keys: &[usize]) -> Option<Arc<Ticket>> {
        self.submit_lost(keys).0
    }

    pub fn submit_lost(&self, keys: &[usize]) -> (Option<Arc<Ticket>>, bool) {
        let t = Ticket::new();
        let mut p = self.p.lock().unwrap();
        let before = p.lost;
        let any = p.submit(keys, &t);
        let lost = p.lost != before;
        if p.lost != LOST.load(Relaxed) {
            if LOST.load(Relaxed) < 4 {
                crate::warn(format_args!("a command list executed again without a reset read upload ring bytes written again since its first execution ({} such chunk uses so far)", p.lost));
            }
            LOST.store(p.lost, Relaxed);
        }
        (any.then_some(t), lost)
    }

    pub fn held(&self) -> (u64, usize) {
        let p = self.p.lock().unwrap();
        (p.held(), p.holding_lists())
    }

    pub fn pos(&self) -> u64 {
        HANDED.load(Relaxed)
    }

    pub fn cpu_of(&self, res: &windows::Win32::Graphics::Direct3D12::ID3D12Resource, off: u64) -> Option<usize> {
        use windows::core::Interface;
        let p = self.p.lock().unwrap();
        p.items().find(|k| k.res.as_raw() == res.as_raw()).map(|k| k.cpu + off as usize)
    }

    pub fn locate(&self, va: u64) -> Option<(windows::Win32::Graphics::Direct3D12::ID3D12Resource, u64)> {
        let p = self.p.lock().unwrap();
        p.items().find(|k| va >= k.va && va < k.va + k.size).map(|k| (k.res.clone(), va - k.va))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counter() -> (std::rc::Rc<std::cell::Cell<u32>>, impl FnMut(u64) -> Option<u32>) {
        let n = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let m = n.clone();
        (n, move |_| {
            m.set(m.get() + 1);
            Some(m.get())
        })
    }

    #[test]
    fn allocations_fill_a_chunk_then_take_a_new_one() {
        let mut p = Policy::new(1 << 30);
        let (made, mut make) = counter();
        let a = p.alloc(1000, 256, 0, None, &mut make).unwrap();
        let b = p.alloc(1000, 256, 0, None, &mut make).unwrap();
        assert_eq!(a, (0, 0));
        assert_eq!(b, (0, 1024), "aligned after the first");
        let c = p.alloc(CHUNK - 1000, 256, 0, None, &mut make).unwrap();
        assert_eq!(c, (1, 0));
        assert_eq!(made.get(), 2);
        assert_eq!(p.held(), 2 * CHUNK);
    }

    #[test]
    fn a_chunk_is_written_again_only_after_the_rule() {
        let mut p = Policy::new(1 << 30);
        let (made, mut make) = counter();
        p.alloc(CHUNK, 256, 0, None, &mut make).unwrap();
        assert_eq!(p.alloc(CHUNK, 256, 1, None, &mut make).unwrap().0, 1);
        assert_eq!(p.alloc(CHUNK, 256, REUSE_PRESENTS - 1, None, &mut make).unwrap().0, 2);
        assert_eq!(made.get(), 3);
        assert_eq!(p.alloc(CHUNK, 256, REUSE_PRESENTS, None, &mut make).unwrap().0, 0);
        assert_eq!(made.get(), 3, "reused, not made");
        assert_eq!(p.forced, 0);
    }

    #[test]
    fn steady_use_keeps_a_few_chunks() {
        let mut p = Policy::new(1 << 30);
        let (_made, mut make) = counter();
        for frame in 0..2000u64 {
            for _ in 0..24 {
                p.alloc(256 << 10, 256, frame, None, &mut make).unwrap();
            }
        }
        let need = (REUSE_PRESENTS + 1) * (6 << 20);
        assert!(p.held() <= need + 3 * CHUNK, "held {} MB for a need of {} MB", p.held() >> 20, need >> 20);
        assert_eq!(p.forced, 0);
    }

    #[test]
    fn a_load_peak_is_released_once_idle() {
        let mut p = Policy::new(1 << 30);
        let (_made, mut make) = counter();
        for _ in 0..200 {
            p.alloc(1 << 20, 256, 10, None, &mut make).unwrap();
        }
        let peak = p.held();
        assert!(peak >= 200 << 20);
        for frame in 11..(11 + IDLE_PRESENTS + 2 * REUSE_PRESENTS + 50) {
            p.alloc(1 << 20, 256, frame, None, &mut make).unwrap();
        }
        assert!(p.held() <= (KEEP_FREE as u64 + 3) * CHUNK, "held {} MB after the peak of {} MB", p.held() >> 20, peak >> 20);
        assert!(p.released > 0);
    }

    #[test]
    fn at_the_cap_the_oldest_retired_chunk_is_written_again() {
        let mut p = Policy::new(2 * CHUNK);
        let (made, mut make) = counter();
        p.alloc(CHUNK, 256, 0, None, &mut make).unwrap();
        p.alloc(CHUNK, 256, 0, None, &mut make).unwrap();
        let c = p.alloc(CHUNK, 256, 0, None, &mut make).unwrap();
        assert_eq!(c.0, 0, "the oldest");
        assert_eq!(made.get(), 2);
        assert_eq!(p.forced, 1);
        assert!(p.held() <= 2 * CHUNK);
    }

    #[test]
    fn large_allocations_get_a_chunk_of_their_size() {
        let mut p = Policy::new(1 << 30);
        let (_made, mut make) = counter();
        let (c, off) = p.alloc(100 << 20, 512, 0, None, &mut make).unwrap();
        assert_eq!(off, 0);
        assert_eq!(p.held(), 100 << 20);
        assert!(p.alloc(MAX_ONE + 1, 256, 0, None, &mut make).is_none());
        let (d, _) = p.alloc(1 << 20, 256, 0, None, &mut make).unwrap();
        assert_ne!(c, d);
    }

    #[test]
    fn refused_chunks_fall_back_to_the_oldest_retired() {
        let mut p = Policy::new(1 << 30);
        let mut ok = 1;
        let mut make = move |_| {
            if ok > 0 {
                ok -= 1;
                Some(())
            } else {
                None
            }
        };
        p.alloc(CHUNK, 256, 0, None, &mut make).unwrap();
        assert_eq!(p.alloc(CHUNK, 256, 0, None, &mut make).unwrap().0, 0);
        assert_eq!(p.forced, 1);
    }

    #[test]
    fn exact_rule_waits_for_the_submission_not_for_presents() {
        let mut p = Policy::new(1 << 30);
        let (made, mut make) = counter();
        let (l1, l2) = (Some(0x1000usize), Some(0x2000usize));
        assert_eq!(p.alloc(CHUNK, 256, 0, l1, &mut make).unwrap().0, 0);
        assert_eq!(p.alloc(CHUNK, 256, 0, l1, &mut make).unwrap().0, 1);
        assert_eq!(p.alloc(CHUNK, 256, 0, l2, &mut make).unwrap().0, 2);
        let t = Ticket::new();
        assert!(p.submit(&[0x1000], &t));
        assert_eq!(p.alloc(CHUNK, 256, 0, l2, &mut make).unwrap().0, 3);
        assert_eq!(made.get(), 4);
        t.finish();
        let c = p.alloc(CHUNK, 256, 0, l2, &mut make).unwrap().0;
        assert!(c == 0 || c == 1, "chunk {c}");
        assert_eq!(made.get(), 4, "reused, not made");
        assert_eq!((p.forced, p.reused), (0, 1));
        p.alloc(CHUNK, 256, 1000, l2, &mut make).unwrap();
        assert_eq!(made.get(), 4, "the other of 0/1");
        assert_eq!(p.alloc(CHUNK, 256, 2000, l2, &mut make).unwrap().0, 4, "2 and 3 held by list 2");
    }

    #[test]
    fn resets_and_repeated_executions() {
        let mut p = Policy::new(1 << 30);
        let (made, mut make) = counter();
        let l = 0x3000usize;
        p.alloc(CHUNK, 256, 0, Some(l), &mut make).unwrap();
        p.release_list(l);
        assert_eq!(p.alloc(CHUNK, 256, 0, Some(0x4000), &mut make).unwrap().0, 0, "reset, never submitted: free at once");
        assert_eq!(made.get(), 1);
        let mut q = Policy::new(1 << 30);
        let (_m, mut make) = counter();
        let k = 0x5000usize;
        q.alloc(CHUNK, 256, 0, Some(k), &mut make).unwrap();
        q.alloc(CHUNK, 256, 0, Some(0x6000), &mut make).unwrap();
        let t1 = Ticket::new();
        q.submit(&[k], &t1);
        t1.finish();
        let t2 = Ticket::new();
        assert!(q.submit(&[k], &t2), "executed again: chunk 0 waits for it");
        assert_ne!(q.alloc(CHUNK, 256, 0, Some(0x6000), &mut make).unwrap().0, 0);
        assert_eq!(q.lost, 0);
        t2.finish();
        q.release_list(0x6000);
        let mut got0 = false;
        for _ in 0..3 {
            got0 |= q.alloc(CHUNK, 256, 0, Some(0x7000), &mut make).unwrap().0 == 0;
        }
        assert!(got0);
        q.submit(&[k], &Ticket::new());
        assert_eq!(q.lost, 1);
    }

    #[test]
    fn touch_holds_and_sees_generation() {
        let mut p = Policy::new(1 << 30);
        let (_m, mut make) = counter();
        let (c, _) = p.alloc(CHUNK, 256, 0, Some(1), &mut make).unwrap();
        let g = p.era(c);
        p.alloc(CHUNK, 256, 0, Some(1), &mut make).unwrap();
        let t = Ticket::new();
        p.submit(&[1], &t);
        t.finish();
        assert!(p.touch(c, g, 0, Some(2)));
        assert_ne!(p.alloc(CHUNK, 256, 0, Some(3), &mut make).unwrap().0, c);
        p.release_list(2);
        let mut again = false;
        for _ in 0..3 {
            again |= p.alloc(CHUNK, 256, 0, Some(3), &mut make).unwrap().0 == c;
        }
        assert!(again);
        assert!(!p.touch(c, g, 0, Some(2)), "written again: the old copy is gone");
    }

    #[test]
    fn load_burst_held_before_and_after() {
        let per_frame: u64 = 489 << 20;
        let frames = 2u64;
        let mut old = Policy::new(4 << 30);
        let (_a, mut make_a) = counter();
        let mut new = Policy::new(4 << 30);
        let (_b, mut make_b) = counter();
        let mut tickets: Vec<(u64, Arc<Ticket>)> = Vec::new();
        let mut sub_frames = 0u64;
        let lists = 40u64;
        for f in 0..frames {
            for l in 0..lists {
                let key = (1 + f * lists + l) as usize;
                for _ in 0..(per_frame / lists / (1 << 20)) {
                    old.alloc(1 << 20, 256, f, None, &mut make_a).unwrap();
                    new.alloc(1 << 20, 256, f, Some(key), &mut make_b).unwrap();
                }
                let t = Ticket::new();
                new.submit(&[key], &t);
                new.release_list(key);
                tickets.push((sub_frames + 4, t));
                sub_frames += 1;
                for (due, t) in &tickets {
                    if *due <= sub_frames {
                        t.finish();
                    }
                }
            }
        }
        let mb = |b: u64| b >> 20;
        println!("load burst {} MB/frame, {frames} frames: present rule held {} MB (high {}), exact rule held {} MB (high {})", mb(per_frame), mb(old.held()), mb(old.high), mb(new.held()), mb(new.high));
        assert!(new.high * 4 <= old.high, "exact {} MB vs present rule {} MB", mb(new.high), mb(old.high));
    }
}
