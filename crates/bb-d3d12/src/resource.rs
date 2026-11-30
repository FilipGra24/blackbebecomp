
use crate::object::{self, Header, Kind};
use crate::{Guid, HRESULT, S_OK, slots};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};
use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

pub const SIZE: usize = 24;
const STATE_AT: usize = 16;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ResourceDesc {
    pub dimension: u32,
    pub alignment: u64,
    pub width: u64,
    pub height: u32,
    pub depth_or_array_size: u16,
    pub mip_levels: u16,
    pub format: u32,
    pub sample_count: u32,
    pub sample_quality: u32,
    pub layout: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ResourceDesc1 {
    pub dimension: u32,
    pub alignment: u64,
    pub width: u64,
    pub height: u32,
    pub depth_or_array_size: u16,
    pub mip_levels: u16,
    pub format: u32,
    pub sample_count: u32,
    pub sample_quality: u32,
    pub layout: u32,
    pub flags: u32,
    pub mip_region: [u32; 3],
}

impl ResourceDesc1 {
    pub fn from_desc(d: ResourceDesc) -> ResourceDesc1 {
        ResourceDesc1 {
            dimension: d.dimension,
            alignment: d.alignment,
            width: d.width,
            height: d.height,
            depth_or_array_size: d.depth_or_array_size,
            mip_levels: d.mip_levels,
            format: d.format,
            sample_count: d.sample_count,
            sample_quality: d.sample_quality,
            layout: d.layout,
            flags: d.flags,
            mip_region: [0; 3],
        }
    }

    pub fn desc(&self) -> ResourceDesc {
        ResourceDesc {
            dimension: self.dimension,
            alignment: self.alignment,
            width: self.width,
            height: self.height,
            depth_or_array_size: self.depth_or_array_size,
            mip_levels: self.mip_levels,
            format: self.format,
            sample_count: self.sample_count,
            sample_quality: self.sample_quality,
            layout: self.layout,
            flags: self.flags,
        }
    }
}

const _: () = assert!(std::mem::size_of::<ResourceDesc>() == 56 && std::mem::size_of::<ResourceDesc1>() == 64);

pub const DIMENSION_BUFFER: u32 = 1;

pub struct State {
    pub va: u64,
    pub desc: ResourceDesc1,
    pub initial: u32,
    pub pc: Mutex<Option<ID3D12Resource>>,
    pub committed: Option<(u64, u32)>,
}

pub unsafe fn state(resource: *const Header) -> &'static State {
    unsafe { &*((resource as *const u8).add(STATE_AT) as *const *const State).read() }
}

static LIVE: Mutex<Option<std::collections::HashSet<usize>>> = Mutex::new(None);

static RT_DROPPED: Mutex<BTreeMap<u32, [u64; 2]>> = Mutex::new(BTreeMap::new());

fn note_rt_dropped(console: u32, pc: u32, width: u64, height: u32, depth: u32) {
    let mut m = RT_DROPPED.lock().unwrap();
    let e = m.entry(console).or_insert([0, 0]);
    e[0] += 1;
    if e[0] <= 2 || e[0].is_power_of_two() {
        crate::warn(format_args!("a render target of format {console} (PC format {pc}, {width}x{height}x{depth}) is made without ALLOW_RENDER_TARGET: the PC cannot render to its format; draws into it are refused (; {} of this format so far)", e[0]));
    }
}

pub fn note_rt_draw_refused(console: u32) {
    RT_DROPPED.lock().unwrap().entry(console).or_insert([0, 0])[1] += 1;
}

pub fn rt_dropped_report() -> String {
    let m = RT_DROPPED.lock().unwrap();
    let parts: Vec<String> = m.iter().map(|(f, c)| format!("format {f}: {} textures, {} draws refused", c[0], c[1])).collect();
    format!("render targets the PC cannot render to: [{}]", parts.join("; "))
}

pub fn with_live<T>(resource: usize, f: impl FnOnce(&State) -> T) -> Option<T> {
    let g = LIVE.lock().unwrap();
    if !g.as_ref().is_some_and(|s| s.contains(&resource)) {
        return None;
    }
    Some(f(unsafe { state(resource as *const Header) }))
}

pub fn is_live(resource: usize) -> bool {
    LIVE.lock().unwrap().as_ref().is_some_and(|s| s.contains(&resource))
}

fn now_live(object: *mut Header) {
    LIVE.lock().unwrap().get_or_insert_with(Default::default).insert(object as usize);
}

static BY_ADDRESS: Mutex<BTreeMap<(u64, usize), ()>> = Mutex::new(BTreeMap::new());

pub fn at_address(va: u64) -> Vec<*mut Header> {
    BY_ADDRESS.lock().unwrap().range((va, 0)..=(va, usize::MAX)).map(|((_, p), _)| *p as *mut Header).collect()
}

