
use crate::rtpc::{TitleMemory, Window};
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed, Ordering::SeqCst};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

struct Opened {
    made_for: (usize, u64, usize),
    _heap: ID3D12Heap,
    buffer: ID3D12Resource,
    gpu_va: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Miss {
    NotTitleMemory,
    Refused,
    PastWindow,
    SmallRegion,
}

struct Cached {
    owner: usize,
    lo: u64,
    hi: u64,
    buffer: ID3D12Resource,
    off: u64,
}

thread_local! {
    static CACHE: std::cell::RefCell<(u64, Vec<Cached>)> = const { std::cell::RefCell::new((u64::MAX, Vec::new())) };
}
const CACHE_MAX: usize = 64;

pub static OPENED: AtomicU64 = AtomicU64::new(0);
pub static REOPENED: AtomicU64 = AtomicU64::new(0);

const RETIRE_FRAMES: u64 = 64;

fn touched_since(seq: u64, lo: usize, hi: usize) -> bool {
    touched_upto(seq, lo, hi).0
}

fn touched_upto(seq: u64, lo: usize, hi: usize) -> (bool, u64) {
    let now = bb_xmem::CHANGE_SEQ.load(SeqCst);
    if now == seq {
        return (false, now);
    }
    let mut t = false;
    match bb_xmem::changes_since(seq, |s, e| t |= s < hi && e > lo) {
        Ok(n) => (t, n),
        Err(n) => (true, n),
    }
}

fn slice_bytes() -> usize {
    static B: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *B.get_or_init(|| std::env::var("BLACKBEBE_INPLACE_SLICE_MB").ok().and_then(|v| v.trim().parse::<usize>().ok()).filter(|m| (1..=1024).contains(m)).unwrap_or(16) << 20)
}

pub struct TitleWindows {
    dev: ID3D12Device3,
    dev13: Option<windows::Win32::Graphics::Direct3D12::ID3D12Device13>,
    virt: Mutex<HashMap<usize, Opened>>,
    sections: Mutex<HashMap<usize, Opened>>,
    retired: Mutex<Vec<(u64, Opened)>>,
    virt_min: u64,
    refused: Mutex<HashMap<(usize, u64, usize), u64>>,
}

fn place(dev: &ID3D12Device3, heap: &ID3D12Heap, bytes: u64) -> Result<(ID3D12Resource, u64), String> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER,
        ..Default::default()
    };
    let mut r: Option<ID3D12Resource> = None;
    crate::placement::time(crate::placement::What::PcPlacedOverTitle, bytes, || unsafe { dev.CreatePlacedResource(heap, 0, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut r) }).map_err(|e| format!("a buffer over the title's memory ({bytes} bytes): {e}"))?;
    let r = r.ok_or("no resource")?;
    let va = unsafe { r.GetGPUVirtualAddress() };
    Ok((r, va))
}

impl TitleWindows {
    pub fn new(dev: &ID3D12Device) -> Result<TitleWindows, String> {
        use windows::core::Interface;
        Ok(TitleWindows {
            dev: dev.cast().map_err(|e| format!("no ID3D12Device3: {e}"))?,
            dev13: if std::env::var_os("BLACKBEBE_INPLACE_WHOLE").is_some_and(|v| v == "1") { None } else { dev.cast().ok() },
            virt: Mutex::new(HashMap::new()),
            sections: Mutex::new(HashMap::new()),
            retired: Mutex::new(Vec::new()),
            refused: Mutex::new(HashMap::new()),
            virt_min: 0,
        })
    }

    pub fn with_virt_min(mut self, bytes: u64) -> TitleWindows {
        self.virt_min = bytes;
        self
    }

    fn retire(&self, old: Opened) {
        let now = crate::frames::current_token();
        let mut r = self.retired.lock().unwrap();
        r.retain(|(at, _)| now < at + RETIRE_FRAMES);
        r.push((now, old));
    }

    fn open(&self, key: (usize, u64, usize), bytes: u64, seq: u64, open: impl FnOnce() -> windows::core::Result<ID3D12Heap>) -> Option<Opened> {
        if let Some(at) = self.refused.lock().unwrap().get_mut(&key) {
            if key.2 != 0 {
                return None;
            }
            let (t, now) = touched_upto(*at, key.0, key.0 + key.1 as usize);
            if !t {
                *at = now;
                return None;
            }
        }
        let made = crate::placement::time(crate::placement::What::PcHeapOverTitle, bytes, open).map_err(|e| e.to_string()).and_then(|heap| place(&self.dev, &heap, bytes).map(|(buffer, gpu_va)| Opened { made_for: key, _heap: heap, buffer, gpu_va }));
        match made {
            Ok(o) => {
                OPENED.fetch_add(1, Relaxed);
                Some(o)
            }
            Err(e) => {
                let mut r = self.refused.lock().unwrap();
                if r.len() < 16 && !r.contains_key(&key) {
                    crate::warn(format_args!("title memory not opened for the card ({bytes} bytes, key {:#x}): {e}", key.0));
                }
                r.insert(key, seq);
                None
            }
        }
    }

    fn virt_window(&self, va: usize) -> Option<Window> {
        self.virt_open(va, va + 1).map(|(w, _, _)| w)
    }

