
use super::*;

const NULL_KINDS: u32 = 7;
pub(super) const PAGE_SLOTS: u32 = 2048;
const SAMPLER_RING_MIN: u32 = 256;
const FILLS_PER_SYNC: usize = 64;
const MAKES_PER_SYNC: usize = 16;
const MAKE_MS: u128 = 4;
const MAKE_BUDGET_SHARE: f64 = 0.85;

pub(super) fn take_later(later: &mut std::collections::VecDeque<u32>, queued: &mut std::collections::HashSet<u32>, max: usize, mut room: impl FnMut() -> bool) -> Vec<u32> {
    let mut out = Vec::new();
    while out.len() < max && room() {
        let Some(k) = later.pop_front() else { break };
        queued.remove(&k);
        out.push(k);
    }
    out
}

fn srv_null_kind(n: u64) -> u32 {
    use crate::descriptors::*;
    match view_desc(KIND_SRV, n).and_then(|(_, d)| d) {
        Some(ViewDesc::Srv(d)) => match d.ViewDimension.0 {
            2 => 1,
            3 => 2,
            5 => 4,
            8 => 5,
            9 => 6,
            _ => 3,
        },
        _ => 3,
    }
}
pub(super) const VIEWS_MAX: u32 = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Layout {
    pub view_base: u64,
    pub view_slots: u32,
    pub pool_first: u32,
    pub pool_pages: u32,
    pub sampler_base: u64,
    pub sampler_slots: u32,
    pub sampler_first: u32,
    pub nulls: u32,
    pub page_table: u32,
    pub null_sampler: u32,
}

impl Layout {
    pub fn views_total(&self) -> u32 {
        self.page_table + 2
    }

    pub fn words_view(&self) -> u32 {
        self.page_table + 1
    }

    pub fn pool_slots(&self) -> u32 {
        self.pool_pages * PAGE_SLOTS
    }

    pub fn pages(&self) -> u32 {
        self.view_slots.div_ceil(PAGE_SLOTS)
    }

    pub fn with_pool(&self, pages: u32) -> Layout {
        let nulls = self.pool_first + pages * PAGE_SLOTS;
        Layout { pool_pages: pages, nulls, page_table: nulls + NULL_KINDS, ..*self }
    }
}

#[allow(dead_code)]
pub(super) fn slot_index(m: &Layout, page_table: &[u32], address: u64) -> Option<u32> {
    if address < m.view_base || (address - m.view_base) / 32 >= m.view_slots as u64 {
        return None;
    }
    let o = address - m.view_base;
    let base = *page_table.get((o >> 16) as usize)?;
    (base != u32::MAX).then_some(base + ((o & 0xFFFF) >> 5) as u32)
}

pub(super) fn plan(heaps: &[(u64, usize, u32)], visible: &[u64], ring_views: u32, samplers_total: u32, views_max: u32) -> Option<Layout> {
    let largest = |t: u32| heaps.iter().filter(|h| h.2 == t && visible.contains(&h.0)).max_by_key(|h| h.1).copied();
    let (vb, vbytes, _) = largest(0)?;
    let view_slots = (vbytes / 32) as u32;
    let (sampler_base, sampler_slots) = match largest(1) {
        Some((b, bytes, _)) if (bytes / 16) as u32 + 1 + SAMPLER_RING_MIN <= samplers_total => (b, (bytes / 16) as u32),
        _ => (0, 0),
    };
    let room = views_max.checked_sub(ring_views + NULL_KINDS + 2)? / PAGE_SLOTS;
    let pool_pages = view_slots.div_ceil(PAGE_SLOTS).min(room);
    if pool_pages == 0 {
        return None;
    }
    let base = Layout {
        view_base: vb,
        view_slots,
        pool_first: ring_views,
        pool_pages: 0,
        sampler_base,
        sampler_slots,
        sampler_first: samplers_total - sampler_slots - 1,
        nulls: 0,
        page_table: 0,
        null_sampler: samplers_total - 1,
    };
    Some(base.with_pool(pool_pages))
}
pub(super) fn device_can(dev: &ID3D12Device) -> bool {
    let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
    let mut sm = D3D12_FEATURE_DATA_SHADER_MODEL { HighestShaderModel: D3D_SHADER_MODEL_6_6 };
    let (a, b) = unsafe {
        (
            dev.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS, &mut o as *mut _ as *mut _, std::mem::size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS>() as u32).is_ok(),
            dev.CheckFeatureSupport(D3D12_FEATURE_SHADER_MODEL, &mut sm as *mut _ as *mut _, std::mem::size_of::<D3D12_FEATURE_DATA_SHADER_MODEL>() as u32).is_ok(),
        )
    };
    let ok = a && b && o.ResourceBindingTier.0 >= D3D12_RESOURCE_BINDING_TIER_3.0 && sm.HighestShaderModel.0 >= D3D_SHADER_MODEL_6_6.0;
    crate::warn(format_args!("mirrored heap: resource binding tier {} (query {a}), highest shader model {:#x} (query {b}): {}", o.ResourceBindingTier.0, sm.HighestShaderModel.0, if ok { "can be made" } else { "not made (draws that index descriptors at run time are refused)" }));
    ok
}

pub(super) fn make_nulls(dev: &ID3D12Device, views: &ID3D12DescriptorHeap, view_size: u32, samplers: &ID3D12DescriptorHeap, sampler_size: u32, m: &Layout) {
    unsafe {
        let start = views.GetCPUDescriptorHandleForHeapStart().ptr;
        for k in 0..NULL_KINDS {
            write_null(dev, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + ((m.nulls + k) * view_size) as usize }, k);
        }
        write_null_sampler(dev, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: samplers.GetCPUDescriptorHandleForHeapStart().ptr + (m.null_sampler * sampler_size) as usize });
    }
}

fn write_null(dev: &ID3D12Device, h: D3D12_CPU_DESCRIPTOR_HANDLE, k: u32) {
    let mut d = D3D12_SHADER_RESOURCE_VIEW_DESC { Format: DXGI_FORMAT_R8G8B8A8_UNORM, Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING, ..Default::default() };
    unsafe {
        match k {
            0 => {
                d.Format = DXGI_FORMAT_R32_TYPELESS;
                d.ViewDimension = D3D12_SRV_DIMENSION_BUFFER;
                d.Anonymous.Buffer = D3D12_BUFFER_SRV { FirstElement: 0, NumElements: 1, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW };
            }
            1 => d.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE1D,
            2 => d.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE1DARRAY,
            3 => d.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D,
            4 => d.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
            5 => d.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE3D,
            _ => d.ViewDimension = D3D12_SRV_DIMENSION_TEXTURECUBE,
        }
        if k >= 1 {
            d.Anonymous.Texture2D.MipLevels = u32::MAX;
        }
        dev.CreateShaderResourceView(None, Some(&d), h);
    }
}

fn write_null_sampler(dev: &ID3D12Device, h: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let s = D3D12_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
        MaxLOD: f32::MAX,
        ..Default::default()
    };
    unsafe { dev.CreateSampler(&s, h) };
}

pub(super) fn null_index(m: &Layout, r: &Resource) -> Result<u32, String> {
    let tex = |dim: u32| match dim {
        0 => 1,
        4 => 2,
        2 => 5,
        3 => 6,
        5 => 4,
        _ => 3,
    };
    Ok(match r {
        Resource::TableBuffer { .. } | Resource::TableTyped { .. } => m.nulls,
        Resource::TableTexture { dim, .. } => m.nulls + if *dim == 3 { 3 } else { tex(*dim) },
        Resource::TableImage { dim, uav: false, .. } => m.nulls + tex(*dim),
        Resource::TableSampler { .. } | Resource::TableSamplerCmp { .. } => m.null_sampler,
        Resource::TableWords { .. } => m.words_view(),
        other => return Err(format!("{other:?} at a run-time address has no null view")),
    })
}

pub(super) const NOT_NULL: u8 = 0xFF;

pub(super) enum Put<'a> {
    Null(u32),
    Copy(D3D12_CPU_DESCRIPTOR_HANDLE),
    Srv(&'a ID3D12Resource, &'a D3D12_SHADER_RESOURCE_VIEW_DESC),
}

pub(super) fn put(dev: &ID3D12Device, dst: D3D12_CPU_DESCRIPTOR_HANDLE, held: &mut u8, v: Put) -> bool {
    match v {
        Put::Null(k) => {
            if *held as u32 == k {
                return false;
            }
            write_null(dev, dst, k);
            *held = k as u8;
        }
        Put::Copy(src) => {
            unsafe { dev.CopyDescriptorsSimple(1, dst, src, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) };
            *held = NOT_NULL;
        }
        Put::Srv(res, desc) => {
            unsafe { dev.CreateShaderResourceView(res, Some(desc), dst) };
            *held = NOT_NULL;
        }
    }
    true
}

#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub(super) struct SyncCost {
    pub syncs: u64,
    pub us: u64,
    pub us_max: u64,
    pub us_scan: u64,
    pub written: u64,
    pub null_kept: u64,
    pub words_skipped: u64,
    pub ring_frame_max: u32,
    pub memo_hits: u64,
    pub distinct: u64,
    pub staged: u64,
    pub timed: u64,
    pub ns_resolve: u64,
    pub ns_apply: u64,
}

impl SyncCost {
    pub fn line(&self, ring: u32) -> String {
        let n = self.syncs.max(1) as f64;
        let frames = if self.ring_frame_max > 0 { format!("{:.1}", ring as f64 / self.ring_frame_max as f64) } else { "-".into() };
        format!(
            "sync cost over the last {} syncs: {:.2} ms a sync (most {:.2} ms; the scan {:.2} ms), {:.0} slots written a sync, {:.0} null views already in place (no D3D12 call), {:.0} words entries not computed; per-frame ring views at most {} of a ring of {} ({frames} frames)",
            self.syncs,
            self.us as f64 / n / 1000.0,
            self.us_max as f64 / 1000.0,
            self.us_scan as f64 / n / 1000.0,
            self.written as f64 / n,
            self.null_kept as f64 / n,
            self.words_skipped as f64 / n,
            self.ring_frame_max,
            ring
        ) + &format!(
            "; {:.0} distinct records a sync ({:.0} slot writes took one resolved earlier in the sync; {:.0} raw buffer views made once and copied); a slot write {:.2} us resolving + {:.2} us writing ({} slots timed)",
            self.distinct as f64 / n,
            self.memo_hits as f64 / n,
            self.staged as f64 / n,
            self.ns_resolve as f64 / self.timed.max(1) as f64 / 1000.0,
            self.ns_apply as f64 / self.timed.max(1) as f64 / 1000.0,
            self.timed
        )
    }
}

pub(super) fn pages_with_records(mem: &[u8]) -> u32 {
    let slots = mem.len() / 32;
    let mut pages = 0;
    for first in (0..slots).step_by(PAGE_SLOTS as usize) {
        let end = (first + PAGE_SLOTS as usize).min(slots);
        if (first..end).any(|k| unsafe { (mem.as_ptr().add(k * 32) as *const u32).read_unaligned() } == crate::descriptors::MAGIC) {
            pages += 1;
        }
    }
    pages
}

#[derive(Default)]
pub(super) struct SyncState {
    held: Vec<u8>,
    pub cost: SyncCost,
    words_stale: bool,
    last_ring: Option<u32>,
    refused_page: Vec<bool>,
    pub pages_refused_distinct: u32,
    views: Vec<[u64; 3]>,
    samplers: Vec<[u64; 2]>,
    frame: Option<u64>,
    on_worker: Option<u64>,
    unfilled: Vec<usize>,
    unfilled_set: std::collections::HashSet<usize>,
    later: std::collections::VecDeque<u32>,
    later_set: std::collections::HashSet<u32>,
    pub made_later: u64,
    pub cpu_buffers: u64,
    pub uav_textures: u64,
    pub other: u64,
    pub syncs: u64,
    pub changed: u64,
    page_of: Vec<u32>,
    pages_used: u32,
    pub pages_refused: u64,
    page_table: Option<(ID3D12Resource, usize)>,
    words: Option<(ID3D12Resource, usize)>,
    words_unknown: Vec<bool>,
    pub words_unknown_slots: u64,
    words_unknown_why: String,
    pub typed_unserved: u64,
    memo: MemoBox,
}

#[derive(Default)]
pub(super) struct MemoBox {
    map: Memo,
    heap: Option<(ID3D12DescriptorHeap, usize, usize)>,
    used: u32,
}

const MEMO_VIEWS: u32 = 1 << 17;

impl MemoBox {
    fn start(&mut self, dev: &ID3D12Device) {
        self.map.clear();
        self.used = 0;
        if self.heap.is_none() {
            self.heap = unsafe {
                dev.CreateDescriptorHeap::<ID3D12DescriptorHeap>(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: MEMO_VIEWS, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE, NodeMask: 0 })
                    .ok()
                    .map(|h| {
                        let start = h.GetCPUDescriptorHandleForHeapStart().ptr;
                        (h, start, dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize)
                    })
            };
        }
    }

    #[cfg(test)]
    fn stage(&mut self, dev: &ID3D12Device, r: Resolved) -> Resolved {
        stage_in(&self.heap, &mut self.used, dev, r)
    }
}

fn stage_in(heap: &Option<(ID3D12DescriptorHeap, usize, usize)>, used: &mut u32, dev: &ID3D12Device, r: Resolved) -> Resolved {
    match (r, heap) {
        (Resolved::Srv(res, desc), Some((_, start, step))) if *used < MEMO_VIEWS => {
            let h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + *used as usize * step };
            *used += 1;
            unsafe { dev.CreateShaderResourceView(&res, Some(&desc), h) };
            Resolved::Staged(h, res)
        }
        (r, _) => r,
    }
}
unsafe impl Send for MemoBox {}

pub(super) fn make_page_table(dev: &ID3D12Device, views: &ID3D12DescriptorHeap, view_size: u32, m: &Layout) -> Option<SyncState> {
    let pages = m.pages();
    let bytes = (pages as u64 * 4).next_multiple_of(256);
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: bytes, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..Default::default() };
    let mut res: Option<ID3D12Resource> = None;
    unsafe {
        crate::placement::time(crate::placement::What::PcMirror, bytes, || dev.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_GENERIC_READ, None, &mut res)).ok()?;
        let res = res?;
        let mut p = std::ptr::null_mut();
        res.Map(0, None, Some(&mut p)).ok()?;
        std::ptr::write_bytes(p as *mut u8, 0xFF, bytes as usize);
        let v = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Buffer: D3D12_BUFFER_SRV { FirstElement: 0, NumElements: (bytes / 4) as u32, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW } },
        };
        let h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: views.GetCPUDescriptorHandleForHeapStart().ptr + (m.page_table * view_size) as usize };
        dev.CreateShaderResourceView(&res, Some(&v), h);
        let words = make_words_table(dev, views, view_size, m);
        WORDS_MADE.store(words.is_some(), Relaxed);
        Some(SyncState {
            page_of: vec![u32::MAX; pages as usize],
            page_table: Some((res, p as usize)),
            words,
            words_unknown: vec![false; m.pool_slots() as usize],
            held: vec![NOT_NULL; m.pool_slots() as usize],
            refused_page: vec![false; pages as usize],
            ..Default::default()
        })
    }
}

fn make_words_table(dev: &ID3D12Device, views: &ID3D12DescriptorHeap, view_size: u32, m: &Layout) -> Option<(ID3D12Resource, usize)> {
    let bytes = (typed_at(m) as u64 + m.pool_slots() as u64 * 4).next_multiple_of(256);
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: bytes, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..Default::default() };
    let mut res: Option<ID3D12Resource> = None;
    unsafe {
        crate::placement::time(crate::placement::What::PcMirror, bytes, || dev.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_GENERIC_READ, None, &mut res)).ok()?;
        let res = res?;
        let mut p = std::ptr::null_mut();
        res.Map(0, None, Some(&mut p)).ok()?;
        std::ptr::write_bytes(p as *mut u8, 0, bytes as usize);
        (p as *mut u32).write(m.pool_first);
        (p as *mut u32).add(1).write(m.pool_slots());
        (p as *mut u32).add((bb_shader::translate::RUN_TYPED_HEADER / 4) as usize).write(typed_at(m));
        let v = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Buffer: D3D12_BUFFER_SRV { FirstElement: 0, NumElements: (bytes / 4) as u32, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW } },
        };
        let h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: views.GetCPUDescriptorHandleForHeapStart().ptr + (m.words_view() * view_size) as usize };
        dev.CreateShaderResourceView(&res, Some(&v), h);
        Some((res, p as usize))
    }
}