pub fn buffer_containing(va: u64) -> Option<(u64, u64)> {
    let m = BY_ADDRESS.lock().unwrap();
    for ((start, p), _) in m.range(..=(va, usize::MAX)).rev().take(64) {
        let d = unsafe { state(*p as *const Header) }.desc;
        if d.dimension == 1 && va < start + d.width {
            return Some((*start, d.width));
        }
    }
    None
}

pub fn buffer_object_containing(va: u64) -> Option<(*mut Header, u64, u64)> {
    let m = BY_ADDRESS.lock().unwrap();
    for ((start, p), _) in m.range(..=(va, usize::MAX)).rev().take(64) {
        let d = unsafe { state(*p as *const Header) }.desc;
        if d.dimension == 1 && va < start + d.width {
            return Some((*p as *mut Header, *start, d.width));
        }
    }
    None
}

pub fn buffer_objects_containing(va: u64) -> Vec<(*mut Header, u64, u64)> {
    let m = BY_ADDRESS.lock().unwrap();
    let mut out = Vec::new();
    for ((start, p), _) in m.range(..=(va, usize::MAX)).rev().take(64) {
        let d = unsafe { state(*p as *const Header) }.desc;
        if d.dimension == 1 && va < start + d.width {
            out.push((*p as *mut Header, *start, d.width));
        }
    }
    out
}

pub fn describe_address(va: u64) -> String {
    let mapped = crate::gpupages::translate(va).is_some();
    let m = BY_ADDRESS.lock().unwrap();
    let below = m.range(..=(va, usize::MAX)).next_back().map(|((start, p), _)| {
        let d = unsafe { state(*p as *const Header) }.desc;
        format!("the nearest resource below starts {} bytes before it, dimension {}, width {}, height {}", va - start, d.dimension, d.width, d.height)
    });
    let scanned = m.range(..=(va, usize::MAX)).rev().take(64).count();
    format!("{}; {}; {scanned} resources looked at", if mapped { "the title's memory is mapped there" } else { "no memory is mapped there" }, below.unwrap_or_else(|| "no resource starts below it".into()))
}

pub fn count() -> usize {
    BY_ADDRESS.lock().unwrap().len()
}

unsafe fn destroy(this: *mut Header) {
    unsafe {
        if let Some(l) = LIVE.lock().unwrap().as_mut() {
            l.remove(&(this as usize));
        }
        crate::draw::forget_watch(this as usize);
        let s = Box::from_raw(((this as *const u8).add(STATE_AT) as *const *mut State).read());
        BY_ADDRESS.lock().unwrap().remove(&(s.va, this as usize));
        crate::aliasfill::forget(this as usize);
        if let Some((attributes, _)) = s.committed {
            bb_xmem::XMemFree(s.va as *mut c_void, attributes);
        }
        drop(s);
        object::free_object(this, SIZE);
    }
}

fn kind() -> &'static Kind {
    static K: OnceLock<Kind> = OnceLock::new();
    K.get_or_init(|| Kind {
        name: "ID3D12Resource",
        slots: slots::D3D12_RESOURCE2,
        iids: vec![slots::IID_D3D12_OBJECT, slots::IID_D3D12_DEVICE_CHILD, slots::IID_D3D12_PAGEABLE, slots::IID_D3D12_RESOURCE, slots::IID_D3D12_RESOURCE1, slots::IID_D3D12_RESOURCE2],
        destroy,
        other: None,
        skip_void: None,
    })
}

unsafe extern "system" fn map(this: *mut Header, _subresource: u32, _read: *const c_void, out: *mut *mut c_void) -> HRESULT {
    if !out.is_null() {
        unsafe { *out = state(this).va as *mut c_void };
    }
    S_OK
}

unsafe extern "system" fn unmap(_this: *mut Header, _subresource: u32, _written: *const c_void) {}

unsafe extern "system" fn get_desc(this: *mut Header, out: *mut ResourceDesc) {
    unsafe { out.write(state(this).desc.desc()) };
}

unsafe extern "system" fn get_gpu_virtual_address(this: *mut Header) -> u64 {
    unsafe { state(this).va }
}

unsafe extern "system" fn get_placement_desc_x(out: *mut ResourceDesc, this: *mut Header) -> *mut ResourceDesc {
    unsafe { out.write(state(this).desc.desc()) };
    out
}

unsafe extern "system" fn get_desc1(out: *mut ResourceDesc1, this: *mut Header) -> *mut ResourceDesc1 {
    unsafe { out.write(state(this).desc) };
    out
}

fn slot(name: &str) -> usize {
    slots::D3D12_RESOURCE2.iter().position(|s| *s == name).unwrap_or_else(|| panic!("no resource slot {name}"))
}

