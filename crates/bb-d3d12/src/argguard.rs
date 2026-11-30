
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

use crate::draw::IndirectSource;
use crate::signature::IndirectKind;

pub const GUARD_RING: u64 = 4 << 20;
pub const GUARD_MAX_BYTES: u64 = 64 << 10;

pub const CS: &str = r#"
cbuffer c : register(b0) { uint kind; uint stride; uint count; uint words; uint slot; uint fresh; };
ByteAddressBuffer src : register(t0);
RWByteAddressBuffer dst : register(u0);
RWByteAddressBuffer tally : register(u1);
groupshared uint cost[64];
groupshared uint used;
groupshared uint refused_budget;
groupshared uint refused_bound;
groupshared uint largest;
groupshared uint wide_kept;
groupshared uint wide_refused;
[numthreads(64, 1, 1)]
void main(uint gi : SV_GroupIndex) {
    if (gi == 0) {
        // A slot another piece wrote since (reused after SLOTS pieces) is read as at most the budget.
        used = fresh != 0 ? 0u : min(tally.Load(64u + 4u * slot), BUDGET);
        refused_budget = 0u;
        refused_bound = 0u;
        largest = 0u;
        wide_kept = 0u;
        wide_refused = 0u;
    }
    GroupMemoryBarrierWithGroupSync();
    for (uint base = 0; base < count; base += 64) {
        uint i = base + gi;
        uint c = 0;
        bool over = false;
        uint at = i * stride;
        // a dispatch's checked copy is in draw.rs wide_args' layout (2 root constants, then the
        // dispatch: 20 bytes a command); other kinds keep the source's stride.
        uint oat = kind == 3 ? i * 20u : at;
        bool wide = false;
        if (i < count) {
            if (kind != 3) {
                for (uint k = 0; k < words; k++) dst.Store(at + 4 * k, src.Load(at + 4 * k));
            }
            uint a = src.Load(at);
            uint b = src.Load(at + 4);
            uint z = src.Load(at + 8);
            if (kind == 2) {
                over = !(a == 0 || b == 0 || z == 0) && !(a <= 65535 && b == 1 && z == 1);
                c = over || b == 0 || z == 0 ? 0u : a * 128u;
            } else if (kind == 3) {
                // X over 65,535 runs folded as W x (K Y) x Z (draw.rs wide_shape); refused when Y
                // or Z is over 65,535, K Y is, or there are more than GROUPS_MAX groups. a <= GROUPS_MAX and
                // b <= GROUPS_MAX / a keep every product below 2^32.
                uint wx = a, wy = b, wc = 0u, ww = 0u;
                bool empty = a == 0 || b == 0 || z == 0;
                over = !empty && (a > GROUPS_MAX || b > 65535 || z > 65535 || b > GROUPS_MAX / a || z > GROUPS_MAX / (a * b));
                if (!empty && !over && a > 65535) {
                    uint k0 = (a + 65534u) / 65535u;
                    ww = (a + k0 - 1u) / k0;
                    uint kk = (a + ww - 1u) / ww;
                    if (b > 65535u / kk) {
                        over = true;
                    } else {
                        wx = ww;
                        wy = kk * b;
                        wc = a;
                        wide = true;
                    }
                }
                if (empty || over) {
                    wx = 0u;
                    wc = 0u;
                    ww = 0u;
                }
                if (over && a > 65535u) InterlockedAdd(wide_refused, 1u);
                dst.Store(oat, wc);
                dst.Store(oat + 4u, ww);
                dst.Store(oat + 8u, wx);
                dst.Store(oat + 12u, wy);
                dst.Store(oat + 16u, z);
                // Kept: a x b x z <= GROUPS_MAX (2^24), x 64 <= 2^30.
                c = over ? 0u : a * b * z * 64u;
            } else {
                over = a != 0 && b > WORK_MAX / a;
                c = over ? 0u : a * b;
            }
        }
        cost[gi] = c;
        if (over) InterlockedAdd(refused_bound, 1u);
        GroupMemoryBarrierWithGroupSync();
        // The commands of this pass in order: each fits whole in what is left of the budget or runs empty
        // (its cost word set to all ones), and costs nothing then.
        if (gi == 0) {
            uint n = min(64u, count - base);
            for (uint j = 0; j < n; j++) {
                uint cj = cost[j];
                if (cj == 0u) continue;
                if (cj > BUDGET - used) {
                    cost[j] = 0xFFFFFFFFu;
                    refused_budget += 1u;
                } else {
                    used += cj;
                    largest = max(largest, cj);
                }
            }
        }
        GroupMemoryBarrierWithGroupSync();
        if (i < count && (over || cost[gi] == 0xFFFFFFFFu)) {
            if (kind == 3) {
                dst.Store(oat, 0u);
                dst.Store(oat + 4u, 0u);
                dst.Store(oat + 8u, 0u);
            } else {
                dst.Store(at, 0u);
            }
        } else if (i < count && wide) {
            InterlockedAdd(wide_kept, 1u);
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (gi == 0) {
        tally.Store(64u + 4u * slot, used);
        uint o;
        tally.InterlockedAdd(0u, 1u, o);
        tally.InterlockedAdd(4u, count, o);
        tally.InterlockedAdd(8u, refused_bound, o);
        tally.InterlockedAdd(12u, refused_budget, o);
        tally.InterlockedMax(16u, largest, o);
        tally.InterlockedMax(20u, used, o);
        tally.InterlockedAdd(24u, wide_kept, o);
        tally.InterlockedAdd(28u, wide_refused, o);
    }
}
"#;

pub const TALLY_CALLS: usize = 0;
pub const TALLY_COMMANDS: usize = 1;
pub const TALLY_REFUSED_BOUND: usize = 2;
pub const TALLY_REFUSED_BUDGET: usize = 3;
pub const TALLY_LARGEST_KEPT: usize = 4;
pub const TALLY_LARGEST_PIECE: usize = 5;
pub const TALLY_WIDE: usize = 6;
pub const TALLY_WIDE_REFUSED: usize = 7;
pub const SLOTS: u32 = 16_384;
const TALLY_BYTES: u64 = 64 + 4 * SLOTS as u64;

pub fn budget() -> u32 {
    static B: OnceLock<u32> = OnceLock::new();
    *B.get_or_init(|| {
        let log2 = std::env::var("BLACKBEBE_INDIRECT_BUDGET_LOG2").ok().and_then(|v| v.trim().parse::<u32>().ok()).filter(|n| (20..=31).contains(n)).unwrap_or(28);
        1u32 << log2
    })
}

pub fn shader_source() -> String {
    shader_source_with(budget())
}

pub fn shader_source_with(budget: u32) -> String {
    format!("#define WORK_MAX {}u\n#define GROUPS_MAX {}u\n#define BUDGET {budget}u\n{CS}", crate::draw::INDIRECT_WORK_MAX, crate::draw::INDIRECT_GROUPS_MAX)
}

pub fn cost_of(kind: IndirectKind, w: &[u32]) -> u64 {
    let mut c = w.to_vec();
    if crate::draw::check_indirect_args(kind, &mut c).is_some() {
        return 0;
    }
    match kind {
        IndirectKind::Draw | IndirectKind::DrawIndexed => w[0] as u64 * w[1] as u64,
        IndirectKind::Mesh if w[1] == 0 || w[2] == 0 => 0,
        IndirectKind::Mesh => w[0] as u64 * 128,
        IndirectKind::Dispatch => w[0] as u64 * w[1] as u64 * w[2] as u64 * 64,
    }
}

pub fn kind_number(kind: IndirectKind) -> Option<u32> {
    match kind {
        IndirectKind::Draw => Some(0),
        IndirectKind::DrawIndexed => Some(1),
        IndirectKind::Mesh => Some(2),
        IndirectKind::Dispatch => Some(3),
    }
}

pub const CHECKED_READ: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATES(D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT.0 | D3D12_RESOURCE_STATE_COPY_SOURCE.0);

pub struct ArgGuard {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    ring: ID3D12Resource,
    at: AtomicU64,
    tally: ID3D12Resource,
    back: ID3D12Resource,
    back_cpu: *const u32,
    slots: std::sync::Mutex<std::collections::HashMap<usize, u32>>,
    next_slot: std::sync::atomic::AtomicU32,
}

unsafe impl Send for ArgGuard {}
unsafe impl Sync for ArgGuard {}

pub static GUARDED: AtomicU64 = AtomicU64::new(0);

impl ArgGuard {
    pub fn new(dev: &ID3D12Device) -> Result<ArgGuard, String> {
        Self::with_budget(dev, budget())
    }

    pub fn with_budget(dev: &ID3D12Device, budget: u32) -> Result<ArgGuard, String> {
        fn e(what: &'static str) -> impl Fn(windows::core::Error) -> String {
            move |e| format!("{what}: {e}")
        }
        let constants = D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 { Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 6 } },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        };
        let view = |t: D3D12_ROOT_PARAMETER_TYPE| D3D12_ROOT_PARAMETER { ParameterType: t, Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 0 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL };
        let tally_view = D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV, Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 1, RegisterSpace: 0 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL };
        let params = [constants, view(D3D12_ROOT_PARAMETER_TYPE_SRV), view(D3D12_ROOT_PARAMETER_TYPE_UAV), tally_view];
        let desc = D3D12_ROOT_SIGNATURE_DESC { NumParameters: params.len() as u32, pParameters: params.as_ptr(), ..Default::default() };
        let was = crate::dxc::WAIT_FULLY.with(|w| w.replace(true));
        let dxil = crate::dxc::urgently(|| crate::dxc::compile(&shader_source_with(budget), "cs_6_6"));
        crate::dxc::WAIT_FULLY.with(|w| w.set(was));
        let dxil = dxil?;
        unsafe {
            let mut blob = None;
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None).map_err(e("the argument guard's root signature"))?;
            let blob = blob.ok_or("no root signature blob")?;
            let root: ID3D12RootSignature = dev.CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())).map_err(e("the argument guard's root signature"))?;
            let pdesc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: dxil.as_ptr() as *const _, BytecodeLength: dxil.len() },
                ..Default::default()
            };
            let pso = dev.CreateComputePipelineState(&pdesc);
            drop(std::mem::ManuallyDrop::into_inner(pdesc.pRootSignature));
            let pso: ID3D12PipelineState = pso.map_err(e("the argument guard's pipeline"))?;
            let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
            let rdesc = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: GUARD_RING, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, ..Default::default() };
            let mut ring: Option<ID3D12Resource> = None;
            dev.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &rdesc, D3D12_RESOURCE_STATE_COMMON, None, &mut ring).map_err(e("the argument guard's buffer"))?;
            let tdesc = D3D12_RESOURCE_DESC { Width: TALLY_BYTES, ..rdesc };
            let mut tally: Option<ID3D12Resource> = None;
            dev.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &tdesc, D3D12_RESOURCE_STATE_COMMON, None, &mut tally).map_err(e("the argument guard's tally"))?;
            let bheap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
            let bdesc = D3D12_RESOURCE_DESC { Width: 64, Flags: D3D12_RESOURCE_FLAG_NONE, ..rdesc };
            let mut back: Option<ID3D12Resource> = None;
            dev.CreateCommittedResource(&bheap, D3D12_HEAP_FLAG_NONE, &bdesc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut back).map_err(e("the argument guard's read-back"))?;
            let back = back.ok_or("no read-back")?;
            let mut p = std::ptr::null_mut();
            back.Map(0, None, Some(&mut p)).map_err(e("mapping the argument guard's read-back"))?;
            std::ptr::write_bytes(p as *mut u8, 0, 64);
            Ok(ArgGuard {
                root,
                pso,
                ring: ring.ok_or("no buffer")?,
                at: AtomicU64::new(0),
                tally: tally.ok_or("no tally")?,
                back,
                back_cpu: p as *const u32,
                slots: std::sync::Mutex::new(std::collections::HashMap::new()),
                next_slot: std::sync::atomic::AtomicU32::new(0),
            })
        }
    }

    fn alloc(&self, len: u64) -> u64 {
        let len = len.next_multiple_of(16);
        loop {
            let cur = self.at.load(Relaxed);
            let mut at = cur.next_multiple_of(16);
            if at % GUARD_RING + len > GUARD_RING {
                at = (at / GUARD_RING + 1) * GUARD_RING;
            }
            if self.at.compare_exchange(cur, at + len, Relaxed, Relaxed).is_ok() {
                return at % GUARD_RING;
            }
        }
    }

    fn slot_of(&self, piece: usize) -> (u32, bool) {
        let mut m = self.slots.lock().unwrap();
        if let Some(s) = m.get(&piece) {
            return (*s, false);
        }
        if m.len() >= 4 * SLOTS as usize {
            m.clear();
        }
        let s = self.next_slot.fetch_add(1, Relaxed) % SLOTS;
        m.insert(piece, s);
        (s, true)
    }

    pub fn forget_piece(&self, piece: usize) {
        self.slots.lock().unwrap().remove(&piece);
    }

    pub fn totals(&self) -> [u32; 8] {
        let mut t = [0u32; 8];
        for (k, w) in t.iter_mut().enumerate() {
            *w = unsafe { std::ptr::read_volatile(self.back_cpu.add(k)) };
        }
        t
    }

    pub fn report(&self) -> String {
        let t = self.totals();
        format!(
            "GPU check totals (, as of the last copy back): {} calls, {} commands, {} over the single-command bounds, {} over their piece's work budget of {} (run empty), largest command kept {} work, largest piece total {}; dispatch commands over 65,535 groups in X: {} run folded, {} refused",
            t[TALLY_CALLS],
            t[TALLY_COMMANDS],
            t[TALLY_REFUSED_BOUND],
            t[TALLY_REFUSED_BUDGET],
            budget(),
            t[TALLY_LARGEST_KEPT],
            t[TALLY_LARGEST_PIECE],
            t[TALLY_WIDE],
            t[TALLY_WIDE_REFUSED]
        )
    }

    pub unsafe fn record(&self, l: &ID3D12GraphicsCommandList, src: &IndirectSource, kind: IndirectKind, stride: u32, max: u32) -> Result<(IndirectSource, D3D12_RESOURCE_BARRIER), String> {
        let k = kind_number(kind).ok_or("a signature the guard does not check")?;
        if max == 0 || stride % 4 != 0 || stride < kind.arg_bytes() {
            return Err(format!("{max} commands at stride {stride}"));
        }
        let bytes = max as u64 * stride as u64;
        if bytes > GUARD_MAX_BYTES {
            return Err(format!("{max} commands at stride {stride} ({bytes} bytes; at most {GUARD_MAX_BYTES} are checked per call)"));
        }
        let out = if kind == IndirectKind::Dispatch { max as u64 * crate::draw::WIDE_STRIDE as u64 } else { bytes };
        let at = self.alloc(out);
        let words = kind.arg_bytes() / 4;
        let (slot, fresh) = self.slot_of(windows::core::Interface::as_raw(l) as usize);
        let n = GUARDED.fetch_add(1, Relaxed);
        unsafe {
            l.ResourceBarrier(&[
                crate::present::barrier(&self.ring, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                crate::present::barrier(&self.tally, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
            ]);
            l.SetComputeRootSignature(&self.root);
            l.SetPipelineState(&self.pso);
            let c = [k, stride, max, words, slot, fresh as u32];
            l.SetComputeRoot32BitConstants(0, c.len() as u32, c.as_ptr() as *const _, 0);
            l.SetComputeRootShaderResourceView(1, src.resource.GetGPUVirtualAddress() + src.offset);
            l.SetComputeRootUnorderedAccessView(2, self.ring.GetGPUVirtualAddress() + at);
            l.SetComputeRootUnorderedAccessView(3, self.tally.GetGPUVirtualAddress());
            l.Dispatch(1, 1, 1);
            if n % 256 == 0 {
                l.ResourceBarrier(&[
                    crate::present::barrier(&self.ring, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, CHECKED_READ),
                    crate::present::barrier(&self.tally, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE),
                ]);
                l.CopyBufferRegion(&self.back, 0, &self.tally, 0, 64);
                l.ResourceBarrier(&[crate::present::barrier(&self.tally, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
            } else {
                l.ResourceBarrier(&[
                    crate::present::barrier(&self.ring, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, CHECKED_READ),
                    crate::present::barrier(&self.tally, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON),
                ]);
            }
        }
        if n % 100_000 == 0 {
            crate::warn(format_args!(
                "indirect draw / mesh arguments written by the GPU, checked on the GPU before the call: {} calls so far; {} indirect draws not drawn because their argument buffer's writer was not run; {}",
                n + 1,
                crate::draw::INDIRECT_STALE.load(Relaxed),
                self.report()
            ));
        }
        let checked = IndirectSource { resource: self.ring.clone(), offset: at, transition: false, va: src.va, from: "GPU-written buffer, checked on the GPU" };
        Ok((checked, crate::present::barrier(&self.ring, CHECKED_READ, D3D12_RESOURCE_STATE_COMMON)))
    }
}

static G: OnceLock<Option<ArgGuard>> = OnceLock::new();

pub fn piece_made(piece: usize) {
    if let Some(Some(g)) = G.get() {
        g.forget_piece(piece);
    }
}

pub fn guard_if_made() -> Option<&'static ArgGuard> {
    G.get().and_then(|g| g.as_ref())
}

pub fn guard() -> Option<&'static ArgGuard> {
    G.get_or_init(|| {
        let device = crate::device::device()?;
        let dev = unsafe { &crate::device::state(device).pc };
        match ArgGuard::new(dev) {
            Ok(g) => Some(g),
            Err(e) => {
                crate::warn(format_args!("the indirect argument guard could not be made: {e} (indirect draws whose arguments the GPU writes are not drawn)"));
                None
            }
        }
    })
    .as_ref()
}