    fn virt_open(&self, va: usize, hi: usize) -> Option<(Window, ID3D12Resource, u64)> {
        let region = bb_xmem::region_at(va).filter(|r| r.kind == bb_xmem::Kind::Virtual && r.size as u64 >= self.virt_min)?;
        let (start, len) = match &self.dev13 {
            Some(_) => {
                let start = region.base + (va - region.base) / slice_bytes() * slice_bytes();
                let len = slice_bytes().min(region.base + region.size - start);
                if hi > start + len {
                    return None;
                }
                (start, len)
            }
            None => (region.base, region.size),
        };
        let key = (start, len as u64, 0);
        let mut g = self.virt.lock().unwrap();
        if g.get(&start).is_none_or(|o| o.made_for != key) {
            let seq = bb_xmem::CHANGE_SEQ.load(SeqCst);
            let o = match &self.dev13 {
                Some(d) => self.open(key, len as u64, seq, || unsafe { d.OpenExistingHeapFromAddress1(start as *const _, len) })?,
                None => self.open(key, len as u64, seq, || unsafe { self.dev.OpenExistingHeapFromAddress(start as *const _) })?,
            };
            if g.contains_key(&start) {
                REOPENED.fetch_add(1, Relaxed);
            }
            if let Some(old) = g.insert(start, o) {
                self.retire(old);
            }
        }
        let o = &g[&start];
        Some((Window { title: start as u64, pc: o.gpu_va, bytes: len as u64 }, o.buffer.clone(), 0))
    }

    fn section_window(&self, va: usize) -> Option<Window> {
        self.section_open(va).map(|(w, _, _)| w)
    }

    fn section_open(&self, va: usize) -> Option<(Window, ID3D12Resource, u64)> {
        static SECTIONS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*SECTIONS.get_or_init(|| std::env::var_os("BLACKBEBE_INPLACE_SECTIONS").is_some_and(|v| v == "1")) {
            return None;
        }
        let v = bb_xmem::physical::section_view(va)?;
        let key = (v.key, v.section_bytes, v.handle as usize);
        let mut g = self.sections.lock().unwrap();
        if g.get(&v.key).is_none_or(|o| o.made_for != key) {
            let seq = bb_xmem::CHANGE_SEQ.load(SeqCst);
            let o = self.open(key, v.section_bytes, seq, || unsafe { self.dev.OpenExistingHeapFromFileMapping(windows::Win32::Foundation::HANDLE(v.handle as *mut _)) })?;
            if let Some(old) = g.insert(v.key, o) {
                self.retire(old);
            }
        }
        let o = &g[&v.key];
        Some((Window { title: v.title as u64, pc: o.gpu_va + v.offset, bytes: v.len as u64 }, o.buffer.clone(), v.offset))
    }

    pub fn reopened(&self) -> u64 {
        REOPENED.load(Relaxed)
    }

    pub fn lookup(&self, va: u64, bytes: u64) -> Result<(ID3D12Resource, u64), Miss> {
        let owner = self as *const _ as usize;
        let hi = va.checked_add(bytes.max(1)).ok_or(Miss::PastWindow)?;
        let cached = CACHE.with(|c| {
            let mut c = c.borrow_mut();
            let now = bb_xmem::CHANGE_SEQ.load(SeqCst);
            if c.0 != now {
                let mut ranges = Vec::new();
                match bb_xmem::changes_since(c.0, |s, e| ranges.push((s as u64, e as u64))) {
                    Ok(n) => {
                        c.0 = n;
                        c.1.retain(|e| !ranges.iter().any(|&(s, x)| s < e.hi && x > e.lo));
                    }
                    Err(n) => {
                        c.0 = n;
                        c.1.clear();
                    }
                }
            }
            match c.1.iter().rposition(|e| e.owner == owner && e.lo <= va && hi <= e.hi) {
                Some(k) => Err((c.1[k].buffer.clone(), c.1[k].off + (va - c.1[k].lo))),
                None => Ok(c.0),
            }
        });
        let seen = match cached {
            Err(hit) => return Ok(hit),
            Ok(s) => s,
        };
        let u = usize::try_from(va).map_err(|_| Miss::NotTitleMemory)?;
        let (w, buffer, off) = match self.section_open(u) {
            Some(x) => x,
            None if bb_xmem::physical::section_view(u).is_some() => return Err(Miss::Refused),
            None => match self.virt_open(u, usize::try_from(hi).map_err(|_| Miss::NotTitleMemory)?) {
                Some(x) => x,
                None => match bb_xmem::region_at(u) {
                    Some(r) if r.kind == bb_xmem::Kind::Virtual && (r.size as u64) < self.virt_min => return Err(Miss::SmallRegion),
                    Some(r) if r.kind == bb_xmem::Kind::Virtual => return Err(Miss::Refused),
                    _ => return Err(Miss::NotTitleMemory),
                },
            },
        };
        if w.pc_of(va, bytes).is_none() {
            return Err(Miss::PastWindow);
        }
        let (lo, whi) = (w.title, w.title + w.bytes);
        if !touched_since(seen, lo as usize, whi as usize) {
            CACHE.with(|c| {
                let mut c = c.borrow_mut();
                if c.0 == seen {
                    if c.1.len() >= CACHE_MAX {
                        c.1.remove(0);
                    }
                    c.1.push(Cached { owner, lo, hi: whi, buffer: buffer.clone(), off });
                }
            });
        }
        Ok((buffer, off + (va - lo)))
    }

    pub fn buffer_at(&self, va: u64) -> Option<(ID3D12Resource, u64)> {
        let va = va as usize;
        if let Some(v) = bb_xmem::physical::section_view(va) {
            let g = self.sections.lock().unwrap();
            return g.get(&v.key).map(|o| (o.buffer.clone(), v.offset + (va - v.title) as u64));
        }
        let region = bb_xmem::region_at(va)?;
        let g = self.virt.lock().unwrap();
        g.get(&region.base).map(|o| (o.buffer.clone(), (va - region.base) as u64))
    }
}

impl TitleMemory for TitleWindows {
    fn window(&self, va: u64) -> Option<Window> {
        let va = usize::try_from(va).ok()?;
        self.section_window(va).or_else(|| self.virt_window(va))
    }
}