fn table() -> *const usize {
    static T: OnceLock<usize> = OnceLock::new();
    *T.get_or_init(|| {
        let mut w = crate::common::object_slots();
        w.extend([
            (7, crate::common::get_device as *const () as usize),
            (slot("Map"), map as *const () as usize),
            (slot("Unmap"), unmap as *const () as usize),
            (slot("GetDesc"), get_desc as *const () as usize),
            (slot("GetGPUVirtualAddress"), get_gpu_virtual_address as *const () as usize),
            (slot("GetPlacementDescX"), get_placement_desc_x as *const () as usize),
            (slot("GetDesc1"), get_desc1 as *const () as usize),
        ]);
        object::table(kind(), &w) as usize
    }) as *const usize
}

fn make(va: u64, desc: ResourceDesc1, initial: u32, riid: *const Guid, out: *mut *mut c_void) -> HRESULT {
    make_with(va, desc, initial, None, riid, out)
}

fn make_with(va: u64, desc: ResourceDesc1, initial: u32, committed: Option<(u64, u32)>, riid: *const Guid, out: *mut *mut c_void) -> HRESULT {
    let object = object::new_object(table(), SIZE);
    let s = State { va, desc, initial, pc: Mutex::new(None), committed };
    unsafe { ((object as *mut u8).add(STATE_AT) as *mut *mut State).write(Box::into_raw(Box::new(s))) };
    BY_ADDRESS.lock().unwrap().insert((va, object as usize), ());
    now_live(object);
    note_aliasing(object, va, &desc.desc());
    static SHOWN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if SHOWN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 12 {
        let d = desc;
        crate::trace(format_args!(
            "placed resource at {va:#x}: dimension {}, {}x{}x{}, {} mips, format {}, layout {:#x}, flags {:#x}",
            d.dimension, d.width, d.height, d.depth_or_array_size, d.mip_levels, d.format, d.layout, d.flags
        ));
    }
    unsafe { crate::common::hand_out(object, riid, out) }
}

pub unsafe extern "system" fn create_placed_resource_x(_device: *mut Header, va: u64, desc: *const ResourceDesc, initial_state: u32, _clear: *const c_void, riid: *const Guid, out: *mut *mut c_void) -> HRESULT {
    let Some(d) = (unsafe { desc.as_ref() }).copied() else { return crate::E_INVALIDARG };
    let mut t = crate::placement::timed(crate::placement::What::TitlePlacedX);
    let r = make(va, ResourceDesc1::from_desc(d), initial_state, riid, out);
    t.failed = r < 0;
    r
}

pub unsafe extern "system" fn create_placed_resource_x1(_device: *mut Header, va: u64, desc: *const ResourceDesc1, initial_layout: u32, _clear: *const c_void, riid: *const Guid, out: *mut *mut c_void) -> HRESULT {
    let Some(d) = (unsafe { desc.as_ref() }).copied() else { return crate::E_INVALIDARG };
    let mut t = crate::placement::timed(crate::placement::What::TitlePlacedX1);
    let r = make(va, d, initial_layout, riid, out);
    t.failed = r < 0;
    r
}

pub unsafe fn pc_made(resource: *mut Header) -> bool {
    if resource.is_null() {
        return false;
    }
    with_live(resource as usize, |s| s.pc.lock().unwrap().is_some()).unwrap_or(false)
}

