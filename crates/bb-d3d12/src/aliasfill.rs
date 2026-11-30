
use crate::object::Header;
use crate::resource::ResourceDesc;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

pub const NONE: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sub {
    pub index: u32,
    pub offset: u64,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub row_pitch: u32,
}

pub struct Map {
    pub entries: Vec<u32>,
    pub moved: u64,
    pub kept: u64,
    pub texels: u64,
}

pub fn footprints(dev: &ID3D12Device, desc: &D3D12_RESOURCE_DESC) -> (Vec<Sub>, u64) {
    let three_d = desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    let n = desc.MipLevels.max(1) as u32 * if three_d { 1 } else { desc.DepthOrArraySize.max(1) as u32 };
    let mut fps = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n as usize];
    let mut total = 0u64;
    unsafe { dev.GetCopyableFootprints(desc, 0, n, 0, Some(fps.as_mut_ptr()), None, None, Some(&mut total)) };
    let subs = fps.iter().enumerate().map(|(i, f)| Sub { index: i as u32, offset: f.Offset, width: f.Footprint.Width, height: f.Footprint.Height, depth: f.Footprint.Depth.max(1), row_pitch: f.Footprint.RowPitch }).collect();
    (subs, total)
}

pub fn build_map(writer: &ResourceDesc, reader: &ResourceDesc, subs: &[Sub], total: u64) -> Result<Map, String> {
    let cw = crate::xg::Computer::new(writer).ok_or("XG made no address computer for the writer")?;
    let cr = crate::xg::Computer::new(reader).ok_or("XG made no address computer for the reader")?;
    let size = crate::xg::layout(writer).ok_or("XG gave the writer no size")?.size.max(crate::xg::layout(reader).ok_or("XG gave the reader no size")?.size);
    let mut tiled = vec![0xFFu8; size as usize];
    let mut entries = vec![NONE; (total / 4) as usize];
    for s in subs {
        let slice = s.row_pitch as usize * s.height as usize;
        let mut linear = vec![0u8; slice * s.depth as usize];
        for z in 0..s.depth as usize {
            for y in 0..s.height as usize {
                let row = z * slice + y * s.row_pitch as usize;
                let first = ((s.offset as usize + row) / 4) as u32;
                for x in 0..s.width as usize {
                    linear[row + 4 * x..row + 4 * x + 4].copy_from_slice(&(first + x as u32).to_le_bytes());
                }
            }
        }
        let hr = unsafe { cw.copy_into(tiled.as_mut_ptr(), s.index, linear.as_ptr(), s.row_pitch, slice as u32) };
        if hr != 0 {
            return Err(format!("XG CopyIntoSubresource failed ({hr:#x}) for subresource {}", s.index));
        }
    }
    let (mut moved, mut kept, mut texels) = (0u64, 0u64, 0u64);
    for s in subs {
        let slice = s.row_pitch as usize * s.height as usize;
        let mut back = vec![0u8; slice * s.depth as usize];
        let hr = unsafe { cr.copy_from(back.as_mut_ptr(), s.index, tiled.as_ptr(), s.row_pitch, slice as u32) };
        if hr != 0 {
            return Err(format!("XG CopyFromSubresource failed ({hr:#x}) for subresource {}", s.index));
        }
        for z in 0..s.depth as usize {
            for y in 0..s.height as usize {
                let row = z * slice + y * s.row_pitch as usize;
                let first = (s.offset as usize + row) / 4;
                for x in 0..s.width as usize {
                    let v = u32::from_le_bytes(back[row + 4 * x..row + 4 * x + 4].try_into().unwrap());
                    entries[first + x] = v;
                    texels += 1;
                    if v == NONE {
                        kept += 1;
                    } else if v as usize != first + x {
                        moved += 1;
                    }
                }
            }
        }
    }
    Ok(Map { entries, moved, kept, texels })
}