pub fn run_words_of(w: &Words) -> Result<[u32; 4], String> {
    use bb_shader::translate::h37::SERVED;
    let reads = translate::WordReads { bits: [0, SERVED[1], SERVED[2], SERVED[3], 0, 0, 0, 0], zero: vec![(1, u32::MAX)] };
    w.check(&reads)?;
    let nonzero = if w.known[1] == u32::MAX { w.w[1] != 0 } else { true };
    Ok([nonzero as u32, w.w[1] & SERVED[1], w.w[2] & SERVED[2], w.w[3] & SERVED[3]])
}

pub fn run_words(slot: u64) -> Result<[u32; 4], String> {
    if unsafe { crate::descriptors::read_record(slot) }.is_none() {
        return Ok([0; 4]);
    }
    run_words_of(&console_words(slot)?)
}

fn write_slot_words(st: &mut SyncState, q: u32, slot: u64) {
    use bb_shader::translate::h37::{HEADER, SLOT};
    let Some(p) = st.words.as_ref().map(|w| w.1) else { return };
    let Some(was) = st.words_unknown.get(q as usize).copied() else { return };
    let (w, unknown) = match run_words(slot) {
        Ok(w) => (w, None),
        Err(e) => ([0; 4], Some(e)),
    };
    unsafe { std::ptr::copy_nonoverlapping(w.as_ptr() as *const u8, (p as *mut u8).add((HEADER + q * SLOT) as usize), 16) };
    st.words_unknown[q as usize] = unknown.is_some();
    match (was, unknown) {
        (false, Some(e)) => {
            st.words_unknown_slots += 1;
            st.words_unknown_why = e;
        }
        (true, None) => st.words_unknown_slots -= 1,
        _ => {}
    }
}

static WORDS_MADE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn typed_at(m: &Layout) -> u32 {
    use bb_shader::translate::h37::{HEADER, SLOT};
    HEADER + m.pool_slots() * SLOT
}

pub fn typed_word(rec: Option<(u32, u64)>) -> u32 {
    use crate::descriptors::*;
    let Some((kind @ (KIND_SRV | KIND_UAV), n)) = rec else { return 0 };
    match buffer_format(kind, n) {
        Some((fmt, stride)) if fmt != 39 && stride <= 0xFFFF && translate::typed_format_ok(fmt) => stride | fmt << 16,
        _ => 0,
    }
}

fn write_slot_typed(st: &mut SyncState, m: &Layout, q: u32, slot: u64) {
    let Some(p) = st.words.as_ref().map(|w| w.1) else { return };
    if q >= m.pool_slots() {
        return;
    }
    let rec = unsafe { crate::descriptors::read_record(slot) };
    let w = typed_word(rec);
    if w == 0 && rec.is_some_and(|(k, n)| crate::descriptors::buffer_format(k, n).is_some()) {
        st.typed_unserved += 1;
    }
    unsafe { ((p as *mut u8).add((typed_at(m) + q * 4) as usize) as *mut u32).write_volatile(w) };
}

pub(super) fn changed_slots<const N: usize>(mem: &[u8], stride: usize, cache: &mut Vec<[u64; N]>) -> Vec<u32> {
    let slots = mem.len() / stride;
    if cache.len() < slots {
        cache.resize(slots, [u64::MAX; N]);
    }
    changed_in(mem, stride, &mut cache[..slots])
}

fn changed_in<const N: usize>(mem: &[u8], stride: usize, cache: &mut [[u64; N]]) -> Vec<u32> {
    let slots = mem.len() / stride;
    assert!(8 * N <= stride && cache.len() == slots);
    let mut out = Vec::new();
    let p = mem.as_ptr();
    for (k, c) in cache.iter_mut().enumerate() {
        let now: [u64; N] = unsafe { (p.add(k * stride) as *const [u64; N]).read_unaligned() };
        if now != *c {
            *c = now;
            out.push(k as u32);
        }
    }
    out
}

pub(super) static LOCK_WAIT_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(super) static LOCK_WAITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

static CLAIMED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DONE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DONE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static DONE_CV: std::sync::Condvar = std::sync::Condvar::new();
pub(super) static WENT_ON: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(super) static SUBMIT_WAIT_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(super) static SUBMIT_WAITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct Finish(u64);
impl Drop for Finish {
    fn drop(&mut self) {
        mark_done(self.0);
    }
}

fn mark_done(seq: u64) {
    let _g = DONE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    DONE.fetch_max(seq, std::sync::atomic::Ordering::Release);
    DONE_CV.notify_all();
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Claim {
    Done,
    Make,
    Wait(u64),
}

pub(super) fn claim(want: u64, claimed: &std::sync::atomic::AtomicU64, done: &std::sync::atomic::AtomicU64) -> Claim {
    use std::sync::atomic::Ordering::*;
    if done.load(Acquire) >= want {
        return Claim::Done;
    }
    let prev = claimed.fetch_max(want, AcqRel);
    if prev >= want {
        Claim::Wait(prev)
    } else {
        Claim::Make
    }
}

pub(super) fn wait_synced(seq: u64) {
    if let Some(us) = wait_done(seq) {
        SUBMIT_WAIT_US.fetch_add(us, Relaxed);
        SUBMIT_WAITS.fetch_add(1, Relaxed);
    }
}

fn wait_done(seq: u64) -> Option<u64> {
    use std::sync::atomic::Ordering::*;
    if seq == 0 || DONE.load(Acquire) >= seq {
        return None;
    }
    let t = std::time::Instant::now();
    let mut g = DONE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    while DONE.load(Acquire) < seq {
        g = DONE_CV.wait(g).unwrap_or_else(|e| e.into_inner());
    }
    Some(t.elapsed().as_micros() as u64)
}

pub(super) fn report(frames: u64) {
    let (us, n) = (LOCK_WAIT_US.swap(0, Relaxed), LOCK_WAITS.swap(0, Relaxed));
    let (on, sus, sn) = (WENT_ON.swap(0, Relaxed), SUBMIT_WAIT_US.swap(0, Relaxed), SUBMIT_WAITS.swap(0, Relaxed));
    let worker = ON_WORKER.swap(0, Relaxed);
    if n > 0 || on > 0 || sn > 0 || worker > 0 {
        crate::report(format_args!(
            "mirrored heap lock over the last {frames} frames: recording threads waited {:.0} ms in {n} waits of 0.1 ms or more (a frame's sync runs under it); {worker} syncs ran on the worker thread; {on} run-time-indexed draws went on while a sync ran; submissions waited {:.0} ms in {sn} waits for such a sync",
            us as f64 / 1000.0,
            sus as f64 / 1000.0
        ));
    }
}

pub(super) fn sync(pc: &Pc, m: &Layout, list: &crate::list::State) -> u64 {
    let frame = crate::present::PRESENTS.load(Relaxed);
    let want = frame + 1;
    match claim(want, &CLAIMED, &DONE) {
        Claim::Done => return 0,
        Claim::Wait(seq) => {
            WENT_ON.fetch_add(1, Relaxed);
            return seq;
        }
        Claim::Make => {}
    }
    let finish = Finish(want);
    let t_lock = std::time::Instant::now();
    let mut st = pc.mirror_state.lock().unwrap();
    if let Some(earlier) = st.on_worker {
        drop(st);
        wait_done(earlier);
        st = pc.mirror_state.lock().unwrap();
    }
    let waited = t_lock.elapsed().as_micros() as u64;
    if waited >= 100 {
        LOCK_WAIT_US.fetch_add(waited, Relaxed);
        LOCK_WAITS.fetch_add(1, Relaxed);
    }
    if st.frame.is_some_and(|f| f >= frame) {
        return 0;
    }
    if async_sync() && st.unfilled.len() >= FILLS_PER_SYNC {
        let fill: Vec<usize> = st.unfilled.drain(..FILLS_PER_SYNC).collect();
        st.on_worker = Some(want);
        drop(st);
        let job_pc = super::pc().filter(|p| std::ptr::eq(*p, pc) && p.mirror.is_some());
        let sent = match (job_pc, worker()) {
            (Some(job_pc), Some(w)) => w.send(Job { pc: job_pc, frame, finish, taken: fill.clone() }).map_err(|j| j.finish),
            _ => Err(finish),
        };
        match sent {
            Ok(()) => {
                ON_WORKER.fetch_add(1, Relaxed);
                for r in fill {
                    pc.fill_texture(r, list);
                }
                return want;
            }
            Err(finish) => {
                let mut st = pc.mirror_state.lock().unwrap();
                st.on_worker = None;
                let fills = sync_body(pc, m, st, frame, Some(fill.clone()));
                debug_assert!(fills.is_empty());
                drop(finish);
                for r in fill {
                    pc.fill_texture(r, list);
                }
                return 0;
            }
        }
    }
    let fill = sync_body(pc, m, st, frame, None);
    drop(finish);
    for r in fill {
        pc.fill_texture(r, list);
    }
    0
}

fn async_sync() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("BLACKBEBE_MIRROR_ASYNC").map_or(true, |v| v != "0"))
}

pub(super) static ON_WORKER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct Job {
    pc: &'static Pc,
    frame: u64,
    finish: Finish,
    taken: Vec<usize>,
}

fn worker() -> Option<&'static std::sync::Mutex<std::sync::mpsc::Sender<Job>>> {
    static W: std::sync::OnceLock<Option<std::sync::Mutex<std::sync::mpsc::Sender<Job>>>> = std::sync::OnceLock::new();
    W.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("blackbebe mirror sync".into())
            .spawn(move || {
                for job in rx {
                    let Some(m) = job.pc.mirror.as_ref() else { continue };
                    let st = job.pc.mirror_state.lock().unwrap();
                    let fills = sync_body(job.pc, m, st, job.frame, Some(job.taken));
                    debug_assert!(fills.is_empty());
                    job.pc.mirror_state.lock().unwrap().on_worker = None;
                    drop(job.finish);
                }
            })
            .ok()
            .map(|_| std::sync::Mutex::new(tx))
    })
    .as_ref()
}

trait SendJob {
    fn send(&self, job: Job) -> Result<(), Job>;
}
impl SendJob for std::sync::Mutex<std::sync::mpsc::Sender<Job>> {
    fn send(&self, job: Job) -> Result<(), Job> {
        self.lock().unwrap().send(job).map_err(|e| e.0)
    }
}

fn sync_body(pc: &Pc, m: &Layout, mut st: std::sync::MutexGuard<'_, SyncState>, frame: u64, taken: Option<Vec<usize>>) -> Vec<usize> {
    if st.frame.is_some_and(|f| f >= frame) {
        for r in taken.iter().flatten() {
            st.unfilled_set.remove(r);
        }
        return Vec::new();
    }
    st.frame = Some(frame);
    st.syncs += 1;
    let t_sync = std::time::Instant::now();
    let ring_now = pc.next_view.load(Relaxed);
    if let Some(was) = st.last_ring.replace(ring_now) {
        st.cost.ring_frame_max = st.cost.ring_frame_max.max(ring_now.wrapping_sub(was));
    }
    let Some(device) = crate::device::device() else {
        for r in taken.iter().flatten() {
            st.unfilled_set.remove(r);
        }
        return Vec::new();
    };
    let dev = unsafe { &crate::device::state(device).pc };
    let heaps = crate::heap::HEAPS.lock().unwrap();
    let alive = |base: u64, bytes: usize| heaps.iter().any(|h| h.0 == base && h.1 >= bytes);
    let view_bytes = m.view_slots as usize * 32;
    let mut record_pages = None;
    if alive(m.view_base, view_bytes) {
        let mem = unsafe { std::slice::from_raw_parts(m.view_base as *const u8, view_bytes) };
        let t_scan = std::time::Instant::now();
        let mut cache = std::mem::take(&mut st.views);
        let changed = changed_slots::<3>(mem, 32, &mut cache);
        st.views = cache;
        st.cost.us_scan += t_scan.elapsed().as_micros() as u64;
        st.changed += changed.len() as u64;
        if st.syncs <= 3 || st.syncs.is_power_of_two() {
            record_pages = Some(pages_with_records(mem));
        }
        let start = unsafe { pc.views.GetCPUDescriptorHandleForHeapStart() }.ptr;
        let mut memo = std::mem::take(&mut st.memo);
        memo.start(dev);
        memo.map.reserve(changed.len().min(1 << 17));
        let mut calls = 0u64;
        let mut write = |st: &mut SyncState, k: u32, base: u32, make: bool| {
            let q = base + k % PAGE_SLOTS - m.pool_first;
            let dst = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + ((base + k % PAGE_SLOTS) * pc.view_size) as usize };
            let was = st.held.get(q as usize).copied().unwrap_or(NOT_NULL);
            let slot = m.view_base + k as u64 * 32;
            calls += 1;
            let timed = calls % TIME_EVERY == 0;
            let t0 = timed.then(std::time::Instant::now);
            let key = st.views.get(k as usize).copied().filter(|_| !make);
            let mut owned = None;
            let r = resolve_memo(&mut memo, Some(dev), key, slot, make, &mut st.cost.memo_hits, &mut owned);
            let t1 = timed.then(std::time::Instant::now);
            let (later, held, called) = apply(dev, dst, st, was, r);
            if let (Some(t0), Some(t1)) = (t0, t1) {
                st.cost.timed += 1;
                st.cost.ns_resolve += (t1 - t0).as_nanos() as u64;
                st.cost.ns_apply += t1.elapsed().as_nanos() as u64;
            }
            if let Some(h) = st.held.get_mut(q as usize) {
                *h = held;
            }
            if called {
                st.cost.written += 1;
            } else {
                st.cost.null_kept += 1;
            }
            if later && st.later_set.insert(k) {
                st.later.push_back(k);
            }
            write_slot_typed(st, m, q, m.view_base + k as u64 * 32);
            if st.pages_refused == 0 {
                write_slot_words(st, q, m.view_base + k as u64 * 32);
            } else {
                st.words_stale = true;
                st.cost.words_skipped += 1;
            }
        };
        for k in changed {
            let page = (k / PAGE_SLOTS) as usize;
            match st.page_of.get(page).copied() {
                Some(u32::MAX) => {
                    if unsafe { ((m.view_base + k as u64 * 32) as *const u32).read_unaligned() } != crate::descriptors::MAGIC {
                        continue;
                    }
                    if st.pages_used >= m.pool_pages {
                        st.pages_refused += 1;
                        if let Some(r) = st.refused_page.get_mut(page) {
                            if !*r {
                                *r = true;
                                st.pages_refused_distinct += 1;
                            }
                        }
                        continue;
                    }
                    let base = m.pool_first + st.pages_used * PAGE_SLOTS;
                    st.pages_used += 1;
                    let first = page as u32 * PAGE_SLOTS;
                    for j in first..(first + PAGE_SLOTS).min(m.view_slots) {
                        write(&mut st, j, base, false);
                    }
                    st.page_of[page] = base;
                    if let Some((_, p)) = &st.page_table {
                        unsafe { (*p as *mut u32).add(page).write_volatile(base) };
                    }
                }
                Some(base) => write(&mut st, k, base, false),
                None => {}
            }
        }
        let t0 = std::time::Instant::now();
        for _ in 0..MAKES_PER_SYNC {
            if t0.elapsed().as_millis() >= MAKE_MS || !crate::overlay::vram_room(MAKE_BUDGET_SHARE) {
                break;
            }
            let SyncState { later, later_set, .. } = &mut *st;
            let Some(k) = take_later(later, later_set, 1, || true).pop() else { break };
            if let Some(base) = st.page_of.get((k / PAGE_SLOTS) as usize).copied().filter(|b| *b != u32::MAX) {
                write(&mut st, k, base, true);
                st.made_later += 1;
            }
        }
        st.cost.distinct += memo.map.len() as u64;
        st.cost.staged += memo.used as u64;
        memo.map.clear();
        st.memo = memo;
    }
    let sampler_bytes = m.sampler_slots as usize * 16;
    if m.sampler_slots > 0 && alive(m.sampler_base, sampler_bytes) {
        let mem = unsafe { std::slice::from_raw_parts(m.sampler_base as *const u8, sampler_bytes) };
        let mut cache = std::mem::take(&mut st.samplers);
        let changed = changed_slots::<2>(mem, 16, &mut cache);
        st.samplers = cache;
        let start = unsafe { pc.samplers.GetCPUDescriptorHandleForHeapStart() }.ptr;
        for k in changed {
            let dst = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + ((m.sampler_first + k) * pc.sampler_size) as usize };
            let src = match unsafe { crate::descriptors::read_record(m.sampler_base + k as u64 * 16) } {
                Some((crate::descriptors::KIND_SAMPLER, n)) => crate::descriptors::handle(crate::descriptors::KIND_SAMPLER, n),
                _ => None,
            };
            match src {
                Some(src) => unsafe { dev.CopyDescriptorsSimple(1, dst, src, D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER) },
                None => write_null_sampler(dev, dst),
            }
        }
    }
    drop(heaps);
    let fill: Vec<usize> = match taken {
        Some(t) => {
            for r in &t {
                st.unfilled_set.remove(r);
            }
            Vec::new()
        }
        None => {
            let n = st.unfilled.len().min(FILLS_PER_SYNC);
            let fill: Vec<usize> = st.unfilled.drain(..n).collect();
            for r in &fill {
                st.unfilled_set.remove(r);
            }
            fill
        }
    };
    let said = st.syncs;
    let (cpu, uav, other, changed, used, refused) = (st.cpu_buffers, st.uav_textures, st.other, st.changed, st.pages_used, st.pages_refused);
    let (held, made_later, unfilled, refused_pages) = (st.later.len(), st.made_later, st.unfilled.len(), st.pages_refused_distinct);
    let typed_unserved = st.typed_unserved;
    let us = t_sync.elapsed().as_micros() as u64;
    st.cost.syncs += 1;
    st.cost.us += us;
    st.cost.us_max = st.cost.us_max.max(us);
    let line = said <= 3 || said.is_power_of_two();
    let cost = if line { std::mem::take(&mut st.cost) } else { SyncCost::default() };
    drop(st);
    if line {
        let pages = record_pages.map_or("not counted".to_string(), |n| format!("{n} of {}", m.pages()));
        crate::warn(format_args!(
            "mirrored heap sync {said}: {changed} slot changes so far; pages mirrored {used} of a pool of {} ({refused} slot writes into {refused_pages} pages with descriptors that found no room; pages of the title's heap holding descriptors now {pages}); slots held as null views: {cpu} CPU-written buffers, {uav} unordered access textures, {other} other; texture views waiting for their PC resource {held} ({made_later} made later so far; at most {MAKES_PER_SYNC} / {MAKE_MS} ms a sync, below {:.0} % of the card's budget); textures waiting to be filled {unfilled}; buffer views whose format typed reads cannot convert (side word 0) {typed_unserved} slot writes; PC resources {}; {}",
            m.pool_pages,
            MAKE_BUDGET_SHARE * 100.0,
            crate::resource::PC_MADE.load(Relaxed),
            cost.line(m.pool_first)
        ));
    }
    fill
}