pub unsafe fn pc_resource(resource: *mut Header) -> Option<ID3D12Resource> {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
    if resource.is_null() || !is_live(resource as usize) || object::kind_of(resource).map(|k| k.name) != Some("ID3D12Resource") {
        return None;
    }
    let s = unsafe { state(resource) };
    let mut pc = s.pc.lock().unwrap();
    if let Some(r) = pc.as_ref() {
        return Some(r.clone());
    }
    let d = s.desc;
    let buffer = d.dimension == DIMENSION_BUFFER;
    let mut flags = d.flags & 0x3F;
    if d.flags & 0x80 != 0 {
        flags |= 0x100 | 0x4;
    }
    if flags & 0x2 != 0 {
        if is_depth_format(crate::formats::resource_format(d.format)) {
            flags &= !(0x1 | 0x4 | 0x20);
        } else {
            flags &= !(0x2 | 0x8);
        }
    }
    let format = if buffer {
        0
    } else if flags & 0x2 != 0 {
        crate::formats::depth_resource_format(d.format)
    } else {
        crate::formats::resource_format(d.format)
    };
    if !buffer && !crate::formats::is_typeless(format) {
        let support = crate::formats::support(format);
        if support & crate::formats::SUPPORT_RENDER_TARGET == 0 {
            if flags & 0x1 != 0 {
                note_rt_dropped(d.format, format, d.width, d.height, d.depth_or_array_size as u32);
            }
            flags &= !0x1;
        }
        if support & crate::formats::SUPPORT_TYPED_UAV == 0 {
            flags &= !0x4;
        }
        if support & crate::formats::SUPPORT_DEPTH_STENCIL == 0 {
            flags &= !(0x2 | 0x8);
        }
    }
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION(d.dimension as i32),
        Alignment: 0,
        Width: if buffer { d.width.next_multiple_of(4) } else { d.width },
        Height: d.height,
        DepthOrArraySize: d.depth_or_array_size,
        MipLevels: d.mip_levels,
        Format: DXGI_FORMAT(format as i32),
        SampleDesc: DXGI_SAMPLE_DESC { Count: d.sample_count.max(1), Quality: d.sample_quality },
        Layout: if buffer { D3D12_TEXTURE_LAYOUT_ROW_MAJOR } else { D3D12_TEXTURE_LAYOUT_UNKNOWN },
        Flags: D3D12_RESOURCE_FLAGS(flags as i32),
    };
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let device = crate::device::device()?;
    if let Some(m) = cast_group(resource, s, &desc, flags) {
        *pc = Some(m.clone());
        return Some(m);
    }
    if let Some(m) = atomic64_castable(&desc) {
        *pc = Some(m.clone());
        return Some(m);
    }
    let mut made: Option<ID3D12Resource> = None;
    let r = crate::placement::time(crate::placement::What::PcForTitle, 0, || unsafe { crate::device::state(device).pc.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut made) });
    match (r, made) {
        (Ok(()), Some(m)) => {
            let info = unsafe { crate::device::state(device).pc.GetResourceAllocationInfo(0, &[desc]) };
            PC_MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            PC_BYTES.fetch_add(info.SizeInBytes, std::sync::atomic::Ordering::Relaxed);
            if std::env::var_os("BLACKBEBE_PC_RESOURCES").is_some() {
                let shared = at_address(s.va).len();
                crate::warn(format_args!("pc resource: va {:#x} {}x{}x{} mips {} format {} flags {:#x} -> {} bytes; console resources at this address {shared}", s.va, d.width, d.height, d.depth_or_array_size, d.mip_levels, d.format, d.flags, info.SizeInBytes));
            }
            *pc = Some(m.clone());
            Some(m)
        }
        (r, _) => {
            crate::trace(format_args!("PC resource for {:#x} ({}x{}, format {}, flags {:#x}) not made: {r:?}", s.va, d.width, d.height, d.format, d.flags));
            None
        }
    }
}

static ATOMIC64_CASTABLE: Mutex<Option<std::collections::HashSet<usize>>> = Mutex::new(None);

pub static ATOMIC64_PLAIN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn r32g32_uint_view_ok(pc: &ID3D12Resource) -> bool {
    let f = unsafe { pc.GetDesc() }.Format.0 as u32;
    match f {
        15 | 17 => true,
        16 | 18 => ATOMIC64_PLAIN.load(std::sync::atomic::Ordering::Relaxed) == 0 && ATOMIC64_CASTABLE.lock().unwrap().as_ref().is_some_and(|s| s.contains(&(windows::core::Interface::as_raw(pc) as usize))),
        _ => false,
    }
}

fn atomic64_castable(desc: &windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC) -> Option<ID3D12Resource> {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32G32_UINT;
    if desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER || !matches!(desc.Format.0, 16 | 18) || desc.Flags.0 & 0x4 == 0 || std::env::var_os("BLACKBEBE_NO_ATOMIC64_CAST").is_some_and(|v| v == "1") {
        return None;
    }
    let device = crate::device::device()?;
    let pc_dev = &unsafe { crate::device::state(device) }.pc;
    let made = (|| {
        let dev10: ID3D12Device10 = windows::core::Interface::cast(pc_dev).ok()?;
        let desc1 = D3D12_RESOURCE_DESC1 {
            Dimension: desc.Dimension,
            Alignment: 0,
            Width: desc.Width,
            Height: desc.Height,
            DepthOrArraySize: desc.DepthOrArraySize,
            MipLevels: desc.MipLevels,
            Format: desc.Format,
            SampleDesc: desc.SampleDesc,
            Layout: desc.Layout,
            Flags: desc.Flags,
            SamplerFeedbackMipRegion: Default::default(),
        };
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let mut made: Option<ID3D12Resource> = None;
        crate::placement::time(crate::placement::What::PcForTitle, 0, || unsafe { dev10.CreateCommittedResource3(&heap, D3D12_HEAP_FLAG_NONE, &desc1, D3D12_BARRIER_LAYOUT_COMMON, None, None::<&ID3D12ProtectedResourceSession>, Some(&[DXGI_FORMAT_R32G32_UINT]), &mut made) }).ok()?;
        made
    })();
    let Some(m) = made else {
        if ATOMIC64_PLAIN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
            crate::warn(format_args!("an R32G32 texture ({}x{}, format {}) could not be made castable to R32G32_UINT: its 64-bit image atomics stay refused", desc.Width, desc.Height, desc.Format.0));
        }
        return None;
    };
    let info = unsafe { pc_dev.GetResourceAllocationInfo(0, &[*desc]) };
    PC_MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    PC_BYTES.fetch_add(info.SizeInBytes, std::sync::atomic::Ordering::Relaxed);
    ATOMIC64_CASTABLE.lock().unwrap().get_or_insert_with(Default::default).insert(windows::core::Interface::as_raw(&m) as usize);
    Some(m)
}