pub const CS: &str = r#"
cbuffer c : register(b0) { uint count; };
ByteAddressBuffer src : register(t0);
ByteAddressBuffer map : register(t1);
RWByteAddressBuffer dst : register(u0);
[numthreads(256, 1, 1)]
void main(uint3 g : SV_GroupID, uint3 t : SV_GroupThreadID) {
    for (uint k = 0; k < 4; k++) {
        uint i = (g.x * 4 + k) * 256 + t.x;
        if (i < count) {
            uint m = map.Load(i * 4);
            if (m != 0xFFFFFFFFu) dst.Store(i * 4, src.Load(m * 4));
        }
    }
}
"#;

pub struct GpuMap {
    pub buffer: ID3D12Resource,
    pub elements: u64,
    pub moved: u64,
    pub kept: u64,
    pub texels: u64,
    pending: Mutex<Option<Vec<u8>>>,
}

unsafe impl Send for GpuMap {}
unsafe impl Sync for GpuMap {}

pub struct Remapper {
    dev: ID3D12Device,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    scratch: Mutex<Vec<(u64, ID3D12Resource, ID3D12Resource)>>,
}

unsafe impl Send for Remapper {}
unsafe impl Sync for Remapper {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    Copy,
    Remap,
}

fn buffer(dev: &ID3D12Device, bytes: u64, flags: D3D12_RESOURCE_FLAGS) -> Result<ID3D12Resource, String> {
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: bytes.max(256), Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, Flags: flags, ..Default::default() };
    let mut r: Option<ID3D12Resource> = None;
    unsafe { dev.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut r) }.map_err(|e| format!("a {bytes}-byte buffer: {e}"))?;
    r.ok_or_else(|| "no buffer made".to_string())
}