const TIME_EVERY: u64 = 16;

#[derive(Clone, Copy, Default)]
pub(super) struct FastHash;
pub(super) struct FastHasher(u64);
impl std::hash::BuildHasher for FastHash {
    type Hasher = FastHasher;
    fn build_hasher(&self) -> FastHasher {
        FastHasher(0)
    }
}
impl std::hash::Hasher for FastHasher {
    fn finish(&self) -> u64 {
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    }
    fn write(&mut self, bytes: &[u8]) {
        let mut c = bytes.chunks_exact(8);
        for w in &mut c {
            self.write_u64(u64::from_le_bytes(w.try_into().unwrap()));
        }
        for b in c.remainder() {
            self.write_u64(*b as u64);
        }
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    fn write_usize(&mut self, v: usize) {
        self.write_u64(v as u64);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum NullWhy {
    Cpu,
    Uav,
    Other,
    NoRecord,
}

#[derive(Clone)]
pub(super) enum Resolved {
    Srv(ID3D12Resource, D3D12_SHADER_RESOURCE_VIEW_DESC),
    Copy(D3D12_CPU_DESCRIPTOR_HANDLE, Option<usize>),
    Staged(D3D12_CPU_DESCRIPTOR_HANDLE, #[allow(dead_code)] ID3D12Resource),
    Null(u32, NullWhy),
    Later(u32),
}

fn resolve(slot: u64, make: bool) -> Resolved {
    use crate::descriptors::*;
    let rec = unsafe { read_record(slot) };
    let raw = |va: u64, bytes: u64| -> Resolved {
        let Some((r, start, width)) = crate::resource::buffer_object_containing(va) else { return Resolved::Null(0, NullWhy::Cpu) };
        let n_end = (va - start) + bytes.min(start + width - va).next_multiple_of(4).max(4);
        if !is_gpu_written(r) || (va - start) % 16 != 0 || n_end > (4u64 << 30) - 32 {
            return Resolved::Null(0, NullWhy::Cpu);
        }
        let Some(res) = (unsafe { crate::resource::pc_resource(r) }) else { return Resolved::Null(0, NullWhy::Cpu) };
        let n = (bytes.min(start + width - va).next_multiple_of(4) / 4).max(1) as u32;
        Resolved::Srv(
            res,
            D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Buffer: D3D12_BUFFER_SRV { FirstElement: (va - start) / 4, NumElements: n, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW } },
            },
        )
    };
    match rec {
        Some((KIND_SRV, n)) => match buffer_view(n) {
            Some((va, bytes)) => raw(va, bytes),
            None => {
                let r = srv_resource(n);
                if !make && r.is_some_and(|r| !unsafe { crate::resource::pc_made(r as *mut Header) }) {
                    Resolved::Later(srv_null_kind(n))
                } else {
                    match handle(KIND_SRV, n) {
                        Some(h) => Resolved::Copy(h, r),
                        None => Resolved::Null(3, NullWhy::Other),
                    }
                }
            }
        },
        Some((KIND_UAV, n)) => match (uav_buffer_view(n), uav_resource(n)) {
            (Some((off, bytes)), Some(r)) => {
                let va = unsafe { crate::resource::state(r as *mut Header) }.va + off;
                raw(va, bytes)
            }
            _ => Resolved::Null(3, NullWhy::Uav),
        },
        Some((KIND_CBV, n)) => match cbv(n) {
            Some((va, size)) => raw(va, size as u64),
            None => Resolved::Null(0, NullWhy::Cpu),
        },
        Some(_) => Resolved::Null(3, NullWhy::Other),
        None => Resolved::Null(3, NullWhy::NoRecord),
    }
}

pub(super) type Memo = std::collections::HashMap<[u64; 3], Resolved, FastHash>;

fn resolve_memo<'a>(memo: &'a mut MemoBox, dev: Option<&ID3D12Device>, key: Option<[u64; 3]>, slot: u64, make: bool, hits: &mut u64, owned: &'a mut Option<Resolved>) -> &'a Resolved {
    let Some(key) = key else { return owned.insert(resolve(slot, make)) };
    let MemoBox { map, heap, used } = memo;
    match map.entry(key) {
        std::collections::hash_map::Entry::Occupied(e) => {
            *hits += 1;
            e.into_mut()
        }
        std::collections::hash_map::Entry::Vacant(v) => {
            let bytes = key;
            let r = resolve(bytes.as_ptr() as u64, make);
            v.insert(match dev {
                Some(dev) => stage_in(heap, used, dev, r),
                None => r,
            })
        }
    }
}

fn apply(dev: &ID3D12Device, dst: D3D12_CPU_DESCRIPTOR_HANDLE, st: &mut SyncState, mut held: u8, r: &Resolved) -> (bool, u8, bool) {
    let called = match r {
        Resolved::Srv(res, desc) => put(dev, dst, &mut held, Put::Srv(res, desc)),
        Resolved::Staged(h, _) => put(dev, dst, &mut held, Put::Copy(*h)),
        Resolved::Copy(h, tex) => {
            if let Some(t) = tex {
                if st.unfilled_set.insert(*t) {
                    st.unfilled.push(*t);
                }
            }
            put(dev, dst, &mut held, Put::Copy(*h))
        }
        Resolved::Null(k, why) => {
            match why {
                NullWhy::Cpu => st.cpu_buffers += 1,
                NullWhy::Uav => st.uav_textures += 1,
                NullWhy::Other => st.other += 1,
                NullWhy::NoRecord => {}
            }
            put(dev, dst, &mut held, Put::Null(*k))
        }
        Resolved::Later(k) => put(dev, dst, &mut held, Put::Null(*k)),
    };
    (matches!(r, Resolved::Later(_)), held, called)
}

pub(super) fn heap_rows(pc: &Pc, d: &DrawState, t: &Translation, list: &crate::list::State) -> Result<[u32; 8], String> {
    let m = pc.mirror.as_ref().ok_or("a shader indexes descriptors at run time and no mirrored heap could be made")?;
    let views = t.resources.iter().any(|r| r.is_dynamic() && !r.is_sampler());
    let samplers = t.resources.iter().any(|r| r.is_dynamic() && r.is_sampler());
    if views && d.view_heap != m.view_base {
        return Err(format!("a shader indexes views at run time with heap {:#x} set, not the mirrored {:#x}", d.view_heap, m.view_base));
    }
    if samplers && (m.sampler_slots == 0 || d.sampler_heap != m.sampler_base) {
        return Err(format!("a shader indexes samplers at run time with sampler heap {:#x} set, not a mirrored one ({:#x}, {} slots)", d.sampler_heap, m.sampler_base, m.sampler_slots));
    }
    let seq = sync(pc, m, list);
    if t.resources.iter().any(|r| r.is_dynamic() && matches!(r, Resource::TableWords { .. })) {
        wait_synced(seq);
        let st = pc.mirror_state.lock().unwrap();
        if st.words.is_none() {
            return Err("a shader reads the size words of descriptors at run-time addresses and no words table could be made".into());
        }
        if st.words_unknown_slots > 0 {
            return Err(format!("a shader reads the size words of descriptors at run-time addresses and {} mirrored slots hold descriptors whose size words are not derived (the last: {})", st.words_unknown_slots, st.words_unknown_why));
        }
        if st.pages_refused > 0 || st.words_stale {
            return Err(format!("a shader reads the size words of descriptors at run-time addresses and pages of the title's heap with descriptors are not mirrored ({} times no room)", st.pages_refused));
        }
    }
    let mut words_row = 0;
    if t.resources.iter().any(|r| r.is_dynamic() && matches!(r, Resource::TableTyped { .. })) {
        if !WORDS_MADE.load(Relaxed) {
            return Err("a shader reads typed buffers at run-time addresses and no words table could be made".into());
        }
        words_row = m.words_view();
    }
    if seq > 0 {
        list.mirror_wait.fetch_max(seq, std::sync::atomic::Ordering::AcqRel);
    }
    Ok([m.view_base as u32, m.view_slots, words_row, m.page_table, m.sampler_base as u32, m.sampler_slots, m.sampler_first, 0])
}

pub(super) fn resolve_dynamic(pc: &Pc, r: &Resource) -> Result<(u32, u32), String> {
    let m = pc.mirror.as_ref().ok_or("no mirrored heap")?;
    Ok((null_index(m, r)?, 0))
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Words {
    pub w: [u32; 8],
    pub known: [u32; 8],
    pub nonzero: [u32; 8],
}

impl Words {
    fn set(&mut self, word: usize, lo: u32, bits: u32, v: u32) {
        let mask = if bits >= 32 { u32::MAX } else { ((1u32 << bits) - 1) << lo };
        self.w[word] = (self.w[word] & !mask) | ((v << lo) & mask);
        self.known[word] |= mask;
    }

    pub fn null() -> Words {
        Words { w: [0; 8], known: [u32::MAX; 8], nonzero: [0; 8] }
    }

    pub fn check(&self, reads: &translate::WordReads) -> Result<(), String> {
        for w in 0..8 {
            let unknown = reads.bits[w] & !self.known[w];
            if unknown != 0 {
                return Err(format!("dword {w} bits {unknown:#010x} of a descriptor are read as values and are not known (known {:#010x})", self.known[w]));
            }
        }
        for &(w, m) in &reads.zero {
            let w = w as usize & 7;
            let exact = m & !self.known[w] == 0;
            let nonzero = self.nonzero[w] != 0 && self.nonzero[w] & !m == 0;
            let one = self.w[w] & self.known[w] & m != 0;
            if !exact && !nonzero && !one {
                return Err(format!("a null test of dword {w} bits {m:#010x} of a descriptor needs bits that are not known (known {:#010x})", self.known[w]));
            }
        }
        Ok(())
    }

    pub fn served(&self, reads: &translate::WordReads) -> [u32; 8] {
        let mut out = self.w;
        for &(w, m) in &reads.zero {
            let w = w as usize & 7;
            let field = self.nonzero[w] & !self.known[w];
            if self.nonzero[w] != 0 && self.nonzero[w] & !m == 0 && field != 0 && out[w] & m == 0 {
                out[w] |= field & field.wrapping_neg();
            }
        }
        out
    }
}

pub fn cbv_words(va: u64, size: u32) -> Words {
    let q0 = va.wrapping_add(0x0010_0000_0000_0000);
    let q1 = ((size as u64 + 15) >> 4).wrapping_add(0x0002_403C_0000_0000);
    let mut w = Words::default();
    w.set(0, 0, 32, q0 as u32);
    w.set(1, 0, 32, (q0 >> 32) as u32);
    w.set(2, 0, 32, q1 as u32);
    w.set(3, 0, 32, (q1 >> 32) as u32);
    w
}

fn h90_words_off() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| std::env::var_os("BLACKBEBE_H90_WORDS").is_some_and(|v| v == "unknown"))
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SamplerFields {
    pub flags: u32,
    pub mag: u32,
    pub min: u32,
    pub mip: u32,
    pub z: u32,
    pub mode: u32,
    pub address: [u32; 3],
    pub min_lod: f32,
    pub max_lod: f32,
    pub bias: f32,
    pub bias_secondary: f32,
    pub max_anisotropy: u32,
    pub anisotropy_bias: f32,
    pub anisotropy_threshold: u32,
    pub compare: u32,
    pub border: [f32; 4],
    pub perf_mip: u32,
    pub perf_z: u32,
}

impl SamplerFields {
    pub fn from_pc(d: &windows::Win32::Graphics::Direct3D12::D3D12_SAMPLER_DESC) -> Option<SamplerFields> {
        let f = d.Filter.0 as u32;
        if f & !0x1D5 != 0 {
            return None;
        }
        let (mag, min, mip) = match f & 0x7F {
            0x55 => (3, 3, 2),
            b if b & !0x15 == 0 => ((b >> 2) & 1, (b >> 4) & 1, (b & 1) + 1),
            _ => return None,
        };
        let mode = match (f >> 7) & 3 {
            2 => 1,
            3 => 2,
            _ => 0,
        };
        Some(SamplerFields {
            mag,
            min,
            mip,
            mode,
            address: [d.AddressU.0 as u32, d.AddressV.0 as u32, d.AddressW.0 as u32],
            min_lod: d.MinLOD,
            max_lod: d.MaxLOD,
            bias: d.MipLODBias,
            max_anisotropy: d.MaxAnisotropy,
            compare: d.ComparisonFunc.0 as u32,
            border: d.BorderColor,
            ..Default::default()
        })
    }
}

fn lod_u4_8(v: f32) -> Option<u32> {
    if v.is_nan() {
        return None;
    }
    Some(((v.max(0.0) * 256.0) as u32).min(0xFFF))
}

fn signed_fixed(v: f32, frac: u32, bits: u32, lo: f32, hi: f32) -> Option<u32> {
    if !(v >= lo && v < hi) {
        return None;
    }
    Some(((v * (1u32 << frac) as f32) as i32 as u32) & ((1u32 << bits) - 1))
}

pub fn sampler_words(s: &SamplerFields) -> Words {
    let mut w = Words::default();
    if h90_words_off() {
        return w;
    }
    let clamp = |a: u32| -> Option<u32> { [0u32, 1, 2, 6, 3, 4, 7, 5].get(a.checked_sub(1)? as usize).copied() };
    for (k, a) in s.address.iter().enumerate() {
        if let Some(c) = clamp(*a) {
            w.set(0, 3 * k as u32, 3, c);
        }
    }
    if s.max_anisotropy <= 16 {
        w.set(0, 9, 3, s.max_anisotropy.max(1).ilog2());
    }
    if (1..=8).contains(&s.compare) {
        w.set(0, 12, 3, s.compare - 1);
    }
    let known_flags = 0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x100;
    let flags_known = s.flags & !known_flags == 0;
    let flag = |f: u32| u32::from(s.flags & f != 0);
    if flags_known {
        w.set(0, 15, 1, flag(0x1));
        w.set(0, 19, 1, flag(0x4));
        w.set(0, 20, 1, flag(0x8));
        w.set(0, 27, 1, flag(0x2));
        w.set(0, 28, 1, flag(0x20));
        w.set(2, 28, 1, 1 - flag(0x10));
        w.set(2, 29, 1, 0);
    }
    if s.anisotropy_threshold <= 7 {
        w.set(0, 16, 3, s.anisotropy_threshold);
    }
    if s.anisotropy_bias >= 0.0 && s.anisotropy_bias < 2.0 {
        w.set(0, 21, 6, (s.anisotropy_bias * 32.0) as u32);
    }
    if s.mode <= 2 {
        w.set(0, 29, 2, s.mode);
    }
    w.set(0, 31, 1, 0);
    if let Some(v) = lod_u4_8(s.min_lod) {
        w.set(1, 0, 12, v);
    }
    if let Some(v) = lod_u4_8(s.max_lod) {
        w.set(1, 12, 12, v);
    }
    if s.perf_mip <= 15 {
        w.set(1, 24, 4, s.perf_mip);
    }
    if s.perf_z <= 15 {
        w.set(1, 28, 4, s.perf_z);
    }
    if let Some(v) = signed_fixed(s.bias, 8, 14, -16.0, 16.0) {
        w.set(2, 0, 14, v);
    }
    if let Some(v) = signed_fixed(s.bias_secondary, 4, 6, -1.9375, 2.0) {
        w.set(2, 14, 6, v);
    }
    if s.mag <= 3 {
        w.set(2, 20, 2, s.mag);
    }
    if s.min <= 3 {
        w.set(2, 22, 2, s.min);
    }
    if s.z <= 2 {
        w.set(2, 24, 2, s.z);
    }
    if s.mip <= 2 {
        w.set(2, 26, 2, s.mip);
    }
    w.set(2, 30, 2, 0);
    let ty = match s.border {
        [0.0, 0.0, 0.0, 0.0] => Some(0),
        [0.0, 0.0, 0.0, 1.0] => Some(1),
        [1.0, 1.0, 1.0, 1.0] => Some(2),
        _ => None,
    };
    if let Some(t) = ty {
        w.set(3, 0, 30, 0);
        w.set(3, 30, 2, t);
    }
    w
}

static SAMPLER_WORDS: std::sync::Mutex<Option<std::collections::HashMap<u64, Words>>> = std::sync::Mutex::new(None);

pub fn note_sampler(number: u64, fields: Option<SamplerFields>) {
    let mut m = SAMPLER_WORDS.lock().unwrap();
    let m = m.get_or_insert_with(std::collections::HashMap::new);
    match fields {
        Some(f) => {
            m.insert(number, sampler_words(&f));
        }
        None => {
            m.remove(&number);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn texture_words(width: u64, height: u32, depth_or_array: u32, mips: u32, samples: u32, ty: u32, base: u32, levels: u32, first: u32, size: u32) -> Words {
    let mut w = Words::default();
    let wm1 = (width.max(1) - 1) as u32;
    let hm1 = height.max(1) - 1;
    w.set(1, 30, 2, wm1 & 3);
    w.set(2, 0, 14, wm1 >> 2);
    w.set(2, 14, 16, hm1);
    w.set(2, 30, 1, 0);
    w.set(2, 31, 1, 1);
    w.nonzero[1] = 0x1FF << 20;
    let msaa = matches!(ty, 14 | 15);
    if msaa {
        w.set(3, 12, 4, 0);
        w.set(3, 16, 4, samples.max(1).trailing_zeros());
        w.set(5, 4, 4, samples.max(1));
    } else {
        let last = if levels == u32::MAX { mips.max(1) - 1 } else { base + levels.max(1) - 1 };
        w.set(3, 12, 4, base);
        w.set(3, 16, 4, last);
        w.set(5, 4, 4, mips.max(1) - 1);
    }
    w.set(3, 28, 4, ty);
    match ty {
        10 => w.set(4, 0, 13, depth_or_array.max(1) - 1),
        11 | 12 | 13 | 15 if ty != 11 || !h90_words_off() => {
            let n = if size == u32::MAX { depth_or_array.saturating_sub(first) } else { size };
            w.set(4, 0, 13, first + n.max(1) - 1);
            w.set(4, 16, 13, first);
        }
        _ => {}
    }
    w
}

fn plain_type(two_d: bool) -> u32 {
    match (two_d, h90_words_off()) {
        (true, false) => 13,
        (true, true) => 9,
        (false, false) => 12,
        (false, true) => 8,
    }
}

fn texture_extras(w: &mut Words, uav: bool, ty: u32, min_lod: f32, tiled: bool) {
    if h90_words_off() || matches!(ty, 14 | 15) {
        return;
    }
    if let Some(v) = lod_u4_8(min_lod) {
        w.set(1, 8, 12, v);
    }
    if !tiled {
        return;
    }
    if w.known[4] & 0x1FFF != 0 || ty == 13 || ty == 12 {
        w.set(4, 13, 3, 0);
        w.set(4, 29, 3, 0);
        if ty == 10 && !uav {
            w.set(4, 16, 13, 0);
        }
    }
    let max_mip = w.w[5] >> 4 & 0xF;
    let pitch = u32::from(uav && ty == 10);
    let perf = if uav { 0x8000_0000 } else { 0x8040_0000 };
    w.set(5, 0, 32, perf | max_mip << 4 | pitch);
}

pub fn buffer_words(va: u64, view: (u64, u32, u32, u32, u32)) -> Words {
    let (first, n, structure_stride, flags, format) = view;
    let mut w = Words::default();
    let mut base = |w: &mut Words, a: u64| {
        w.set(0, 0, 32, a as u32);
        w.set(1, 0, 16, ((a >> 32) & 0xFFFF) as u32);
    };
    let fields = if flags & 1 != 0 {
        base(&mut w, va + first * 4);
        (n as u64).checked_mul(4).filter(|b| *b <= u32::MAX as u64).map(|b| (0, b as u32))
    } else if flags & 2 != 0 && structure_stride != 0 {
        base(&mut w, va + first);
        Some((structure_stride, n))
    } else if flags & 2 != 0 {
        match translate::vertex_format_bytes(format).filter(|_| first == 0) {
            Some(e) => {
                base(&mut w, va);
                Some((e, n))
            }
            None => None,
        }
    } else if structure_stride != 0 {
        base(&mut w, va + first * structure_stride as u64);
        Some((structure_stride, n))
    } else {
        match translate::vertex_format_bytes(format) {
            Some(e) => {
                base(&mut w, va + first * e as u64);
                Some((e, n))
            }
            None => {
                if first == 0 {
                    base(&mut w, va);
                }
                None
            }
        }
    };
    if let Some((stride, records)) = fields.filter(|f| f.0 < 16384) {
        w.set(1, 16, 14, stride);
        w.set(2, 0, 32, records);
    }
    w.set(1, 31, 1, 0);
    if !cache_swizzle_unknown() {
        w.set(1, 30, 1, 0);
    }
    w
}

pub fn buffer_dword3(view: (u32, u32, u32), uav: bool) -> Option<u32> {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *OFF.get_or_init(|| std::env::var_os("BLACKBEBE_DWORD3").is_some_and(|v| v == "unknown")) {
        return None;
    }
    let (structure_stride, flags, format) = view;
    if flags & 1 != 0 {
        return Some(0x3101_4204);
    }
    if flags & 2 == 0 && structure_stride != 0 {
        return Some(if uav { 0x1101_4000 } else { 0x1101_4fac });
    }
    Some(match format {
        41 => 0x1101_6204,
        42 => 0x1101_4204,
        43 => 0x1101_5204,
        54 => 0x1100_d204,
        57 => 0x1100_b204,
        59 => 0x1100_c204,
        61 => 0x1100_1204,
        62 => 0x1100_5204,
        16 => 0x1104_022c,
        17 => 0x1103_e22c,
        18 => 0x1103_f22c,
        34 => 0x1101_d22c,
        36 => 0x1101_b22c,
        38 => 0x1101_c22c,
        2 => 0x1104_dfac,
        3 => 0x1104_bfac,
        4 => 0x1104_cfac,
        10 => 0x1104_7fac,
        12 => 0x1104_5fac,
        28 => 0x1103_8fac,
        24 => 0x1103_2fac,
        26 => 0x1102_43ac,
        _ => return None,
    })
}

fn with_dword3(mut w: Words, view: (u32, u32, u32), uav: bool) -> Words {
    if let Some(d) = buffer_dword3(view, uav) {
        w.set(3, 0, 32, d);
    }
    w
}

fn cache_swizzle_unknown() -> bool {
    static U: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *U.get_or_init(|| std::env::var_os("BLACKBEBE_CACHE_SWIZZLE").is_some_and(|v| v == "unknown"))
}

pub fn console_words(slot: u64) -> Result<Words, String> {
    use crate::descriptors::*;
    let (kind, n) = unsafe { read_record(slot) }.ok_or_else(|| format!("no descriptor record at {slot:#x} (its dwords are read as values)"))?;
    match kind {
        KIND_CBV => cbv(n).map(|(va, size)| cbv_words(va, size)).ok_or_else(|| "an unknown constant buffer view".into()),
        KIND_SRV | KIND_UAV => {
            let (res, desc) = view_desc(kind, n).ok_or("a view with no recorded description")?;
            if res == 0 {
                return Ok(Words::null());
            }
            let desc = desc.ok_or("a view made without a description (its fields are not derived)")?;
            let Some((r, rs_va)) = crate::resource::with_live(res, |s| (s.desc, s.va)) else {
                return Err("a view of a resource the title has released (a stale descriptor)".into());
            };
            let (w, h, da, mips, samples) = (r.width, r.height, r.depth_or_array_size as u32, r.mip_levels as u32, r.sample_count);
            let tiled = r.layout == 0;
            let (t1, t2) = (plain_type(false), plain_type(true));
            let srv = |x: Words, ty: u32, base: u32, clamp: f32| {
                let mut x = x;
                texture_extras(&mut x, false, ty, (base as f32).max(clamp), tiled);
                x
            };
            let uav = |x: Words, ty: u32, slice: u32| {
                let mut x = x;
                texture_extras(&mut x, true, ty, slice as f32, tiled);
                x
            };
            unsafe {
                match desc {
                    ViewDesc::Srv(v) => match v.ViewDimension.0 {
                        1 => {
                            let b = v.Anonymous.Buffer;
                            Ok(with_dword3(buffer_words(rs_va, (b.FirstElement, b.NumElements, b.StructureByteStride, b.Flags.0 as u32, v.Format.0 as u32)), (b.StructureByteStride, b.Flags.0 as u32, v.Format.0 as u32), false))
                        }
                        2 => { let t = v.Anonymous.Texture1D; Ok(srv(texture_words(w, 1, da, mips, samples, t1, t.MostDetailedMip, t.MipLevels, 0, 1), t1, t.MostDetailedMip, t.ResourceMinLODClamp)) }
                        3 => { let t = v.Anonymous.Texture1DArray; Ok(srv(texture_words(w, 1, da, mips, samples, 12, t.MostDetailedMip, t.MipLevels, t.FirstArraySlice, t.ArraySize), 12, t.MostDetailedMip, t.ResourceMinLODClamp)) }
                        4 => { let t = v.Anonymous.Texture2D; Ok(srv(texture_words(w, h, da, mips, samples, t2, t.MostDetailedMip, t.MipLevels, 0, 1), t2, t.MostDetailedMip, t.ResourceMinLODClamp)) }
                        5 => { let t = v.Anonymous.Texture2DArray; Ok(srv(texture_words(w, h, da, mips, samples, 13, t.MostDetailedMip, t.MipLevels, t.FirstArraySlice, t.ArraySize), 13, t.MostDetailedMip, t.ResourceMinLODClamp)) }
                        6 => Ok(texture_words(w, h, da, mips, samples, 14, 0, 1, 0, 1)),
                        7 => { let t = v.Anonymous.Texture2DMSArray; Ok(texture_words(w, h, da, mips, samples, 15, 0, 1, t.FirstArraySlice, t.ArraySize)) }
                        8 => { let t = v.Anonymous.Texture3D; Ok(srv(texture_words(w, h, da, mips, samples, 10, t.MostDetailedMip, t.MipLevels, 0, 1), 10, t.MostDetailedMip, t.ResourceMinLODClamp)) }
                        9 => { let t = v.Anonymous.TextureCube; Ok(srv(texture_words(w, h, da, mips, samples, 11, t.MostDetailedMip, t.MipLevels, 0, 6), 11, t.MostDetailedMip, t.ResourceMinLODClamp)) }
                        10 if !h90_words_off() => {
                            let t = v.Anonymous.TextureCubeArray;
                            let n = t.NumCubes.checked_mul(6).filter(|_| t.NumCubes != u32::MAX);
                            let mut x = srv(texture_words(w, h, da, mips, samples, 11, t.MostDetailedMip, t.MipLevels, t.First2DArrayFace, n.unwrap_or(1)), 11, t.MostDetailedMip, t.ResourceMinLODClamp);
                            if n.is_none() {
                                x.known[4] = 0;
                            }
                            Ok(x)
                        }
                        d => Err(format!("the console words of a shader resource view of dimension {d} are not written yet")),
                    },
                    ViewDesc::Uav(v) => match v.ViewDimension.0 {
                        1 => {
                            let b = v.Anonymous.Buffer;
                            Ok(with_dword3(buffer_words(rs_va, (b.FirstElement, b.NumElements, b.StructureByteStride, b.Flags.0 as u32, v.Format.0 as u32)), (b.StructureByteStride, b.Flags.0 as u32, v.Format.0 as u32), true))
                        }
                        2 => { let t = v.Anonymous.Texture1D; Ok(uav(texture_words(w, 1, da, mips, samples, t1, t.MipSlice, 1, 0, 1), t1, t.MipSlice)) }
                        3 => { let t = v.Anonymous.Texture1DArray; Ok(uav(texture_words(w, 1, da, mips, samples, 12, t.MipSlice, 1, t.FirstArraySlice, t.ArraySize), 12, t.MipSlice)) }
                        4 => { let t = v.Anonymous.Texture2D; Ok(uav(texture_words(w, h, da, mips, samples, t2, t.MipSlice, 1, 0, 1), t2, t.MipSlice)) }
                        5 => { let t = v.Anonymous.Texture2DArray; Ok(uav(texture_words(w, h, da, mips, samples, 13, t.MipSlice, 1, t.FirstArraySlice, t.ArraySize), 13, t.MipSlice)) }
                        8 => {
                            let t = v.Anonymous.Texture3D;
                            let mut x = texture_words(w, h, da, mips, samples, 10, t.MipSlice, 1, 0, 1);
                            x.known[4] = 0;
                            if !h90_words_off() {
                                let level = (da >> t.MipSlice.min(31)).max(1);
                                let last = if t.WSize == u32::MAX { level - 1 } else { t.FirstWSlice + t.WSize.max(1) - 1 };
                                x.set(4, 0, 13, last);
                                x.set(4, 16, 13, t.FirstWSlice);
                            }
                            Ok(uav(x, 10, t.MipSlice))
                        }
                        d => Err(format!("the console words of an unordered access view of dimension {d} are not written yet")),
                    },
                }
            }
        }
        KIND_SAMPLER => SAMPLER_WORDS
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|m| m.get(&n).copied())
            .ok_or_else(|| "a sampler's dwords read as values are not known (its description was not recorded)".into()),
        k => Err(format!("the dwords of a descriptor of kind {k} read as values")),
    }
}

pub(super) fn resolve_words(pc: &Pc, k: usize, slot: u64, t: &Translation) -> Result<(u32, u32), String> {
    let reads = t.word_reads.get(&k).cloned().unwrap_or_default();
    let used = reads.bits.iter().any(|b| *b != 0) || !reads.zero.is_empty();
    let words = if used {
        let w = console_words(slot)?;
        w.check(&reads)?;
        w.served(&reads)
    } else {
        [0; 8]
    };
    let at = pc.alloc(256, 256).ok_or("no room in the upload ring")?;
    unsafe { std::ptr::copy_nonoverlapping(words.as_ptr() as *const u8, at.cpu as *mut u8, 32) };
    Ok((pc.raw_view(&at, 32), 0))
}

pub(super) fn draw_desc_word(slot: u64, word: u8) -> Result<u32, String> {
    let w = console_words(slot)?;
    let k = word as usize & 7;
    if w.known[k] != u32::MAX {
        return Err(format!("dword {k} of a descriptor is needed when the draw is made and is not fully known"));
    }
    Ok(w.w[k])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_addresses_map_to_mirror_indices_by_arithmetic() {
        let heaps = [(0x8000_0000u64, 1_245_184usize * 32, 0u32), (0x8b9d_0000, 3128 * 32, 0), (0x8b91_0000, 128 * 16, 1), (0x8b90_0000, 128 * 16, 1), (0x8b92_0000, 4096 * 112, 2)];
        let m = plan(&heaps, &[0x8000_0000, 0x8b90_0000], 1 << 19, 2048, VIEWS_MAX).unwrap();
        assert_eq!((m.view_base, m.view_slots, m.pages()), (0x8000_0000, 1_245_184, 608));
        assert_eq!((m.pool_first, m.pool_pages), (1 << 19, 232));
        assert_eq!(m.nulls, (1 << 19) + 232 * 2048);
        assert_eq!(m.page_table, m.nulls + 7);
        assert!(m.views_total() <= VIEWS_MAX);
        assert_eq!((m.sampler_base, m.sampler_slots, m.sampler_first, m.null_sampler), (0x8b90_0000, 128, 2048 - 129, 2047));
        let mut pt = vec![u32::MAX; 608];
        pt[0] = m.pool_first + 2048;
        pt[5] = m.pool_first;
        assert_eq!(slot_index(&m, &pt, 0x8000_0000), Some(m.pool_first + 2048));
        assert_eq!(slot_index(&m, &pt, 0x8000_0000 + 32 * 1000 + 16), Some(m.pool_first + 2048 + 1000));
        assert_eq!(slot_index(&m, &pt, 0x8000_0000 + 5 * 65536 + 32 * 7), Some(m.pool_first + 7));
        assert_eq!(slot_index(&m, &pt, 0x8000_0000 + 2 * 65536), None, "a page not mirrored");
        assert_eq!(slot_index(&m, &pt, 0x8000_0000 + 32 * 1_245_184), None);
        assert_eq!(slot_index(&m, &pt, 0x7FFF_FFE0), None);
        let small = [(0x1000_0000u64, 100_000usize * 32, 0u32)];
        assert_eq!(plan(&small, &[0x1000_0000], 1 << 19, 2048, VIEWS_MAX).unwrap().pool_pages, 49);
        let big = [(0x1000u64, 64usize, 0u32), (0x9000_0000, 2000 * 16, 1)];
        assert_eq!(plan(&big, &[0x1000, 0x9000_0000], 1 << 19, 2048, VIEWS_MAX).unwrap().sampler_slots, 0);
        assert_eq!(plan(&[], &[], 1 << 19, 2048, VIEWS_MAX), None);
        assert_eq!(plan(&heaps, &[], 1 << 19, 2048, VIEWS_MAX), None);
        assert_eq!(plan(&heaps, &[0x8000_0000], 1 << 19, 2048, (1 << 19) + 100), None);
        assert_eq!(m.with_pool(10).views_total(), (1 << 19) + 10 * 2048 + 9);
        assert_eq!(m.with_pool(10).words_view(), m.with_pool(10).page_table + 1);
    }

    #[test]
    fn changed_slots_finds_rewritten_records_only() {
        let mut mem = vec![0u8; 32 * 8];
        let mut cache: Vec<[u64; 3]> = Vec::new();
        assert_eq!(changed_slots::<3>(&mem, 32, &mut cache).len(), 8, "first sync: every slot");
        assert!(changed_slots::<3>(&mem, 32, &mut cache).is_empty());
        mem[3 * 32 + 9] = 1;
        mem[5 * 32 + 20] = 7;
        mem[6 * 32 + 28] = 7;
        assert_eq!(changed_slots::<3>(&mem, 32, &mut cache), vec![3, 5]);
    }

    #[test]
    fn held_views_are_made_a_few_per_sync() {
        let mut later = std::collections::VecDeque::new();
        let mut queued = std::collections::HashSet::new();
        for k in (0..23_840u32).chain([7]) {
            if queued.insert(k) {
                later.push_back(k);
            }
        }
        assert_eq!(later.len(), 23_840);
        let first = take_later(&mut later, &mut queued, MAKES_PER_SYNC, || true);
        assert_eq!(first, (0..MAKES_PER_SYNC as u32).collect::<Vec<_>>());
        assert!(!queued.contains(&0) && queued.contains(&(MAKES_PER_SYNC as u32)));
        assert!(take_later(&mut later, &mut queued, MAKES_PER_SYNC, || false).is_empty());
        assert_eq!(later.len(), 23_840 - MAKES_PER_SYNC);
        let mut left = 3;
        let some = take_later(&mut later, &mut queued, MAKES_PER_SYNC, || {
            left -= 1;
            left >= 0
        });
        assert_eq!(some.len(), 3);
        let mut syncs = 2;
        while !later.is_empty() {
            assert!(take_later(&mut later, &mut queued, MAKES_PER_SYNC, || true).len() <= MAKES_PER_SYNC);
            syncs += 1;
        }
        assert!(queued.is_empty());
        println!("23,840 held views made over {syncs} syncs at {MAKES_PER_SYNC} a sync");
    }

    #[test]
    fn pages_with_records_and_the_cost_line() {
        let mut mem = vec![0u8; 32 * (PAGE_SLOTS as usize * 3 + 5)];
        assert_eq!(pages_with_records(&mem), 0);
        let magic = crate::descriptors::MAGIC.to_le_bytes();
        mem[32 * (PAGE_SLOTS as usize - 1)..][..4].copy_from_slice(&magic);
        mem[32 * (PAGE_SLOTS as usize * 3)..][..4].copy_from_slice(&magic);
        assert_eq!(pages_with_records(&mem), 2);
        mem[32 * PAGE_SLOTS as usize + 4..][..4].copy_from_slice(&magic);
        assert_eq!(pages_with_records(&mem), 2);
        let c = SyncCost { syncs: 4, us: 8000, us_max: 3500, us_scan: 2000, written: 40, null_kept: 8, words_skipped: 4, ring_frame_max: 40_500, ..Default::default() };
        let l = c.line(1 << 19);
        assert!(l.contains("2.00 ms a sync (most 3.50 ms; the scan 0.50 ms), 10 slots written a sync, 2 null views already in place"), "{l}");
        assert!(l.contains("at most 40500 of a ring of 524288 (12.9 frames)"), "{l}");
        assert!(SyncCost::default().line(1 << 19).contains("(- frames)"));
    }

    #[test]
    fn put_keeps_mirrored_slots_exact_on_the_card() {
        crate::dxc::WAIT_FULLY.with(|w| w.set(true));
        unsafe {
            let mut dev: Option<ID3D12Device> = None;
            if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev).is_err() {
                println!("skipped: no device");
                return;
            }
            let dev = dev.unwrap();
            let buf = |w: u64, t: D3D12_HEAP_TYPE, s: D3D12_RESOURCE_STATES, f: D3D12_RESOURCE_FLAGS| {
                let d = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: w, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, Flags: f, ..Default::default() };
                let mut r: Option<ID3D12Resource> = None;
                dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: t, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &d, s, None, &mut r).unwrap();
                r.unwrap()
            };
            let td = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D, Width: 1, Height: 1, DepthOrArraySize: 1, MipLevels: 1, Format: DXGI_FORMAT_R32G32B32A32_FLOAT, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, ..Default::default() };
            let tex = |_: u32| {
                let mut t: Option<ID3D12Resource> = None;
                dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut t).unwrap();
                t.unwrap()
            };
            let (ta, tb) = (tex(0), tex(1));
            let up = buf(1024, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_FLAG_NONE);
            let mut p = std::ptr::null_mut();
            up.Map(0, None, Some(&mut p)).unwrap();
            (p as *mut [f32; 4]).write([1.0, 2.0, 3.0, 4.0]);
            (p as *mut u8).add(512).cast::<[f32; 4]>().write([5.0, 6.0, 7.0, 8.0]);
            up.Unmap(0, None);
            const SLOTS: u32 = 4;
            let out = buf(SLOTS as u64 * 16, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
            let back = buf(SLOTS as u64 * 16, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_FLAG_NONE);
            let heap = |n: u32, f: D3D12_DESCRIPTOR_HEAP_FLAGS| -> ID3D12DescriptorHeap { dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: n, Flags: f, NodeMask: 0 }).unwrap() };
            let views = heap(70_000, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE);
            let staging = heap(2, D3D12_DESCRIPTOR_HEAP_FLAG_NONE);
            let step = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
            let at = |h: &ID3D12DescriptorHeap, k: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: h.GetCPUDescriptorHandleForHeapStart().ptr + k * step };
            let srv = D3D12_SHADER_RESOURCE_VIEW_DESC { Format: DXGI_FORMAT_R32G32B32A32_FLOAT, ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D, Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING, Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() } } };
            dev.CreateShaderResourceView(&ta, Some(&srv), at(&staging, 0));
            dev.CreateShaderResourceView(&tb, Some(&srv), at(&staging, 1));
            let (a, b) = (at(&staging, 0), at(&staging, 1));
            let mut held = [NOT_NULL; SLOTS as usize];
            let mut calls = Vec::new();
            let mut put_at = |k: usize, v: Put| calls.push(put(&dev, at(&views, k), &mut held[k], v));
            put_at(0, Put::Copy(a));
            put_at(0, Put::Null(3));
            put_at(0, Put::Null(3));
            put_at(0, Put::Copy(b));
            put_at(1, Put::Null(3));
            put_at(1, Put::Null(3));
            put_at(1, Put::Null(0));
            put_at(1, Put::Null(3));
            put_at(2, Put::Copy(a));
            put_at(2, Put::Copy(a));
            put_at(3, Put::Null(3));
            put_at(3, Put::Srv(&ta, &srv));
            put_at(3, Put::Null(3));
            assert_eq!(calls, [true, true, false, true, true, false, true, true, true, true, true, true, true]);
            assert_eq!(held, [NOT_NULL, 3, NOT_NULL, 3]);
            let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC { Format: DXGI_FORMAT_UNKNOWN, ViewDimension: D3D12_UAV_DIMENSION_BUFFER, Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Buffer: D3D12_BUFFER_UAV { FirstElement: 0, NumElements: SLOTS, StructureByteStride: 16, ..Default::default() } } };
            dev.CreateUnorderedAccessView(&out, None, Some(&uav), at(&views, SLOTS as usize));
            const CS: &str = "[numthreads(4, 1, 1)] void main(uint3 id : SV_DispatchThreadID) { RWStructuredBuffer<float4> o = ResourceDescriptorHeap[4]; Texture2D<float4> t = ResourceDescriptorHeap[NonUniformResourceIndex(id.x)]; o[id.x] = t.Load(int3(0, 0, 0)); }";
            let cs = crate::dxc::compile(CS, "cs_6_6").expect("the shader compiles");
            let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC { Version: D3D_ROOT_SIGNATURE_VERSION_1_1, Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 { Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 { Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED, ..Default::default() } } };
            let mut blob = None;
            D3D12SerializeVersionedRootSignature(&desc, &mut blob, None).unwrap();
            let blob = blob.unwrap();
            let root: ID3D12RootSignature = dev.CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())).unwrap();
            let pso: ID3D12PipelineState = dev.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC { pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())), CS: D3D12_SHADER_BYTECODE { pShaderBytecode: cs.as_ptr() as *const _, BytecodeLength: cs.len() }, ..Default::default() }).unwrap();
            let queue: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).unwrap();
            let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList = dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
            for (t, off) in [(&ta, 0u64), (&tb, 512)] {
                let fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT { Offset: off, Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: DXGI_FORMAT_R32G32B32A32_FLOAT, Width: 1, Height: 1, Depth: 1, RowPitch: 256 } };
                let dst = D3D12_TEXTURE_COPY_LOCATION { pResource: std::mem::transmute_copy(t), Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 } };
                let src = D3D12_TEXTURE_COPY_LOCATION { pResource: std::mem::transmute_copy(&up), Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp } };
                list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
            }
            let barrier = |r: &ID3D12Resource, a: D3D12_RESOURCE_STATES, b: D3D12_RESOURCE_STATES| D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE, Anonymous: D3D12_RESOURCE_BARRIER_0 { Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER { pResource: std::mem::transmute_copy(r), Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, StateBefore: a, StateAfter: b }) } };
            list.ResourceBarrier(&[barrier(&ta, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE), barrier(&tb, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
            list.SetDescriptorHeaps(&[Some(views.clone())]);
            list.SetComputeRootSignature(&root);
            list.SetPipelineState(&pso);
            list.Dispatch(1, 1, 1);
            list.ResourceBarrier(&[barrier(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            list.CopyBufferRegion(&back, 0, &out, 0, SLOTS as u64 * 16);
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
            let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            queue.Signal(&fence, 1).unwrap();
            fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).unwrap();
            let mut p = std::ptr::null_mut();
            back.Map(0, None, Some(&mut p)).unwrap();
            let v = std::slice::from_raw_parts(p as *const [f32; 4], SLOTS as usize).to_vec();
            back.Unmap(0, None);
            println!("slots read: {v:?}; device removed reason: {:?}", dev.GetDeviceRemovedReason());
            assert_eq!(v, [[5.0, 6.0, 7.0, 8.0], [0.0; 4], [1.0, 2.0, 3.0, 4.0], [0.0; 4]]);
            let mut held = vec![NOT_NULL; 61_500];
            let t = std::time::Instant::now();
            for (k, h) in held.iter_mut().enumerate() {
                put(&dev, at(&views, 8 + k), h, Put::Null(0));
            }
            let made = t.elapsed().as_secs_f64() * 1000.0;
            let t = std::time::Instant::now();
            let mut kept = 0;
            for (k, h) in held.iter_mut().enumerate() {
                kept += !put(&dev, at(&views, 8 + k), h, Put::Null(0)) as usize;
            }
            let skipped = t.elapsed().as_secs_f64() * 1000.0;
            let t = std::time::Instant::now();
            for k in 0..61_500 {
                dev.CopyDescriptorsSimple(1, at(&views, 8 + k), a, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
            }
            let copied = t.elapsed().as_secs_f64() * 1000.0;
            println!("61,500 slots: null views made {made:.2} ms, kept {skipped:.3} ms ({kept} kept), texture views copied {copied:.2} ms");
            assert_eq!(kept, 61_500);
        }
    }

    #[test]
    fn sync_scan_of_the_title_heap_size() {
        let mem = vec![0u8; 1_245_184 * 32];
        let mut cache: Vec<[u64; 3]> = Vec::new();
        changed_slots::<3>(&mem, 32, &mut cache);
        let t = std::time::Instant::now();
        let n = changed_slots::<3>(&mem, 32, &mut cache).len();
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        println!("scan of 1,245,184 unchanged slots: {ms:.2} ms");
        assert_eq!(n, 0);
    }

    #[test]
    fn claim_gives_each_sync_to_one_thread() {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::*};
        let (claimed, done) = (AtomicU64::new(0), AtomicU64::new(0));
        assert_eq!(claim(5, &claimed, &done), Claim::Make);
        assert_eq!(claim(5, &claimed, &done), Claim::Wait(5));
        done.store(5, Release);
        assert_eq!(claim(5, &claimed, &done), Claim::Done);
        assert_eq!(claim(3, &claimed, &done), Claim::Done, "an earlier frame after a later sync: done");
        assert_eq!(claim(7, &claimed, &done), Claim::Make);
        assert_eq!(claim(6, &claimed, &done), Claim::Wait(7), "an earlier frame while a later one syncs: waits for it");
        let (claimed, done) = (AtomicU64::new(0), AtomicU64::new(0));
        let makes: Vec<AtomicUsize> = (0..2001).map(|_| AtomicUsize::new(0)).collect();
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for f in 1..=2000u64 {
                        if claim(f, &claimed, &done) == Claim::Make {
                            makes[f as usize].fetch_add(1, Relaxed);
                            done.fetch_max(f, Release);
                        }
                    }
                });
            }
        });
        assert!(makes[1..].iter().all(|m| m.load(Relaxed) <= 1));
        assert!(makes[1..].iter().map(|m| m.load(Relaxed)).sum::<usize>() >= 1);
    }

    #[test]
    fn wait_synced_returns_when_the_sync_is_done() {
        let seq = 1u64 << 60;
        wait_synced(0);
        let t = std::time::Instant::now();
        std::thread::scope(|s| {
            let h = s.spawn(move || {
                wait_synced(seq);
                std::time::Instant::now()
            });
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(Finish(seq));
            let woke = h.join().unwrap();
            assert!(woke.duration_since(t).as_millis() >= 25);
        });
        let t = std::time::Instant::now();
        wait_synced(seq - 1);
        assert!(t.elapsed().as_millis() < 5);
    }

    #[test]
    fn draws_go_on_while_one_thread_syncs() {
        use std::sync::atomic::{AtomicU64, Ordering::*};
        const SYNC_MS: u64 = 24;
        const FRAMES: u64 = 30;
        const THREADS: usize = 4;
        let base = std::env::var("H79_WORK_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(30u64);
        let next = std::sync::atomic::AtomicUsize::new(0);
        let works: Vec<std::time::Duration> = (0..THREADS).map(|i| std::time::Duration::from_millis(base * (i as u64 + 1) / THREADS as u64)).collect();
        let lock = std::sync::Mutex::new(0u64);
        let waited_before = AtomicU64::new(0);
        let t = std::time::Instant::now();
        let barrier = std::sync::Barrier::new(THREADS);
        std::thread::scope(|s| {
            for _ in 0..THREADS {
                s.spawn(|| {
                    let work = works[next.fetch_add(1, Relaxed) % THREADS];
                    for f in 1..=FRAMES {
                        barrier.wait();
                        let t0 = std::time::Instant::now();
                        let mut g = lock.lock().unwrap();
                        if *g != f {
                            *g = f;
                            std::thread::sleep(std::time::Duration::from_millis(SYNC_MS));
                        } else {
                            waited_before.fetch_add(t0.elapsed().as_micros() as u64, Relaxed);
                        }
                        drop(g);
                        std::thread::sleep(work);
                    }
                });
            }
        });
        let before = t.elapsed();
        let (claimed, done) = (AtomicU64::new(0), AtomicU64::new(0));
        let pair = (std::sync::Mutex::new(()), std::sync::Condvar::new());
        let (waited_draw, waited_submit) = (AtomicU64::new(0), AtomicU64::new(0));
        let t = std::time::Instant::now();
        std::thread::scope(|s| {
            for _ in 0..THREADS {
                s.spawn(|| {
                    let work = works[next.fetch_add(1, Relaxed) % THREADS];
                    for f in 1..=FRAMES {
                        barrier.wait();
                        let t0 = std::time::Instant::now();
                        let need = match claim(f, &claimed, &done) {
                            Claim::Make => {
                                std::thread::sleep(std::time::Duration::from_millis(SYNC_MS));
                                let _g = pair.0.lock().unwrap();
                                done.fetch_max(f, Release);
                                pair.1.notify_all();
                                0
                            }
                            Claim::Wait(s) => {
                                waited_draw.fetch_add(t0.elapsed().as_micros() as u64, Relaxed);
                                s
                            }
                            Claim::Done => 0,
                        };
                        std::thread::sleep(work);
                        let t1 = std::time::Instant::now();
                        let mut g = pair.0.lock().unwrap();
                        while done.load(Acquire) < need {
                            g = pair.1.wait(g).unwrap();
                        }
                        drop(g);
                        if need > 0 {
                            waited_submit.fetch_add(t1.elapsed().as_micros() as u64, Relaxed);
                        }
                    }
                });
            }
        });
        let now = t.elapsed();
        let per = |us: &AtomicU64| us.load(Relaxed) as f64 / FRAMES as f64 / 1000.0;
        println!(
            "{THREADS} threads, {FRAMES} frames, a {SYNC_MS} ms sync: before {:.1} ms a frame ({:.1} ms of draw waits a frame); now {:.1} ms a frame ({:.2} ms of draw waits, {:.1} ms of submission waits a frame)",
            before.as_secs_f64() * 1000.0 / FRAMES as f64,
            per(&waited_before),
            now.as_secs_f64() * 1000.0 / FRAMES as f64,
            per(&waited_draw),
            per(&waited_submit)
        );
        assert!(per(&waited_draw) < 1.0);
        assert!(per(&waited_before) > per(&waited_submit));
        assert!(now.as_secs_f64() <= before.as_secs_f64() * 1.1);
    }

    #[test]
    fn memo_writes_what_resolving_each_slot_writes() {
        unsafe {
            let mut dev: Option<ID3D12Device> = None;
            if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev).is_err() {
                println!("skipped: no device");
                return;
            }
            let dev = dev.unwrap();
            const SLOTS: usize = 100_000;
            let magic = crate::descriptors::MAGIC;
            let mut distinct: Vec<[u32; 6]> = Vec::new();
            for i in 0..300u32 {
                let n = 0x7000_0000u32 + i;
                distinct.push(match i % 6 {
                    0 => [magic, crate::descriptors::KIND_CBV, n, 0, 0, 0],
                    1 => [magic, crate::descriptors::KIND_UAV, n, 0, 0, 0],
                    2 => [magic, 9, n, 0, 0, 0],
                    3 => [magic, crate::descriptors::KIND_SRV, n, 0, 0, 0],
                    4 => [magic, crate::descriptors::KIND_CBV, n, 0, 7, 0],
                    _ => [0, 0, n, 0, 0, 0],
                });
            }
            let mut mem = vec![0u8; SLOTS * 32];
            let mut seed = 0x2545_f491_4f6c_dd1du64;
            for k in 0..SLOTS {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let rec = distinct[(seed % distinct.len() as u64) as usize];
                for (w, v) in rec.iter().enumerate() {
                    mem[k * 32 + w * 4..][..4].copy_from_slice(&v.to_le_bytes());
                }
            }
            let mut cache: Vec<[u64; 3]> = Vec::new();
            let changed = changed_slots::<3>(&mem, 32, &mut cache);
            let heap = || -> ID3D12DescriptorHeap { dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: SLOTS as u32, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE, NodeMask: 0 }).unwrap() };
            let step = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
            let mut out = Vec::new();
            for memoized in [false, true] {
                let h = heap();
                let start = h.GetCPUDescriptorHandleForHeapStart().ptr;
                let mut st = SyncState { held: vec![NOT_NULL; SLOTS], ..Default::default() };
                for k in (0..SLOTS).step_by(3) {
                    put(&dev, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + k * step }, &mut st.held[k], Put::Null(0));
                }
                let mut memo = MemoBox::default();
                memo.start(&dev);
                let (mut hits, mut later, mut calls) = (0u64, 0usize, 0usize);
                let t = std::time::Instant::now();
                for &k in &changed {
                    let slot = mem.as_ptr() as u64 + k as u64 * 32;
                    let mut owned = None;
                    let r = if memoized { resolve_memo(&mut memo, Some(&dev), Some(cache[k as usize]), slot, false, &mut hits, &mut owned) } else { owned.insert(resolve(slot, false)) };
                    let was = st.held[k as usize];
                    let (l, held, called) = apply(&dev, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + k as usize * step }, &mut st, was, r);
                    st.held[k as usize] = held;
                    later += l as usize;
                    calls += called as usize;
                }
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                let bytes = std::slice::from_raw_parts(start as *const u8, SLOTS * step).to_vec();
                println!("{} slots ({} distinct records), memo {memoized}: {ms:.2} ms, {calls} D3D12 calls, {hits} memo hits, {} resolved", changed.len(), distinct.len(), if memoized { memo.map.len() } else { changed.len() });
                out.push((bytes, st.held.clone(), (st.cpu_buffers, st.uav_textures, st.other), later, calls, hits, memo.map.len()));
            }
            let (a, b) = (&out[0], &out[1]);
            assert!(a.0 == b.0, "the PC descriptor bytes differ");
            assert_eq!(a.1, b.1, "held kinds");
            assert_eq!(a.2, b.2, "counters");
            assert_eq!((a.3, a.4), (b.3, b.4), "later flags and D3D12 calls");
            assert_eq!(b.6, distinct.len(), "each distinct record resolved once");
            assert_eq!(b.5 as usize + b.6, SLOTS);
            assert!(a.2.0 > 0 && a.2.1 > 0 && a.2.2 > 0, "every counter exercised: {:?}", a.2);
        }
    }

    #[test]
    fn fills_taken_before_a_worker_sync_are_the_sync_fills() {
        unsafe {
            let mut dev: Option<ID3D12Device> = None;
            if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev).is_err() {
                println!("skipped: no device");
                return;
            }
            let dev = dev.unwrap();
            let h: ID3D12DescriptorHeap = dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: 2, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE, NodeMask: 0 }).unwrap();
            let src = h.GetCPUDescriptorHandleForHeapStart();
            let dst = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: src.ptr + dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize };
            write_null(&dev, src, 3);
            let mut seed = 0x1234_5678_9abc_def1u64;
            let mut rnd = |n: u64| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed % n
            };
            for _ in 0..200 {
                let queued = 64 + rnd(337) as usize;
                let entered: Vec<usize> = (0..rnd(600)).map(|_| 1 + rnd(800) as usize).collect();
                let mut a = SyncState::default();
                for _ in 0..queued {
                    let t = 1 + rnd(800) as usize;
                    if a.unfilled_set.insert(t) {
                        a.unfilled.push(t);
                    }
                }
                if a.unfilled.len() < FILLS_PER_SYNC {
                    continue;
                }
                let mut b = SyncState { unfilled: a.unfilled.clone(), unfilled_set: a.unfilled_set.clone(), ..Default::default() };
                for t in &entered {
                    apply(&dev, dst, &mut a, NOT_NULL, &Resolved::Copy(src, Some(*t)));
                }
                let fills_a: Vec<usize> = a.unfilled.drain(..FILLS_PER_SYNC.min(a.unfilled.len())).collect();
                for r in &fills_a {
                    a.unfilled_set.remove(r);
                }
                let fills_b: Vec<usize> = b.unfilled.drain(..FILLS_PER_SYNC).collect();
                for t in &entered {
                    apply(&dev, dst, &mut b, NOT_NULL, &Resolved::Copy(src, Some(*t)));
                }
                for r in &fills_b {
                    b.unfilled_set.remove(r);
                }
                assert_eq!(fills_a, fills_b);
                assert_eq!(a.unfilled, b.unfilled);
                assert_eq!(a.unfilled_set, b.unfilled_set);
            }
        }
    }

    #[test]
    fn memo_resolves_the_scanned_record() {
        let magic = crate::descriptors::MAGIC as u64;
        let scanned = [magic | (crate::descriptors::KIND_CBV as u64) << 32, 0x7100_0000, 0];
        let now = [magic | (crate::descriptors::KIND_UAV as u64) << 32, 0x7100_0001, 0];
        let mut memo = MemoBox::default();
        let (mut hits, mut owned) = (0, None);
        let r = resolve_memo(&mut memo, None, Some(scanned), now.as_ptr() as u64, false, &mut hits, &mut owned);
        assert!(matches!(r, Resolved::Null(0, NullWhy::Cpu)));
        let mut owned = None;
        let r = resolve_memo(&mut memo, None, None, now.as_ptr() as u64, false, &mut hits, &mut owned);
        assert!(matches!(r, Resolved::Null(3, NullWhy::Uav)));
        let mut owned = None;
        let r = resolve_memo(&mut memo, None, Some(scanned), now.as_ptr() as u64, false, &mut hits, &mut owned);
        assert!(matches!(r, Resolved::Null(0, NullWhy::Cpu)));
        assert_eq!((hits, memo.map.len()), (1, 1));
    }

    #[test]
    fn staged_raw_views_are_the_views_made_in_place() {
        unsafe {
            let mut dev: Option<ID3D12Device> = None;
            if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev).is_err() {
                println!("skipped: no device");
                return;
            }
            let dev = dev.unwrap();
            let d = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: 1 << 20, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..Default::default() };
            let mut buf: Option<ID3D12Resource> = None;
            dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &d, D3D12_RESOURCE_STATE_COMMON, None, &mut buf).unwrap();
            let buf = buf.unwrap();
            let desc = |i: usize| D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Buffer: D3D12_BUFFER_SRV { FirstElement: ((i * 13) % 4096) as u64 * 4, NumElements: 1 + (i % 200) as u32, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW } },
            };
            const N: usize = 4096;
            let step = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
            let heap = |n: usize, f: D3D12_DESCRIPTOR_HEAP_FLAGS| -> ID3D12DescriptorHeap { dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: n as u32, Flags: f, NodeMask: 0 }).unwrap() };
            let (a, b) = (heap(N, D3D12_DESCRIPTOR_HEAP_FLAG_NONE), heap(N, D3D12_DESCRIPTOR_HEAP_FLAG_NONE));
            let at = |h: &ID3D12DescriptorHeap, k: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: h.GetCPUDescriptorHandleForHeapStart().ptr + k * step };
            let mut memo = MemoBox::default();
            memo.start(&dev);
            let mut st = SyncState::default();
            for i in 0..N {
                let mut held = NOT_NULL;
                put(&dev, at(&a, i), &mut held, Put::Srv(&buf, &desc(i)));
                let r = memo.stage(&dev, Resolved::Srv(buf.clone(), desc(i)));
                assert!(matches!(r, Resolved::Staged(..)));
                let (later, held_b, called) = apply(&dev, at(&b, i), &mut st, NOT_NULL, &r);
                assert_eq!((later, held_b, called), (false, NOT_NULL, true));
            }
            let bytes = |h: &ID3D12DescriptorHeap| std::slice::from_raw_parts(h.GetCPUDescriptorHandleForHeapStart().ptr as *const u8, N * step).to_vec();
            assert!(bytes(&a) == bytes(&b), "a staged and copied raw view differs from the view made in place");
            assert!(bytes(&a).iter().any(|b| *b != 0));
            let n = 124_518usize;
            let views = heap(n, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE);
            let t = std::time::Instant::now();
            for k in 0..n {
                let mut held = NOT_NULL;
                let res = buf.clone();
                put(&dev, at(&views, k), &mut held, Put::Srv(&res, &desc(k % (n / 4))));
            }
            let before = t.elapsed().as_secs_f64() * 1000.0;
            memo.start(&dev);
            let mut hits = 0u64;
            let t = std::time::Instant::now();
            for k in 0..n {
                let key = [k as u64 % (n / 4) as u64, 0, 0];
                let MemoBox { map, heap, used } = &mut memo;
                let r = match map.entry(key) {
                    std::collections::hash_map::Entry::Occupied(e) => {
                        hits += 1;
                        e.into_mut()
                    }
                    std::collections::hash_map::Entry::Vacant(v) => v.insert(stage_in(heap, used, &dev, Resolved::Srv(buf.clone(), desc(k % (n / 4))))),
                };
                apply(&dev, at(&views, k), &mut st, NOT_NULL, r);
            }
            let now = t.elapsed().as_secs_f64() * 1000.0;
            println!("{n} raw buffer views ({} distinct): made in place {before:.2} ms, staged once + copied {now:.2} ms ({hits} copies of a staged view)", n / 4);
            assert_eq!(memo.used as usize, n / 4);
        }
    }

    #[test]
    fn slot_write_costs_at_title_size() {
        unsafe {
            let mut dev: Option<ID3D12Device> = None;
            if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev).is_err() {
                println!("skipped: no device");
                return;
            }
            let dev = dev.unwrap();
            let changed = [1_245_184 / 100, 1_245_184 / 10];
            let views: ID3D12DescriptorHeap = dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: changed[1] as u32 + 8, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, NodeMask: 0 }).unwrap();
            let staging: ID3D12DescriptorHeap = dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: 1, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE, NodeMask: 0 }).unwrap();
            let step = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
            let at = |k: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: views.GetCPUDescriptorHandleForHeapStart().ptr + k * step };
            let d = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: 1 << 20, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..Default::default() };
            let mut buf: Option<ID3D12Resource> = None;
            dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &d, D3D12_RESOURCE_STATE_COMMON, None, &mut buf).unwrap();
            let buf = buf.unwrap();
            let td = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D, Width: 4, Height: 4, DepthOrArraySize: 1, MipLevels: 1, Format: DXGI_FORMAT_R8G8B8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, ..Default::default() };
            let mut tex: Option<ID3D12Resource> = None;
            dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_COMMON, None, &mut tex).unwrap();
            let src = staging.GetCPUDescriptorHandleForHeapStart();
            dev.CreateShaderResourceView(tex.as_ref().unwrap(), None, src);
            for n in changed {
                let srv = |k: usize| D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Buffer: D3D12_BUFFER_SRV { FirstElement: (k % 4096) as u64 * 16, NumElements: 64, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW } },
                };
                let mut held = vec![NOT_NULL; n];
                let time = |f: &mut dyn FnMut(usize)| {
                    let t = std::time::Instant::now();
                    for k in 0..n {
                        f(k);
                    }
                    t.elapsed().as_secs_f64() * 1000.0
                };
                let raw = time(&mut |k| {
                    put(&dev, at(k), &mut held[k], Put::Srv(&buf, &srv(k)));
                });
                let copy = time(&mut |k| {
                    put(&dev, at(k), &mut held[k], Put::Copy(src));
                });
                let null = time(&mut |k| {
                    put(&dev, at(k), &mut held[k], Put::Null(0));
                });
                let kept = time(&mut |k| {
                    put(&dev, at(k), &mut held[k], Put::Null(0));
                });
                let mut memo = Memo::with_capacity_and_hasher(n, FastHash);
                let mut hits = 0u64;
                let mut lookups = 0.0;
                for _ in 0..2 {
                    memo.clear();
                    hits = 0;
                    lookups = time(&mut |k| {
                        let key = [0x5344_4242 | (3u64 << 32), 0x4000_0000 + (k % (n / 4)) as u64, 0];
                        if memo.get(&key).is_some() {
                            hits += 1;
                        } else {
                            memo.insert(key, Resolved::Null(0, NullWhy::Cpu));
                        }
                    });
                }
                println!(
                    "{n} changed slots of 1,245,184: raw buffer views made {raw:.2} ms ({:.3} us each), texture views copied {copy:.2} ms ({:.3} us), null views made {null:.2} ms, kept {kept:.3} ms; memo lookups {lookups:.2} ms ({hits} hits)",
                    raw * 1000.0 / n as f64,
                    copy * 1000.0 / n as f64
                );
            }
        }
    }

    #[test]
    #[ignore]
    fn heap_probe() {
        let mut dev: Option<ID3D12Device> = None;
        unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev) }.expect("a D3D12 device");
        let dev = dev.unwrap();
        println!("device_can: {}", device_can(&dev));
        for n in [(1u32 << 19) + 1_245_184 + NULL_KINDS, 1 << 21, 4_000_000] {
            let r: windows::core::Result<ID3D12DescriptorHeap> = unsafe { dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: n, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, NodeMask: 0 }) };
            println!("shader-visible CBV/SRV/UAV heap of {n}: {}", match r { Ok(_) => "made".to_string(), Err(e) => format!("refused ({e})") });
        }
        let (mut lo, mut hi) = (1u32, 4_000_000u32);
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            let ok = unsafe { dev.CreateDescriptorHeap::<ID3D12DescriptorHeap>(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: mid, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, NodeMask: 0 }) }.is_ok();
            if ok { lo = mid } else { hi = mid }
        }
        println!("largest shader-visible CBV/SRV/UAV heap made: {lo}");
        let m = plan(&[(0x8000_0000u64, 1_245_184usize * 32, 0u32), (0x8b90_0000, 128 * 16, 1)], &[0x8000_0000, 0x8b90_0000], 1 << 19, 2048, VIEWS_MAX).unwrap();
        let ok = unsafe { dev.CreateDescriptorHeap::<ID3D12DescriptorHeap>(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: m.views_total(), Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, NodeMask: 0 }) };
        match ok {
            Ok(views) => {
                let samplers: ID3D12DescriptorHeap = unsafe { dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER, NumDescriptors: 2048, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, NodeMask: 0 }) }.unwrap();
                let (vs, ss) = unsafe { (dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV), dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER)) };
                make_nulls(&dev, &views, vs, &samplers, ss, &m);
                let st = make_page_table(&dev, &views, vs, &m);
                println!("planned heap of {} views ({} pool pages): made, nulls and page table written: {}", m.views_total(), m.pool_pages, st.is_some());
            }
            Err(e) => println!("planned heap of {} views: refused ({e})", m.views_total()),
        }
        let s: windows::core::Result<ID3D12DescriptorHeap> = unsafe { dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER, NumDescriptors: 2048, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, NodeMask: 0 }) };
        println!("shader-visible sampler heap of 2048: {}", if s.is_ok() { "made" } else { "refused" });
    }

    #[test]
    fn cbv_words_follow_the_probe_header() {
        let w = cbv_words(0x0000_0012_3456_7890, 100);
        assert_eq!(w.w[0], 0x3456_7890);
        assert_eq!(w.w[1], 0x0010_0012);
        assert_eq!(w.w[2], 7);
        assert_eq!(w.w[3], 0x0002_403C);
        assert_eq!(&w.known[..4], &[u32::MAX; 4]);
        assert_eq!(&w.known[4..], &[0; 4]);
    }

    #[test]
    fn texture_words_hold_the_size_and_levels_the_title_reads() {
        let w = texture_words(1920, 1080, 1, 11, 1, 9, 2, u32::MAX, 0, 1);
        let width = (((w.w[2] & 0x3FFF) << 2) | (w.w[1] >> 30)) + 1;
        assert_eq!(width, 1920);
        assert_eq!(((w.w[2] >> 14) & 0xFFFF) + 1, 1080);
        assert_eq!((w.w[3] >> 12) & 0xF, 2);
        assert_eq!((w.w[3] >> 16) & 0xF, 10);
        assert_eq!(w.w[3] >> 28, 9);
        assert_eq!(w.w[2] >> 31, 1);
        assert_eq!((w.w[5] >> 4) & 0xF, 10);
        let reads = translate::WordReads { bits: [0, 0xC000_0000, 0x3FFF, 0xF000, 0, 0, 0, 0], zero: vec![(1, u32::MAX)] };
        assert_eq!(w.check(&reads), Ok(()));
        let tiling = translate::WordReads { bits: [0, 0, 0, 0x01F0_0000, 0, 0, 0, 0], zero: vec![] };
        assert!(w.check(&tiling).is_err());
        assert!(w.check(&translate::WordReads { zero: vec![(1, 0x1FF0_0000)], ..Default::default() }).is_ok());
        assert!(w.check(&translate::WordReads { zero: vec![(1, 0xFF)], ..Default::default() }).is_err());
        assert!(Words::null().check(&tiling).is_ok());
        let one = texture_words(1, 1, 1, 1, 1, 9, 0, u32::MAX, 0, 1);
        assert_eq!((one.w[1], one.check(&reads)), (0, Ok(())));
        let up = one.served(&reads);
        assert!(up[1] != 0 && up[1] & 0xC000_0000 == 0 && up[1] & one.known[1] == one.w[1], "{up:x?}");
        assert_eq!((up[2], up[3]), (one.w[2], one.w[3]));
        assert_eq!(Words::null().served(&reads), [0; 8]);
        assert_eq!(one.served(&translate::WordReads { bits: [0, 0xC000_0000, 0, 0, 0, 0, 0, 0], zero: vec![] }), one.w);
        assert_eq!(w.served(&reads)[1] & 0xC000_0000, w.w[1]);
    }

    #[test]
    fn run_words_serve_the_size_fields_exactly() {
        use bb_shader::translate::h37::SERVED;
        let width = |e: [u32; 4]| if e[0] & 1 == 0 { 0 } else { (((e[2] & 0x3FFF) << 2) + (e[1] >> 30) + 1) >> ((e[3] >> 12) & 15) };
        let height = |e: [u32; 4]| ((((e[2] >> 14) & 0xFFFF) + 1) >> ((e[3] >> 12) & 15)).max(1);
        for (w, h, base) in [(1920u64, 1080u32, 0u32), (1920, 1080, 2), (1, 1, 0), (5, 3, 0), (4097, 16, 1), (16384, 16384, 3)] {
            let e = run_words_of(&texture_words(w, h, 1, 12, 1, 9, base, u32::MAX, 0, 1)).unwrap();
            assert_eq!(e[0], 1, "{w}x{h}");
            assert_eq!(width(e), (w as u32) >> base, "{w}x{h} mip {base}");
            assert_eq!(height(e), (h >> base).max(1), "{w}x{h} mip {base}");
            assert_eq!(((e[3] >> 16) & 15) + 1 - ((e[3] >> 12) & 15), 12 - base, "{w}x{h} mip {base}");
            assert!(e[1] & !SERVED[1] == 0 && e[2] & !SERVED[2] == 0 && e[3] & !SERVED[3] == 0, "{e:x?}");
        }
        let e = run_words_of(&Words::null()).unwrap();
        assert_eq!((e, width(e)), ([0; 4], 0));
        let c = cbv_words(0x0000_0001_2345_6000, 256);
        let e = run_words_of(&c).unwrap();
        assert_eq!(e, [1, c.w[1] & SERVED[1], c.w[2] & SERVED[2], c.w[3] & SERVED[3]]);
        let b = buffer_words(0x0000_0001_0000_0010, (1, 1000, 48, 0, 0));
        assert!(run_words_of(&b).is_err(), "{b:x?}");
        assert!(run_words_of(&buffer_words(0x1000, (0, 16, 0, 0, 26))).is_err());
    }

    #[test]
    fn words_table_entries_follow_the_page_pool() {
        use bb_shader::translate::h37::{HEADER, SLOT};
        let m = plan(&[(0x4000_0000, 1_245_184 * 32, 0)], &[0x4000_0000], 1 << 19, 2048, VIEWS_MAX).unwrap();
        assert_eq!((m.words_view(), m.views_total()), (m.page_table + 1, m.page_table + 2));
        assert!(m.views_total() <= VIEWS_MAX);
        let mut table = vec![u32::MAX; m.pages() as usize];
        table[3] = m.pool_first + PAGE_SLOTS;
        let address = m.view_base + 3 * 65536 + 7 * 32;
        let s = slot_index(&m, &table, address).unwrap();
        let q = s - m.pool_first;
        assert_eq!(q, PAGE_SLOTS + 7);
        assert!(q < m.pool_slots());
        assert_eq!(HEADER + q * SLOT, 16 + (2048 + 7) * 16);
        assert!((HEADER as u64 + m.pool_slots() as u64 * SLOT as u64) < 1 << 32);
    }

    #[test]
    fn array_and_buffer_words() {
        let w = texture_words(256, 256, 8, 1, 1, 13, 0, 1, 2, 3);
        assert_eq!(w.w[4] & 0x1FFF, 4);
        assert_eq!((w.w[4] >> 16) & 0x1FFF, 2);
        let b = buffer_words(0x0000_0001_0000_0010, (1, 1000, 48, 0, 0));
        assert_eq!((b.w[0], b.w[1] & 0xFFFF, (b.w[1] >> 16) & 0x3FFF, b.w[2]), (0x40, 1, 48, 1000));
    }

    #[test]
    fn buffer_dword3_is_the_measured_word() {
        let fields = |w: u32| ((w >> 12) & 0x7F, w & 0xFFF, (w >> 28) & 3);
        assert_eq!(fields(buffer_dword3((0, 0, 42), false).unwrap()), (20, 0x204, 1));
        assert_eq!(fields(buffer_dword3((0, 0, 12), true).unwrap()), (69, 0xfac, 1));
        assert_eq!(fields(buffer_dword3((0, 0, 34), false).unwrap()), (29, 0x22c, 1));
        assert_eq!(fields(buffer_dword3((0, 0, 26), false).unwrap()), (36, 0x3ac, 1));
        assert_eq!(buffer_dword3((0, 1, 39), false), Some(0x3101_4204));
        assert_eq!((buffer_dword3((20, 0, 0), false), buffer_dword3((20, 0, 0), true)), (Some(0x1101_4fac), Some(0x1101_4000)));
        assert_eq!(buffer_dword3((32, 2, 12), false), Some(0x1104_5fac));
        assert_eq!(buffer_dword3((0, 0, 6), false), None);
        let w = with_dword3(buffer_words(0x1_2345_6000, (0, 256, 0, 0, 42)), (0, 0, 42), false);
        assert_eq!((w.w[3], w.known[3]), (0x1101_4204, u32::MAX));
        assert_eq!(w.check(&translate::WordReads { bits: [0, 0, 0, 0xCFFF_FFFF, 0, 0, 0, 0], zero: vec![] }), Ok(()));
    }

    #[test]
    fn buffer_words_match_the_offline_device() {
        let measured: [((u64, u32, u32, u32, u32), [u32; 3]); 20] = [
            ((0, 256, 0, 1, 1), [0x23456000, 0x00000001, 0x00000400]),
            ((4, 100, 0, 1, 1), [0x23456010, 0x00000001, 0x00000190]),
            ((0, 1, 0, 1, 1), [0x23456000, 0x00000001, 0x00000004]),
            ((64, 65536, 0, 1, 1), [0x23456100, 0x00000001, 0x00040000]),
            ((0, 256, 20, 0, 0), [0x23456000, 0x00140001, 0x00000100]),
            ((2, 10, 48, 0, 0), [0x23456060, 0x00300001, 0x0000000a]),
            ((5, 7, 4, 0, 0), [0x23456014, 0x00040001, 0x00000007]),
            ((0, 3, 2048, 0, 0), [0x23456000, 0x08000001, 0x00000003]),
            ((0, 256, 0, 0, 42), [0x23456000, 0x00040001, 0x00000100]),
            ((9, 77, 0, 0, 42), [0x23456024, 0x00040001, 0x0000004d]),
            ((5, 100, 0, 0, 12), [0x23456028, 0x00080001, 0x00000064]),
            ((7, 33, 0, 0, 57), [0x2345600e, 0x00020001, 0x00000021]),
            ((3, 1000, 0, 0, 62), [0x23456003, 0x00010001, 0x000003e8]),
            ((1, 16, 0, 0, 2), [0x23456010, 0x00100001, 0x00000010]),
            ((2, 50, 0, 0, 28), [0x23456008, 0x00040001, 0x00000032]),
            ((2, 50, 0, 0, 24), [0x23456008, 0x00040001, 0x00000032]),
            ((0, 4096, 32, 2, 12), [0x23456000, 0x00200001, 0x00001000]),
            ((2, 1000, 12, 2, 41), [0x23456002, 0x000c0001, 0x000003e8]),
            ((64, 10, 32, 2, 12), [0x23456040, 0x00200001, 0x0000000a]),
            ((0, 10, 0, 2, 57), [0x23456000, 0x00020001, 0x0000000a]),
        ];
        for (view, words) in measured {
            let w = buffer_words(0x1_2345_6000, view);
            assert_eq!(&w.known[..3], &[u32::MAX, u32::MAX, u32::MAX], "{view:?}: dwords 0-2 known (cache swizzle [62] as the offline device wrote it: 0)");
            assert_eq!(&w.w[..3], &words, "{view:?}");
            assert_eq!(&w.known[3..], &[0; 5], "{view:?}: dword 3 and words 4-7 stay unknown");
        }
        let w = buffer_words(0x1_2345_6000, (2, 50, 0, 0, 26));
        assert_eq!((w.known[0], w.known[1], w.known[2]), (0, 0xC000_0000, 0));
        let w = buffer_words(0x1_2345_6000, (0, 50, 0, 0, 26));
        assert_eq!((w.known[0], w.known[1], w.known[2]), (u32::MAX, 0xC000_FFFF, 0));
        assert_eq!(buffer_words(0x1_2345_6000, (3, 10, 0, 2, 57)).known[2], 0);
        assert_eq!(buffer_words(0, (0, 0x4000_0000, 0, 1, 1)).known[2], 0);
        let reads = translate::WordReads { bits: [0, 0x3FFF_0000, 0, 0, 0, 0, 0, 0], zero: vec![(1, 0xC000_FFFF)] };
        assert_eq!(buffer_words(0x1_2345_6000, (0, 256, 0, 1, 1)).check(&reads), Ok(()));
        assert_eq!(buffer_words(0x1_2345_6000, (5, 100, 0, 0, 12)).check(&reads), Ok(()));
        let mut part = buffer_words(0x1_2345_6000, (0, 256, 20, 0, 0));
        part.known[1] = 0x3FFF_FFFF;
        assert!(part.check(&translate::WordReads { zero: vec![(1, 0xC000_FFFF)], ..Default::default() }).is_ok(), "address bit 32 is a known 1");
        part.w[1] &= !0xFFFF;
        assert!(part.check(&translate::WordReads { zero: vec![(1, 0xC000_FFFF)], ..Default::default() }).is_err(), "all known bits 0, two unknown");
    }

    fn agrees(what: &str, w: &Words, probe: &[u32], full: &[u32]) {
        for (k, m) in probe.iter().enumerate() {
            assert_eq!(w.w[k] & w.known[k], m & w.known[k], "{what}: dword {k} (known {:#010x})", w.known[k]);
            assert_eq!(w.known[k] & full[k], full[k], "{what}: dword {k} known {:#010x}, wanted {:#010x}", w.known[k], full[k]);
        }
    }

    fn xbase() -> SamplerFields {
        SamplerFields { mag: 1, min: 1, mip: 2, address: [1, 1, 1], max_lod: 15.0, max_anisotropy: 1, compare: 1, ..Default::default() }
    }

    #[test]
    fn sampler_words_match_the_offline_device_x() {
        let all = [u32::MAX; 4];
        let rows: Vec<(&str, SamplerFields, [u32; 4])> = vec![
            ("base", xbase(), [0x00000000, 0x00f00000, 0x18500000, 0x00000000]),
            ("AddressU 2", SamplerFields { address: [2, 1, 1], ..xbase() }, [0x00000001, 0x00f00000, 0x18500000, 0]),
            ("AddressV 4", SamplerFields { address: [1, 4, 1], ..xbase() }, [0x00000030, 0x00f00000, 0x18500000, 0]),
            ("AddressW 5", SamplerFields { address: [1, 1, 5], ..xbase() }, [0x000000c0, 0x00f00000, 0x18500000, 0]),
            ("AddressU 6", SamplerFields { address: [6, 1, 1], ..xbase() }, [0x00000004, 0x00f00000, 0x18500000, 0]),
            ("AddressV 7", SamplerFields { address: [1, 7, 1], ..xbase() }, [0x00000038, 0x00f00000, 0x18500000, 0]),
            ("AddressW 8", SamplerFields { address: [1, 1, 8], ..xbase() }, [0x00000140, 0x00f00000, 0x18500000, 0]),
            ("FilterMag 0", SamplerFields { mag: 0, ..xbase() }, [0, 0x00f00000, 0x18400000, 0]),
            ("FilterMin 3", SamplerFields { min: 3, ..xbase() }, [0, 0x00f00000, 0x18d00000, 0]),
            ("FilterMip 0", SamplerFields { mip: 0, ..xbase() }, [0, 0x00f00000, 0x10500000, 0]),
            ("FilterZ 2", SamplerFields { z: 2, ..xbase() }, [0, 0x00f00000, 0x1a500000, 0]),
            ("FilterMode 2", SamplerFields { mode: 2, ..xbase() }, [0x40000000, 0x00f00000, 0x18500000, 0]),
            ("MaxAnisotropy 0", SamplerFields { max_anisotropy: 0, ..xbase() }, [0, 0x00f00000, 0x18500000, 0]),
            ("MaxAnisotropy 3", SamplerFields { max_anisotropy: 3, ..xbase() }, [0x00000200, 0x00f00000, 0x18500000, 0]),
            ("MaxAnisotropy 9", SamplerFields { max_anisotropy: 9, ..xbase() }, [0x00000600, 0x00f00000, 0x18500000, 0]),
            ("MaxAnisotropy 16 aniso", SamplerFields { max_anisotropy: 16, mag: 3, min: 3, ..xbase() }, [0x00000800, 0x00f00000, 0x18f00000, 0]),
            ("ComparisonFunc 8", SamplerFields { compare: 8, ..xbase() }, [0x00007000, 0x00f00000, 0x18500000, 0]),
            ("MinLOD 15.99", SamplerFields { min_lod: 15.99, ..xbase() }, [0, 0x00f00ffd, 0x18500000, 0]),
            ("MinLOD 0.6", SamplerFields { min_lod: 0.6, ..xbase() }, [0, 0x00f00099, 0x18500000, 0]),
            ("MinLOD 3/512", SamplerFields { min_lod: 3.0 / 512.0, ..xbase() }, [0, 0x00f00001, 0x18500000, 0]),
            ("MinLOD -1", SamplerFields { min_lod: -1.0, ..xbase() }, [0, 0x00f00000, 0x18500000, 0]),
            ("MinLOD 100", SamplerFields { min_lod: 100.0, ..xbase() }, [0, 0x00f00fff, 0x18500000, 0]),
            ("MaxLOD 2.25", SamplerFields { max_lod: 2.25, ..xbase() }, [0, 0x00240000, 0x18500000, 0]),
            ("MaxLOD FLT_MAX", SamplerFields { max_lod: f32::MAX, ..xbase() }, [0, 0x00fff000, 0x18500000, 0]),
            ("MipLODBias -0.5", SamplerFields { bias: -0.5, ..xbase() }, [0, 0x00f00000, 0x18503f80, 0]),
            ("MipLODBias -0.6", SamplerFields { bias: -0.6, ..xbase() }, [0, 0x00f00000, 0x18503f67, 0]),
            ("MipLODBias -3/512", SamplerFields { bias: -3.0 / 512.0, ..xbase() }, [0, 0x00f00000, 0x18503fff, 0]),
            ("MipLODBias 15.99", SamplerFields { bias: 15.99, ..xbase() }, [0, 0x00f00000, 0x18500ffd, 0]),
            ("MipLODBias -16", SamplerFields { bias: -16.0, ..xbase() }, [0, 0x00f00000, 0x18503000, 0]),
            ("MipLODBiasSecondary -0.25", SamplerFields { bias_secondary: -0.25, ..xbase() }, [0, 0x00f00000, 0x185f0000, 0]),
            ("MipLODBiasSecondary -0.1", SamplerFields { bias_secondary: -0.1, ..xbase() }, [0, 0x00f00000, 0x185fc000, 0]),
            ("MipLODBiasSecondary -1.9375", SamplerFields { bias_secondary: -1.9375, ..xbase() }, [0, 0x00f00000, 0x18584000, 0]),
            ("MipLODBiasSecondary 1.99", SamplerFields { bias_secondary: 1.99, ..xbase() }, [0, 0x00f00000, 0x1857c000, 0]),
            ("AnisotropyBias 0.04", SamplerFields { anisotropy_bias: 0.04, ..xbase() }, [0x00200000, 0x00f00000, 0x18500000, 0]),
            ("AnisotropyBias 1.96875", SamplerFields { anisotropy_bias: 1.96875, ..xbase() }, [0x07e00000, 0x00f00000, 0x18500000, 0]),
            ("AnisotropyThreshold 7", SamplerFields { anisotropy_threshold: 7, ..xbase() }, [0x00070000, 0x00f00000, 0x18500000, 0]),
            ("Flags 0x1", SamplerFields { flags: 0x1, ..xbase() }, [0x00008000, 0x00f00000, 0x18500000, 0]),
            ("Flags 0x2", SamplerFields { flags: 0x2, ..xbase() }, [0x08000000, 0x00f00000, 0x18500000, 0]),
            ("Flags 0x4", SamplerFields { flags: 0x4, ..xbase() }, [0x00080000, 0x00f00000, 0x18500000, 0]),
            ("Flags 0x8", SamplerFields { flags: 0x8, ..xbase() }, [0x00100000, 0x00f00000, 0x18500000, 0]),
            ("Flags 0x10", SamplerFields { flags: 0x10, ..xbase() }, [0, 0x00f00000, 0x08500000, 0]),
            ("Flags 0x20", SamplerFields { flags: 0x20, ..xbase() }, [0x10000000, 0x00f00000, 0x18500000, 0]),
            ("Flags 0x100", SamplerFields { flags: 0x100, ..xbase() }, [0, 0x00f00000, 0x18500000, 0]),
            ("PerformanceMip 3", SamplerFields { perf_mip: 3, ..xbase() }, [0, 0x03f00000, 0x18500000, 0]),
            ("PerformanceZ 15", SamplerFields { perf_z: 15, ..xbase() }, [0, 0xf0f00000, 0x18500000, 0]),
            ("Border 0 0 0 1", SamplerFields { address: [4, 4, 4], border: [0.0, 0.0, 0.0, 1.0], ..xbase() }, [0x000001b6, 0x00f00000, 0x18500000, 0x40000000]),
            ("Border (wrap) 1 1 1 1", SamplerFields { border: [1.0; 4], ..xbase() }, [0, 0x00f00000, 0x18500000, 0x80000000]),
            (
                "combo",
                SamplerFields { address: [3, 2, 4], compare: 2, min_lod: 1.5, max_lod: 7.25, bias: -1.75, mag: 0, mip: 1, ..xbase() },
                [0x0000118a, 0x00740180, 0x14403e40, 0x00000000],
            ),
        ];
        for (what, f, probe) in rows {
            agrees(what, &sampler_words(&f), &probe, &all);
        }
        let w = sampler_words(&SamplerFields { border: [1.0, 0.0, 0.0, 1.0], ..xbase() });
        assert_eq!(w.known[3], 0, "a border colour with no measured type");
        let w = sampler_words(&SamplerFields { bias: 31.5, bias_secondary: -2.0, anisotropy_bias: 3.0, max_anisotropy: 17, anisotropy_threshold: 8, ..xbase() });
        assert_eq!((w.known[2] & 0x000F_FFFF, w.known[0] & 0x07E7_0E00), (0, 0));
        let w = sampler_words(&SamplerFields { flags: 0x200, ..xbase() });
        assert_eq!(w.known[2] & (1 << 29), 0, "aniso override with the flag the device refused");
        let w = sampler_words(&SamplerFields { address: [0, 9, 1], compare: 0, ..xbase() });
        assert_eq!((w.known[0] & 0x3F, w.known[0] & 0x7000), (0, 0));
    }

    #[test]
    fn sampler_words_match_the_offline_device_pc() {
        use windows::Win32::Graphics::Direct3D12::*;
        let base = D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            MaxLOD: 15.0,
            ..Default::default()
        };
        let all = [u32::MAX; 4];
        let f = |filter: i32, aniso: u32, cmp: i32| D3D12_SAMPLER_DESC { Filter: D3D12_FILTER(filter), MaxAnisotropy: aniso, ComparisonFunc: D3D12_COMPARISON_FUNC(cmp), ..base };
        let rows: Vec<(&str, D3D12_SAMPLER_DESC, [u32; 4])> = vec![
            ("base", base, [0, 0x00f00000, 0x18500000, 0]),
            ("Filter 0", f(0, 1, 1), [0, 0x00f00000, 0x14000000, 0]),
            ("Filter 0x1", f(1, 1, 1), [0, 0x00f00000, 0x18000000, 0]),
            ("Filter 0x4", f(4, 1, 1), [0, 0x00f00000, 0x14100000, 0]),
            ("Filter 0x10", f(0x10, 1, 1), [0, 0x00f00000, 0x14400000, 0]),
            ("Filter 0x55", f(0x55, 16, 1), [0x00000800, 0x00f00000, 0x18f00000, 0]),
            ("Filter 0x80", f(0x80, 1, 4), [0x00003000, 0x00f00000, 0x14000000, 0]),
            ("Filter 0xd5", f(0xd5, 16, 4), [0x00003800, 0x00f00000, 0x18f00000, 0]),
            ("Filter 0x115", f(0x115, 1, 1), [0x20000000, 0x00f00000, 0x18500000, 0]),
            ("Filter 0x1d5", f(0x1d5, 16, 1), [0x40000800, 0x00f00000, 0x18f00000, 0]),
            ("Filter 0x15 MaxAnisotropy 16", f(0x15, 16, 1), [0x00000800, 0x00f00000, 0x18500000, 0]),
            ("Filter 0x15 ComparisonFunc LESS", f(0x15, 1, 2), [0x00001000, 0x00f00000, 0x18500000, 0]),
            ("Filter 0x115 ComparisonFunc GREATER", f(0x115, 1, 5), [0x20004000, 0x00f00000, 0x18500000, 0]),
            ("Aniso MaxAnisotropy 12", f(0x55, 12, 1), [0x00000600, 0x00f00000, 0x18f00000, 0]),
            ("AddressU 4", D3D12_SAMPLER_DESC { AddressU: D3D12_TEXTURE_ADDRESS_MODE_BORDER, ..base }, [0x00000006, 0x00f00000, 0x18500000, 0]),
            ("MipLODBias -7.3", D3D12_SAMPLER_DESC { MipLODBias: -7.3, ..base }, [0, 0x00f00000, 0x185038b4, 0]),
            ("MaxLOD 7.3", D3D12_SAMPLER_DESC { MaxLOD: 7.3, ..base }, [0, 0x0074c000, 0x18500000, 0]),
            ("Border 1 1 1 1", D3D12_SAMPLER_DESC { AddressU: D3D12_TEXTURE_ADDRESS_MODE_BORDER, AddressV: D3D12_TEXTURE_ADDRESS_MODE_BORDER, AddressW: D3D12_TEXTURE_ADDRESS_MODE_BORDER, BorderColor: [1.0; 4], ..base }, [0x000001b6, 0x00f00000, 0x18500000, 0x80000000]),
        ];
        for (what, d, probe) in rows {
            let s = SamplerFields::from_pc(&d).unwrap_or_else(|| panic!("{what}: filter not taken"));
            agrees(what, &sampler_words(&s), &probe, &all);
        }
        assert!(SamplerFields::from_pc(&f(0x54, 16, 1)).is_none(), "a filter the device refused");
    }

    #[test]
    fn texture_words_match_the_offline_device() {
        let ex = |mut w: Words, uav: bool, ty: u32, lod: f32| {
            texture_extras(&mut w, uav, ty, lod, true);
            w
        };
        let full = [0, 0xC00F_FF00, u32::MAX, 0xF00F_F000, u32::MAX, u32::MAX, 0, 0];
        let rows: Vec<(&str, Words, [u32; 8])> = vec![
            ("SRV 3D all", ex(texture_words(64, 32, 16, 5, 1, 10, 0, u32::MAX, 0, 1), false, 10, 0.0), [0x01000000, 0xc3800000, 0x8007c00f, 0xa0540fac, 0x0000000f, 0x80400040, 0, 0]),
            ("SRV 3D mips 1-2", ex(texture_words(64, 32, 16, 5, 1, 10, 1, 2, 0, 1), false, 10, 1.0), [0x01000000, 0xc3810000, 0x8007c00f, 0xa0521fac, 0x0000000f, 0x80400040, 0, 0]),
            ("SRV 3D min lod clamp 1.5", ex(texture_words(64, 32, 16, 5, 1, 10, 0, u32::MAX, 0, 1), false, 10, 1.5), [0x01000000, 0xc3818000, 0x8007c00f, 0xa0540fac, 0x0000000f, 0x80400040, 0, 0]),
            ("SRV 2D all", ex(texture_words(64, 32, 1, 5, 1, 13, 0, u32::MAX, 0, 1), false, 13, 0.0), [0x01010000, 0xc3800000, 0x8007c00f, 0xd1540fac, 0, 0x80400040, 0, 0]),
            ("SRV 2D mip 2 clamp 1.0", ex(texture_words(64, 32, 1, 5, 1, 13, 2, u32::MAX, 0, 1), false, 13, 2.0), [0x01010000, 0xc3820000, 0x8007c00f, 0xd1542fac, 0, 0x80400040, 0, 0]),
            ("SRV 2D clamp 0.6", ex(texture_words(64, 32, 1, 5, 1, 13, 0, u32::MAX, 0, 1), false, 13, 0.6), [0x01010000, 0xc3809900, 0x8007c00f, 0xd1540fac, 0, 0x80400040, 0, 0]),
            ("UAV 2D mip 1", ex(texture_words(64, 32, 1, 5, 1, 13, 1, 1, 0, 1), true, 13, 1.0), [0x01010000, 0xc3810000, 0x8007c00f, 0xd1511fac, 0, 0x80000040, 0, 0]),
            ("SRV 2D array mips 1-2 slices 3-6", ex(texture_words(64, 32, 12, 5, 1, 13, 1, 2, 3, 4), false, 13, 1.0), [0x01020000, 0xc3810000, 0x8007c00f, 0xd1521fac, 0x00030006, 0x80400040, 0, 0]),
            ("SRV cube", ex(texture_words(64, 64, 12, 5, 1, 11, 0, u32::MAX, 0, 6), false, 11, 0.0), [0x01030000, 0xc3800000, 0x800fc00f, 0xb0540fac, 0x00000005, 0x80400040, 0, 0]),
            ("SRV cube array first 6 n 1", ex(texture_words(64, 64, 12, 5, 1, 11, 0, u32::MAX, 6, 6), false, 11, 0.0), [0x01030000, 0xc3800000, 0x800fc00f, 0xb0540fac, 0x0006000b, 0x80400040, 0, 0]),
            ("SRV 1D", ex(texture_words(64, 1, 6, 5, 1, 12, 0, u32::MAX, 0, 1), false, 12, 0.0), [0x01040000, 0xc3800000, 0x8000000f, 0xc0040fac, 0, 0x80400040, 0, 0]),
            ("SRV 2D 16000x4 R8", ex(texture_words(16000, 4, 1, 1, 1, 13, 0, u32::MAX, 0, 1), false, 13, 0.0), [0x010e0000, 0xc0100000, 0x8000cf9f, 0xd0500204, 0, 0x80400000, 0, 0]),
            ("SRV 2D BC1", ex(texture_words(256, 128, 1, 4, 1, 13, 0, u32::MAX, 0, 1), false, 13, 0.0), [0x012a0000, 0xca900000, 0x801fc03f, 0xd0530fac, 0, 0x80400030, 0, 0]),
            ("SRV 3D 32^3 R16F", ex(texture_words(32, 32, 32, 6, 1, 10, 0, u32::MAX, 0, 1), false, 10, 0.0), [0x01320000, 0xc0d00000, 0x8007c007, 0xa0550204, 0x0000001f, 0x80400050, 0, 0]),
        ];
        for (what, w, probe) in rows {
            agrees(what, &w, &probe, &full);
        }
        let mut u = texture_words(64, 32, 16, 5, 1, 10, 2, 1, 0, 1);
        u.known[4] = 0;
        u.set(4, 0, 13, 3);
        u.set(4, 16, 13, 1);
        agrees("UAV 3D mip 2 from 1", &ex(u, true, 10, 2.0), &[0x01000000, 0xc3820000, 0x8007c00f, 0xa0522fac, 0x00010003, 0x80000041, 0, 0], &full);
        let mut lin = texture_words(64, 32, 1, 5, 1, 13, 0, u32::MAX, 0, 1);
        texture_extras(&mut lin, false, 13, 0.0, false);
        assert_eq!((lin.known[4] & 0xE000_E000, lin.known[5] & !0xF0), (0, 0));
        assert_eq!(plain_type(true), 13);
        assert_eq!(plain_type(false), 12);
    }

    #[test]
    fn run_133_3d_base_array_is_known() {
        let mut w = texture_words(160, 90, 64, 1, 1, 10, 0, u32::MAX, 0, 1);
        texture_extras(&mut w, false, 10, 0.0, true);
        let reads = translate::WordReads { bits: [0, 0, 0, 0, 0x3fff_0000, 0, 0, 0], zero: vec![] };
        assert_eq!(w.check(&reads), Ok(()));
        assert_eq!(w.w[4], 63);
    }
}