pub fn cast32(format: u32) -> bool {
    matches!(format, 24..=26 | 28..=32 | 34..=38 | 41..=43 | 67 | 87 | 88 | 91 | 93)
}

type CastKey = (u64, u32, u64, u32, u16, u16, u32);
static CAST_GROUPS: Mutex<BTreeMap<CastKey, (ID3D12Resource, Vec<u32>, ResourceDesc)>> = Mutex::new(BTreeMap::new());

pub static CAST_MEMBERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub static CAST_LAYOUT_DIFFERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn cast_key(s: &State) -> CastKey {
    let d = s.desc;
    (s.va, d.dimension, d.width, d.height, d.depth_or_array_size, d.mip_levels, d.sample_count.max(1))
}

fn cast_partners(resource: *mut Header, s: &State, own: u32) -> Vec<(usize, u32, u32)> {
    if s.desc.dimension == DIMENSION_BUFFER || !cast32(own) || s.desc.flags & 0x2 != 0 {
        return Vec::new();
    }
    let key = cast_key(s);
    let mut out = Vec::new();
    for p in at_address(s.va) {
        if p == resource {
            continue;
        }
        let ps = unsafe { state(p) };
        let f = crate::formats::resource_format(ps.desc.format);
        if cast_key(ps) == key && ps.desc.flags & 0x2 == 0 && cast32(f) && f != own && !out.iter().any(|(_, g, _)| *g == f) {
            if !same_console_layout(&s.desc.desc(), &ps.desc.desc()) {
                CAST_LAYOUT_DIFFERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                continue;
            }
            out.push((p as usize, f, ps.desc.flags));
        }
    }
    out
}

fn relaxed_casting() -> bool {
    use windows::Win32::Graphics::Direct3D12::{D3D12_FEATURE_D3D12_OPTIONS12, D3D12_FEATURE_DATA_D3D12_OPTIONS12};
    static R: OnceLock<bool> = OnceLock::new();
    *R.get_or_init(|| {
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        crate::device::device().is_some_and(|d| {
            unsafe { crate::device::state(d).pc.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS12, &mut o as *mut _ as *mut _, std::mem::size_of_val(&o) as u32) }.is_ok() && o.RelaxedFormatCastingSupported.as_bool()
        })
    })
}