impl Remapper {
    pub fn new(dev: &ID3D12Device) -> Result<Remapper, String> {
        let constants = D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 { Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 1 } },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        };
        let view = |t: D3D12_ROOT_PARAMETER_TYPE, reg: u32| D3D12_ROOT_PARAMETER { ParameterType: t, Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: reg, RegisterSpace: 0 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL };
        let params = [constants, view(D3D12_ROOT_PARAMETER_TYPE_SRV, 0), view(D3D12_ROOT_PARAMETER_TYPE_SRV, 1), view(D3D12_ROOT_PARAMETER_TYPE_UAV, 0)];
        let desc = D3D12_ROOT_SIGNATURE_DESC { NumParameters: params.len() as u32, pParameters: params.as_ptr(), ..Default::default() };
        let was = crate::dxc::WAIT_FULLY.with(|w| w.replace(true));
        let dxil = crate::dxc::urgently(|| crate::dxc::compile(CS, "cs_6_6"));
        crate::dxc::WAIT_FULLY.with(|w| w.set(was));
        let dxil = dxil?;
        unsafe {
            let mut blob = None;
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None).map_err(|e| format!("the remap root signature: {e}"))?;
            let blob = blob.ok_or("no root signature blob")?;
            let root: ID3D12RootSignature = dev.CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())).map_err(|e| format!("the remap root signature: {e}"))?;
            let pdesc = D3D12_COMPUTE_PIPELINE_STATE_DESC { pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())), CS: D3D12_SHADER_BYTECODE { pShaderBytecode: dxil.as_ptr() as *const _, BytecodeLength: dxil.len() }, ..Default::default() };
            let pso = dev.CreateComputePipelineState(&pdesc);
            drop(std::mem::ManuallyDrop::into_inner(pdesc.pRootSignature));
            let pso: ID3D12PipelineState = pso.map_err(|e| format!("the remap pipeline: {e}"))?;
            Ok(Remapper { dev: dev.clone(), root, pso, scratch: Mutex::new(Vec::new()) })
        }
    }

    pub fn gpu_map(&self, map: Map) -> Result<GpuMap, String> {
        let bytes: Vec<u8> = map.entries.iter().flat_map(|e| e.to_le_bytes()).collect();
        let b = buffer(&self.dev, bytes.len() as u64, D3D12_RESOURCE_FLAG_NONE)?;
        Ok(GpuMap { buffer: b, elements: map.entries.len() as u64, moved: map.moved, kept: map.kept, texels: map.texels, pending: Mutex::new(Some(bytes)) })
    }

    fn scratch(&self, bytes: u64) -> Result<(ID3D12Resource, ID3D12Resource), String> {
        let want = bytes.next_multiple_of(65536);
        let mut s = self.scratch.lock().unwrap();
        if let Some((_, a, b)) = s.iter().find(|(n, _, _)| *n == want) {
            return Ok((a.clone(), b.clone()));
        }
        let a = buffer(&self.dev, want, D3D12_RESOURCE_FLAG_NONE)?;
        let b = buffer(&self.dev, want, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)?;
        s.push((want, a.clone(), b.clone()));
        Ok((a, b))
    }

    pub unsafe fn record(&self, l: &ID3D12GraphicsCommandList, writer: &ID3D12Resource, reader: &ID3D12Resource, map: Option<&GpuMap>, dispatch: bool, upload: &dyn Fn(&[u8]) -> Option<(ID3D12Resource, u64)>) -> Result<Way, String> {
        use crate::present::barrier;
        let (wd, rd) = unsafe { (writer.GetDesc(), reader.GetDesc()) };
        if (wd.Dimension, wd.Width, wd.Height, wd.DepthOrArraySize, wd.MipLevels, wd.SampleDesc.Count) != (rd.Dimension, rd.Width, rd.Height, rd.DepthOrArraySize, rd.MipLevels, rd.SampleDesc.Count) || rd.SampleDesc.Count > 1 {
            return Err(format!("PC textures of other shapes ({}x{}x{} mips {} -> {}x{}x{} mips {})", wd.Width, wd.Height, wd.DepthOrArraySize, wd.MipLevels, rd.Width, rd.Height, rd.DepthOrArraySize, rd.MipLevels));
        }
        if !crate::resource::cast32(wd.Format.0 as u32) || !crate::resource::cast32(rd.Format.0 as u32) {
            return Err(format!("PC formats {} -> {} (not both 32 bits a texel)", wd.Format.0, rd.Format.0));
        }
        let (ws, wtotal) = footprints(&self.dev, &wd);
        let (rs, total) = footprints(&self.dev, &rd);
        if ws != rs || wtotal != total || total == 0 || total == u64::MAX {
            return Err("the two PC textures' copy footprints differ".into());
        }
        if map.is_some_and(|m| m.elements * 4 != total) {
            return Err(format!("a map of {} elements for a {total}-byte layout", map.map_or(0, |m| m.elements)));
        }
        if map.is_some() && !dispatch {
            return Err("a remap (other console layouts) on a copy list".into());
        }
        let (src, dst) = self.scratch(total)?;
        let texture = |r: &ID3D12Resource, sub: u32| D3D12_TEXTURE_COPY_LOCATION {
            pResource: unsafe { std::mem::transmute_copy(r) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
        };
        let placed = |b: &ID3D12Resource, s: &Sub, format| D3D12_TEXTURE_COPY_LOCATION {
            pResource: unsafe { std::mem::transmute_copy(b) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT { Offset: s.offset, Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: format, Width: s.width, Height: s.height, Depth: s.depth, RowPitch: s.row_pitch } } },
        };
        let Some(map) = map else {
            let mut plans = Vec::new();
            for s in &rs {
                plans.push(crate::draw::through_buffer_plan(&self.dev, &wd, s.index, &rd, s.index, 1, (0, 0, 0), None)?);
            }
            unsafe {
                l.ResourceBarrier(&[barrier(writer, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_SOURCE), barrier(reader, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
                for (s, plan) in rs.iter().zip(&plans) {
                    crate::draw::record_through_buffer(l, writer, s.index, reader, s.index, (0, 0, 0), None, &src, plan);
                }
                l.ResourceBarrier(&[barrier(writer, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON), barrier(reader, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON)]);
            }
            return Ok(Way::Copy);
        };
        let mut pending = map.pending.lock().unwrap();
        let first = match pending.as_ref() {
            Some(bytes) => Some(upload(bytes).ok_or("no room to upload the remap's map")?),
            None => None,
        };
        unsafe {
            if let Some((from, at)) = &first {
                l.ResourceBarrier(&[barrier(&map.buffer, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
                l.CopyBufferRegion(&map.buffer, 0, from, *at, map.elements * 4);
                l.ResourceBarrier(&[barrier(&map.buffer, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON)]);
            }
            let keep = map.kept != 0;
            let mut to = vec![barrier(writer, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_SOURCE), barrier(&src, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)];
            if keep {
                to.push(barrier(reader, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_SOURCE));
                to.push(barrier(&dst, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST));
            }
            l.ResourceBarrier(&to);
            for s in &rs {
                l.CopyTextureRegion(&placed(&src, s, wd.Format), 0, 0, 0, &texture(writer, s.index), None);
                if keep {
                    l.CopyTextureRegion(&placed(&dst, s, rd.Format), 0, 0, 0, &texture(reader, s.index), None);
                }
            }
            let mut to = vec![
                barrier(writer, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON),
                barrier(&src, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE),
                barrier(&map.buffer, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE),
            ];
            if keep {
                to.push(barrier(reader, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST));
                to.push(barrier(&dst, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS));
            } else {
                to.push(barrier(reader, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST));
                to.push(barrier(&dst, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS));
            }
            l.ResourceBarrier(&to);
            l.SetComputeRootSignature(&self.root);
            l.SetPipelineState(&self.pso);
            let count = map.elements as u32;
            l.SetComputeRoot32BitConstants(0, 1, &count as *const u32 as *const _, 0);
            l.SetComputeRootShaderResourceView(1, src.GetGPUVirtualAddress());
            l.SetComputeRootShaderResourceView(2, map.buffer.GetGPUVirtualAddress());
            l.SetComputeRootUnorderedAccessView(3, dst.GetGPUVirtualAddress());
            l.Dispatch(count.div_ceil(1024).max(1), 1, 1);
            l.ResourceBarrier(&[
                barrier(&dst, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE),
                barrier(&src, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COMMON),
                barrier(&map.buffer, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COMMON),
            ]);
            for s in &rs {
                l.CopyTextureRegion(&texture(reader, s.index), 0, 0, 0, &placed(&dst, s, rd.Format), None);
            }
            l.ResourceBarrier(&[barrier(&dst, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON), barrier(reader, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON)]);
        }
        if first.is_some() {
            *pending = None;
        }
        Ok(Way::Remap)
    }
}

static SEQ: AtomicU64 = AtomicU64::new(0);
static WRITES: Mutex<Option<HashMap<usize, u64>>> = Mutex::new(None);
static SYNCED: Mutex<Option<HashMap<usize, u64>>> = Mutex::new(None);

pub static FILLS_COPY: AtomicU64 = AtomicU64::new(0);
pub static FILLS_REMAP: AtomicU64 = AtomicU64::new(0);
pub static FILLS_REFUSED: AtomicU64 = AtomicU64::new(0);

pub fn note_write(resource: usize) {
    if resource == 0 {
        return;
    }
    let n = SEQ.fetch_add(1, Relaxed) + 1;
    WRITES.lock().unwrap().get_or_insert_with(HashMap::new).insert(resource, n);
    FRAMES.lock().unwrap().get_or_insert_with(HashMap::new).insert(resource, crate::present::PRESENTS.load(Relaxed) + 1);
}

static FRAMES: Mutex<Option<HashMap<usize, u64>>> = Mutex::new(None);

pub fn written_in_frame_or_last(resource: usize, frame: u64) -> bool {
    FRAMES.lock().unwrap().as_ref().and_then(|m| m.get(&resource).copied()).is_some_and(|f| f + 1 >= frame)
}

pub fn forget(resource: usize) {
    if let Some(m) = WRITES.lock().unwrap().as_mut() {
        m.remove(&resource);
    }
    if let Some(m) = FRAMES.lock().unwrap().as_mut() {
        m.remove(&resource);
    }
    if let Some(m) = SYNCED.lock().unwrap().as_mut() {
        m.remove(&resource);
    }
}

pub fn newer_writer(reader: usize, others: &[usize]) -> Option<(usize, u64)> {
    let w = WRITES.lock().unwrap();
    let w = w.as_ref()?;
    let seen = w.get(&reader).copied().unwrap_or(0).max(SYNCED.lock().unwrap().as_ref().and_then(|s| s.get(&reader).copied()).unwrap_or(0));
    others.iter().filter(|o| **o != reader).filter_map(|o| w.get(o).map(|s| (*o, *s))).filter(|(_, s)| *s > seen).max_by_key(|(_, s)| *s)
}

pub fn synced(reader: usize, stamp: u64) {
    SYNCED.lock().unwrap().get_or_insert_with(HashMap::new).insert(reader, stamp);
}

fn remapper() -> Option<&'static Remapper> {
    static R: OnceLock<Option<Remapper>> = OnceLock::new();
    R.get_or_init(|| {
        let device = crate::device::device()?;
        match Remapper::new(unsafe { &crate::device::state(device).pc }) {
            Ok(r) => Some(r),
            Err(e) => {
                crate::warn(format_args!("aliased texture fills: the remap pass could not be made: {e}"));
                None
            }
        }
    })
    .as_ref()
}

type Maps = HashMap<([u64; 9], [u64; 9]), Option<Arc<GpuMap>>>;
static MAPS: Mutex<Option<Maps>> = Mutex::new(None);

fn console_desc(d: &crate::resource::ResourceDesc1) -> ResourceDesc {
    d.desc()
}

pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !std::env::var_os("BLACKBEBE_ALIAS_FILL").is_some_and(|v| v == "0"))
}

fn refused(reader: usize, stamp: u64, why: &str, rd: &ResourceDesc, wd: &ResourceDesc, final_: bool) {
    FILLS_REFUSED.fetch_add(1, Relaxed);
    if final_ {
        synced(reader, stamp);
    }
    static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap();
    if said.len() < 16 && !said.iter().any(|s| s == why) {
        said.push(why.to_string());
        crate::warn(format_args!("aliased texture not filled from its writer: {why}; reader {}x{}x{} format {} layout {:#x} flags {:#x}, writer format {} layout {:#x} flags {:#x}", rd.width, rd.height, rd.depth_or_array_size, rd.format, rd.layout, rd.flags, wd.format, wd.layout, wd.flags));
    }
}

pub fn before_read(reader: usize, list: &crate::list::State, upload: &dyn Fn(&[u8]) -> Option<(windows::Win32::Graphics::Direct3D12::ID3D12Resource, u64)>) {
    if !on() || reader == 0 {
        return;
    }
    let rs = unsafe { crate::resource::state(reader as *mut Header) };
    if rs.desc.dimension == crate::resource::DIMENSION_BUFFER {
        return;
    }
    let others: Vec<usize> = crate::resource::at_address(rs.va).into_iter().map(|p| p as usize).filter(|p| *p != reader).collect();
    if others.is_empty() {
        return;
    }
    let Some((writer, stamp)) = newer_writer(reader, &others) else { return };
    let Some(wd) = crate::resource::with_live(writer, |s| s.desc) else { return };
    let (rd, wdc) = (console_desc(&rs.desc), console_desc(&wd));
    let same_shape = (rd.dimension, rd.width, rd.height, rd.depth_or_array_size, rd.mip_levels, rd.sample_count.max(1)) == (wdc.dimension, wdc.width, wdc.height, wdc.depth_or_array_size, wdc.mip_levels, wdc.sample_count.max(1));
    if !same_shape {
        return refused(reader, stamp, "the writer has another shape (not written)", &rd, &wdc, true);
    }
    if !matches!(rd.dimension, 3 | 4) || rd.sample_count > 1 || (rd.flags | wdc.flags) & 0x2 != 0 {
        return refused(reader, stamp, "not a single-sample colour 2D or volume texture", &rd, &wdc, true);
    }
    if !crate::resource::cast32(crate::formats::resource_format(rd.format)) || !crate::resource::cast32(crate::formats::resource_format(wdc.format)) {
        return refused(reader, stamp, "the formats are not both 32 bits a texel (not written)", &rd, &wdc, true);
    }
    let (Some(wp), Some(rp)) = (unsafe { crate::resource::pc_resource(writer as *mut Header) }, unsafe { crate::resource::pc_resource(reader as *mut Header) }) else {
        return refused(reader, stamp, "a PC resource is missing", &rd, &wdc, true);
    };
    if windows::core::Interface::as_raw(&wp) == windows::core::Interface::as_raw(&rp) {
        return synced(reader, stamp);
    }
    let Some(remap) = remapper() else { return refused(reader, stamp, "no remap pass", &rd, &wdc, true) };
    let same = crate::resource::same_console_layout(&wdc, &rd);
    let map = if same {
        None
    } else {
        let key = (crate::resource::layout_key(&wdc), crate::resource::layout_key(&rd));
        let got = MAPS.lock().unwrap().get_or_insert_with(HashMap::new).get(&key).cloned();
        let got = match got {
            Some(m) => m,
            None => {
                let t = std::time::Instant::now();
                let (subs, total) = footprints(&remap.dev, &unsafe { rp.GetDesc() });
                let made = build_map(&wdc, &rd, &subs, total).and_then(|m| remap.gpu_map(m)).map(Arc::new);
                let m = match made {
                    Ok(m) => {
                        crate::warn(format_args!(
                            "aliased textures: a remap map for {}x{}x{} mips {}: writer format {} layout {:#x} flags {:#x} -> reader format {} layout {:#x} flags {:#x}: {} of {} reader texels read another writer texel, {} lie over bytes no writer texel covers (kept); built in {} ms",
                            rd.width, rd.height, rd.depth_or_array_size, rd.mip_levels, wdc.format, wdc.layout, wdc.flags, rd.format, rd.layout, rd.flags, m.moved, m.texels, m.kept, t.elapsed().as_millis()
                        ));
                        Some(m)
                    }
                    Err(e) => {
                        crate::warn(format_args!("aliased textures: no remap map for {}x{}: {e}", rd.width, rd.height));
                        None
                    }
                };
                MAPS.lock().unwrap().get_or_insert_with(HashMap::new).insert(key, m.clone());
                m
            }
        };
        match got {
            Some(m) if m.moved == 0 && m.kept == 0 => None,
            Some(m) => Some(m),
            None => return refused(reader, stamp, "XG built no map", &rd, &wdc, true),
        }
    };
    let dispatch = list.desc.list_type != 3 && list.desc.list_type != crate::queue::TYPE_DMA;
    let r = crate::list::with_current(list, |l| unsafe { remap.record(l, &wp, &rp, map.as_deref(), dispatch, upload) });
    match r {
        None => {}
        Some(Ok(way)) => {
            synced(reader, stamp);
            match way {
                Way::Copy => FILLS_COPY.fetch_add(1, Relaxed),
                Way::Remap => FILLS_REMAP.fetch_add(1, Relaxed),
            };
            static SAID: Mutex<Vec<([u64; 9], [u64; 9])>> = Mutex::new(Vec::new());
            let key = (crate::resource::layout_key(&wdc), crate::resource::layout_key(&rd));
            let new = {
                let mut said = SAID.lock().unwrap();
                let new = said.len() < 64 && !said.contains(&key);
                if new {
                    said.push(key);
                }
                new
            };
            if new {
                crate::warn(format_args!("aliased texture filled from its writer (, {way:?}): {}x{}x{} writer format {} layout {:#x} flags {:#x} -> reader format {} layout {:#x} flags {:#x} at {:#x}", rd.width, rd.height, rd.depth_or_array_size, wdc.format, wdc.layout, wdc.flags, rd.format, rd.layout, rd.flags, rs.va));
            }
            if crate::framenotes::on() {
                let name = |r: &ID3D12Resource, va: u64| format!("{:#x} va {va:#x}", windows::core::Interface::as_raw(r) as usize);
                let how = match (way, &map) {
                    (Way::Remap, Some(m)) => format!("remapped through XG's two layouts ({} of {} texels moved, {} kept)", m.moved, m.texels, m.kept),
                    _ => "the same console layout, texel for texel".to_string(),
                };
                crate::framenotes::note(format!("copy from {} to {}: aliased texture fill, writer format {} layout {:#x} flags {:#x} -> reader format {} layout {:#x} flags {:#x}: {how}", name(&wp, rs.va), name(&rp, rs.va), wdc.format, wdc.layout, wdc.flags, rd.format, rd.layout, rd.flags));
            }
        }
        Some(Err(e)) => refused(reader, stamp, &e, &rd, &wdc, dispatch),
    }
}