fn cast_group(resource: *mut Header, s: &State, desc: &windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC, flags: u32) -> Option<ID3D12Resource> {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
    static OFF: OnceLock<bool> = OnceLock::new();
    if *OFF.get_or_init(|| !std::env::var_os("BLACKBEBE_CAST_GROUPS").is_some_and(|v| v == "1") || std::env::var_os("BLACKBEBE_NO_CAST_GROUPS").is_some_and(|v| v == "1")) {
        return None;
    }
    let own = desc.Format.0 as u32;
    let partners = cast_partners(resource, s, own);
    let key = cast_key(s);
    let mut groups = CAST_GROUPS.lock().unwrap();
    if let Some((r, formats, first)) = groups.get(&key) {
        if formats.contains(&own) && same_console_layout(&s.desc.desc(), first) {
            CAST_MEMBERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Some(r.clone());
        }
        static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
            crate::warn(format_args!("cast group at {:#x} ({}x{}) has formats {formats:?} and its first member's console layout; this one ({own}, layout {:#x}, flags {:#x}) differs: it gets a PC resource of its own (its writes are not seen through the others)", s.va, s.desc.width, s.desc.height, s.desc.layout, s.desc.flags));
        }
        return None;
    }
    if partners.is_empty() || !relaxed_casting() {
        return None;
    }
    let mut formats = vec![own];
    formats.extend(partners.iter().map(|p| p.1));
    let wanted = partners.iter().fold(flags, |a, p| a | (p.2 & 0x3F)) & !(0x2 | 0x8);
    let any = |bit: u32| formats.iter().any(|f| crate::formats::support(*f) & bit != 0);
    let mut group_flags = wanted;
    if !any(crate::formats::SUPPORT_RENDER_TARGET) {
        group_flags &= !0x1;
    }
    if !any(crate::formats::SUPPORT_TYPED_UAV) {
        group_flags &= !0x4;
    }
    let desc1 = D3D12_RESOURCE_DESC1 {
        Dimension: desc.Dimension,
        Alignment: 0,
        Width: desc.Width,
        Height: desc.Height,
        DepthOrArraySize: desc.DepthOrArraySize,
        MipLevels: desc.MipLevels,
        Format: desc.Format,
        SampleDesc: desc.SampleDesc,
        Layout: desc.Layout,
        Flags: D3D12_RESOURCE_FLAGS(group_flags as i32),
        SamplerFeedbackMipRegion: Default::default(),
    };
    let castable: Vec<DXGI_FORMAT> = formats[1..].iter().map(|f| DXGI_FORMAT(*f as i32)).collect();
    let device = crate::device::device()?;
    let dev10: ID3D12Device10 = windows::core::Interface::cast(&unsafe { crate::device::state(device) }.pc).ok()?;
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let mut made: Option<ID3D12Resource> = None;
    let r = crate::placement::time(crate::placement::What::PcForTitle, 0, || unsafe { dev10.CreateCommittedResource3(&heap, D3D12_HEAP_FLAG_NONE, &desc1, D3D12_BARRIER_LAYOUT_COMMON, None, None::<&ID3D12ProtectedResourceSession>, Some(castable.as_slice()), &mut made) });
    static SHOWN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    match (r, made) {
        (Ok(()), Some(m)) => {
            let plain = D3D12_RESOURCE_DESC { Flags: D3D12_RESOURCE_FLAGS(group_flags as i32), ..*desc };
            let info = unsafe { crate::device::state(device).pc.GetResourceAllocationInfo(0, &[plain]) };
            PC_MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            PC_BYTES.fetch_add(info.SizeInBytes, std::sync::atomic::Ordering::Relaxed);
            CAST_MEMBERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if SHOWN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 24 {
                crate::warn(format_args!("cast group: the title's {}x{}x{} textures at {:#x} of formats {formats:?} are one PC resource (flags {group_flags:#x}; {} partner(s))", s.desc.width, s.desc.height, s.desc.depth_or_array_size, s.va, partners.len()));
            }
            groups.insert(key, (m.clone(), formats, s.desc.desc()));
            Some(m)
        }
        (r, _) => {
            if SHOWN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 24 {
                crate::warn(format_args!("cast group at {:#x} ({}x{}, formats {formats:?}, flags {group_flags:#x}) not made: {r:?}; each title resource gets its own", s.va, s.desc.width, s.desc.height));
            }
            None
        }
    }
}

pub unsafe fn cast_group_written(resource: *mut Header) -> bool {
    let s = unsafe { state(resource) };
    if !CAST_GROUPS.lock().unwrap().contains_key(&cast_key(s)) {
        return false;
    }
    let own = crate::formats::resource_format(s.desc.format);
    cast_partners(resource, s, own).iter().any(|p| p.2 & 0x5 != 0)
}

pub fn layout_key(d: &ResourceDesc) -> [u64; 9] {
    [d.dimension as u64, d.alignment, d.width, d.height as u64, ((d.depth_or_array_size as u64) << 16) | d.mip_levels as u64, d.format as u64, ((d.sample_count as u64) << 32) | d.sample_quality as u64, d.layout as u64, d.flags as u64]
}

type LayoutPairs = std::collections::HashMap<([u64; 9], [u64; 9]), bool>;
static SAME_LAYOUT: Mutex<Option<LayoutPairs>> = Mutex::new(None);

pub fn same_console_layout(a: &ResourceDesc, b: &ResourceDesc) -> bool {
    if a.dimension == DIMENSION_BUFFER || b.dimension == DIMENSION_BUFFER || a.dimension != b.dimension {
        return false;
    }
    if (a.width, a.height, a.depth_or_array_size, a.mip_levels, a.sample_count.max(1)) != (b.width, b.height, b.depth_or_array_size, b.mip_levels, b.sample_count.max(1)) {
        return false;
    }
    let key = (layout_key(a), layout_key(b));
    if let Some(v) = SAME_LAYOUT.lock().unwrap().as_ref().and_then(|m| m.get(&key)) {
        return *v;
    }
    let same = (|| -> Option<bool> {
        let block = |f: u32| matches!(f, 70..=84 | 94..=99);
        if block(a.format) != block(b.format) {
            return Some(false);
        }
        if crate::xg::layout(a)? != crate::xg::layout(b)? {
            return Some(false);
        }
        let (ca, cb) = (crate::xg::Computer::new(a)?, crate::xg::Computer::new(b)?);
        if ca.swizzle_block(0)? != cb.swizzle_block(0)? {
            return Some(false);
        }
        let longest = a.width.max(a.height as u64).max(1);
        let mips = if a.mip_levels == 0 { 64 - longest.leading_zeros() } else { a.mip_levels as u32 };
        let three_d = a.dimension == 4;
        for mip in 0..mips {
            let (w, h) = ((a.width >> mip).max(1), ((a.height as u64) >> mip).max(1));
            let (ew, eh) = if block(a.format) { (w.div_ceil(4), h.div_ceil(4)) } else { (w, h) };
            let slices = if three_d { ((a.depth_or_array_size as u32) >> mip).max(1) } else { (a.depth_or_array_size as u32).max(1) };
            let mut zs = vec![0, 1, slices.saturating_sub(2), slices - 1];
            zs.retain(|z| *z < slices);
            zs.dedup();
            for &z in &zs {
                for j in 0..=9u64 {
                    for i in 0..=9u64 {
                        let (x, y) = ((ew - 1) * i / 9, ((eh - 1) * j / 9) as u32);
                        if ca.texel_offset(mip, x, y, z) != cb.texel_offset(mip, x, y, z) {
                            return Some(false);
                        }
                    }
                }
            }
        }
        Some(true)
    })()
    .unwrap_or(false);
    SAME_LAYOUT.lock().unwrap().get_or_insert_with(Default::default).insert(key, same);
    same
}

pub static ALIASED_SAME: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static ALIASED_OTHER_LAYOUT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static ALIASED_OTHER_SHAPE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn note_aliasing(object: *mut Header, va: u64, desc: &ResourceDesc) {
    use std::sync::atomic::Ordering::Relaxed;
    if desc.dimension == DIMENSION_BUFFER {
        return;
    }
    for p in at_address(va) {
        if p == object {
            continue;
        }
        let Some(other) = with_live(p as usize, |st| st.desc.desc()) else { continue };
        if other.dimension == DIMENSION_BUFFER {
            continue;
        }
        let same_shape = (other.dimension, other.width, other.height, other.depth_or_array_size, other.mip_levels) == (desc.dimension, desc.width, desc.height, desc.depth_or_array_size, desc.mip_levels);
        let (kind, counter) = if !same_shape {
            ("another shape", &ALIASED_OTHER_SHAPE)
        } else if same_console_layout(desc, &other) {
            ("the same console layout", &ALIASED_SAME)
        } else {
            ("ANOTHER console layout (XG places their texels differently)", &ALIASED_OTHER_LAYOUT)
        };
        let n = counter.fetch_add(1, Relaxed);
        static SAID: Mutex<Vec<([u64; 9], [u64; 9])>> = Mutex::new(Vec::new());
        let key = (layout_key(desc), layout_key(&other));
        let mut said = SAID.lock().unwrap();
        if said.len() < 32 && !said.contains(&key) {
            said.push(key);
            let d = |x: &ResourceDesc| format!("{}x{}x{} mips {} format {} layout {:#x} flags {:#x}", x.width, x.height, x.depth_or_array_size, x.mip_levels, x.format, x.layout, x.flags);
            crate::warn(format_args!("aliased textures at {va:#x}: new {} over live {}: {kind} (so far {} of this kind)", d(desc), d(&other), n + 1));
        }
    }
}

static INTERNAL: Mutex<BTreeMap<(u64, [u8; 56]), usize>> = Mutex::new(BTreeMap::new());

pub fn internal(va: u64, desc: ResourceDesc) -> *mut Header {
    let key = (va, unsafe { std::mem::transmute::<ResourceDesc, [u8; 56]>(desc) });
    let mut m = INTERNAL.lock().unwrap();
    if let Some(&p) = m.get(&key) {
        return p as *mut Header;
    }
    let object = object::new_object(table(), SIZE);
    let s = State { va, desc: ResourceDesc1::from_desc(desc), initial: 0, pc: Mutex::new(None), committed: None };
    unsafe { ((object as *mut u8).add(STATE_AT) as *mut *mut State).write(Box::into_raw(Box::new(s))) };
    BY_ADDRESS.lock().unwrap().insert((va, object as usize), ());
    now_live(object);
    m.insert(key, object as usize);
    object
}

pub fn internal_count() -> usize {
    INTERNAL.lock().unwrap().len()
}

pub fn committed_attributes(heap: &crate::device::HeapProperties, heap_flags: u32, size: u64, alignment: u64) -> u64 {
    let readback = heap.heap_type == 3 || (heap.heap_type == 4 && heap.cpu_page_property == 3);
    let memory_type: u64 = if readback { 0x3 } else { 0x1 };
    let large = heap_flags & 0x8 != 0 || size >= 2 * 1024 * 1024 || alignment > 512 * 1024;
    let (page, align_code) = if large { (2u64, 0u64) } else { (1u64, (alignment.max(16).trailing_zeros() as u64).min(0x13)) };
    4 | (page << 14) | (128 << 16) | (align_code << 24) | (memory_type << 29)
}

unsafe fn committed(heap: *const crate::device::HeapProperties, heap_flags: u32, desc: ResourceDesc1, initial: u32, riid: *const Guid, out: *mut *mut c_void) -> HRESULT {
    let mut t = crate::placement::timed(crate::placement::What::TitleCommitted);
    t.failed = true;
    let r = unsafe { committed_inner(heap, heap_flags, desc, initial, riid, out, &mut t.bytes) };
    t.failed = r < 0;
    r
}

unsafe fn committed_inner(heap: *const crate::device::HeapProperties, heap_flags: u32, desc: ResourceDesc1, initial: u32, riid: *const Guid, out: *mut *mut c_void, bytes: &mut u64) -> HRESULT {
    let Some(h) = (unsafe { heap.as_ref() }).copied() else { return crate::E_INVALIDARG };
    let Some(l) = crate::xg::layout(&desc.desc()) else { return crate::E_INVALIDARG };
    let attributes = committed_attributes(&h, heap_flags, l.size, l.alignment);
    let va = unsafe { bb_xmem::XMemAlloc(l.size as usize, attributes) } as u64;
    *bytes = l.size;
    if va == 0 {
        return 0x8007_000E_u32 as i32;
    }
    static SHOWN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if SHOWN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 12 {
        crate::trace(format_args!("committed resource: heap type {}, flags {heap_flags:#x}, {} bytes at {va:#x}", h.heap_type, l.size));
    }
    make_with(va, desc, initial, Some((attributes, heap_flags)), riid, out)
}

pub unsafe extern "system" fn create_committed_resource(_d: *mut Header, heap: *const crate::device::HeapProperties, flags: u32, desc: *const ResourceDesc, initial: u32, _clear: *const c_void, riid: *const Guid, out: *mut *mut c_void) -> HRESULT {
    unsafe {
        let Some(d) = desc.as_ref().copied() else { return crate::E_INVALIDARG };
        committed(heap, flags, ResourceDesc1::from_desc(d), initial, riid, out)
    }
}

pub unsafe extern "system" fn create_committed_resource1(_d: *mut Header, heap: *const crate::device::HeapProperties, flags: u32, desc: *const ResourceDesc, initial: u32, _clear: *const c_void, _session: *mut c_void, riid: *const Guid, out: *mut *mut c_void) -> HRESULT {
    unsafe {
        let Some(d) = desc.as_ref().copied() else { return crate::E_INVALIDARG };
        committed(heap, flags, ResourceDesc1::from_desc(d), initial, riid, out)
    }
}

pub unsafe extern "system" fn create_committed_resource2(_d: *mut Header, heap: *const crate::device::HeapProperties, flags: u32, desc: *const ResourceDesc1, initial: u32, _clear: *const c_void, _session: *mut c_void, riid: *const Guid, out: *mut *mut c_void) -> HRESULT {
    unsafe {
        let Some(d) = desc.as_ref().copied() else { return crate::E_INVALIDARG };
        committed(heap, flags, d, initial, riid, out)
    }
}

#[allow(clippy::too_many_arguments)]
pub unsafe extern "system" fn create_committed_resource3(
    _d: *mut Header,
    heap: *const crate::device::HeapProperties,
    flags: u32,
    desc: *const ResourceDesc1,
    initial_layout: u32,
    _clear: *const c_void,
    _session: *mut c_void,
    _castable_count: u32,
    _castable: *const u32,
    riid: *const Guid,
    out: *mut *mut c_void,
) -> HRESULT {
    unsafe {
        let Some(d) = desc.as_ref().copied() else { return crate::E_INVALIDARG };
        committed(heap, flags, d, initial_layout, riid, out)
    }
}

pub unsafe extern "system" fn create_committed_resource_x(_d: *mut Header, heap: *const crate::device::HeapProperties, flags: u32, desc: *const ResourceDesc, initial: u32, _clear: *const c_void, riid: *const Guid, out: *mut *mut c_void) -> HRESULT {
    unsafe {
        let Some(d) = desc.as_ref().copied() else { return crate::E_INVALIDARG };
        committed(heap, flags, ResourceDesc1::from_desc(d), initial, riid, out)
    }
}

pub fn is_depth_format(format: u32) -> bool {
    crate::formats::depth_view(format).is_some()
}

pub static PC_MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static PC_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
mod live_tests {
    #[test]
    fn a_pointer_not_live_is_not_read() {
        assert!(super::with_live(0x2_0000_0003, |_| ()).is_none());
        assert!(super::with_live(0, |_| ()).is_none());
    }
}

#[cfg(test)]
mod live_more_tests {
    #[test]
    fn released_pointers_are_not_read() {
        assert!(!super::is_live(0xffff_ffff_ffff_fff0));
        assert!(!unsafe { super::pc_made(0x2_0000_0003 as *mut _) });
        assert!(unsafe { super::pc_resource(0x2_0000_0003 as *mut _) }.is_none());
    }
}
