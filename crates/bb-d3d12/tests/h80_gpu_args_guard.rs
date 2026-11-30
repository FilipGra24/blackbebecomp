
use bb_d3d12::argguard::{ArgGuard, CHECKED_READ, GUARD_RING};
#[allow(unused_imports)]
use bb_d3d12::argguard::{TALLY_CALLS, TALLY_COMMANDS, TALLY_REFUSED_BOUND, TALLY_REFUSED_BUDGET};
use bb_d3d12::draw::{INDIRECT_DRAW_READ, INDIRECT_WORK_MAX, IndirectPlan, IndirectSource, check_indirect_args, draw_start_pair, pc_command_signature, record_constants_patch};
use bb_d3d12::signature::IndirectKind;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

unsafe fn buffer(dev: &ID3D12Device, width: u64, heap: D3D12_HEAP_TYPE, flags: D3D12_RESOURCE_FLAGS) -> ID3D12Resource {
    let h = D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: width, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, Flags: flags, ..Default::default() };
    let state = match heap {
        D3D12_HEAP_TYPE_UPLOAD => D3D12_RESOURCE_STATE_GENERIC_READ,
        D3D12_HEAP_TYPE_READBACK => D3D12_RESOURCE_STATE_COPY_DEST,
        _ => D3D12_RESOURCE_STATE_COMMON,
    };
    let mut r: Option<ID3D12Resource> = None;
    unsafe { dev.CreateCommittedResource(&h, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut r) }.expect("buffer");
    r.unwrap()
}

fn transition(r: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    bb_d3d12::present::barrier(r, before, after)
}

struct Gpu {
    dev: ID3D12Device,
    queue: ID3D12CommandQueue,
    debug: bool,
}

fn gpu() -> Option<Gpu> {
    unsafe {
        let mut dbg: Option<ID3D12Debug> = None;
        let debug = D3D12GetDebugInterface(&mut dbg).is_ok() && dbg.is_some();
        if let Some(d) = &dbg {
            d.EnableDebugLayer();
        }
        let mut dev: Option<ID3D12Device> = None;
        if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev).is_err() {
            return None;
        }
        let dev = dev.unwrap();
        eprintln!("debug layer: {}", if debug { "on" } else { "not on this PC" });
        let queue: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).unwrap();
        Some(Gpu { dev, queue, debug })
    }
}

impl Gpu {
    unsafe fn run(&self, l: &ID3D12GraphicsCommandList) {
        unsafe {
            l.Close().expect("close");
            self.queue.ExecuteCommandLists(&[Some(l.cast::<ID3D12CommandList>().unwrap())]);
            let fence: ID3D12Fence = self.dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            self.queue.Signal(&fence, 1).unwrap();
            fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).unwrap();
            self.dev.GetDeviceRemovedReason().expect("device removed");
        }
    }
}

fn cases() -> Vec<(IndirectKind, u32, Vec<u32>)> {
    use IndirectKind::*;
    let m = INDIRECT_WORK_MAX as u32;
    vec![
        (Draw, 16, vec![3, 1, 7, 2]),
        (Draw, 16, vec![0, 0, 0, 0]),
        (Draw, 16, vec![0, u32::MAX, 0, 0]),
        (Draw, 16, vec![m, 1, 0, 0]),
        (Draw, 16, vec![m + 1, 1, 0, 0]),
        (Draw, 16, vec![1 << 13, 1 << 13, 0, 0]),
        (Draw, 16, vec![(1 << 13) + 1, 1 << 13, 0, 0]),
        (Draw, 16, vec![0xbf80_002a, 0x3ee3_873a, 0xbd4c_cd10, 0x3f4a_30e7]),
        (Draw, 16, vec![u32::MAX, u32::MAX, 5, 6]),
        (DrawIndexed, 20, vec![6, 2, 0, 5, 3]),
        (DrawIndexed, 20, vec![64, 1 << 20, 0, 0, 0]),
        (DrawIndexed, 20, vec![65, 1 << 20, 3, 4, 5]),
        (DrawIndexed, 20, vec![0x3f80_0000, 0x3f4a_3f50, 0, 6, 1]),
        (Mesh, 12, vec![65_535, 1, 1]),
        (Mesh, 12, vec![65_536, 1, 1]),
        (Mesh, 12, vec![70_000, 0, 1]),
        (Mesh, 12, vec![4, 2, 1]),
        (Mesh, 12, vec![0, 1, 1]),
        (Mesh, 12, vec![u32::MAX, u32::MAX, u32::MAX]),
        (Dispatch, 12, vec![16, 1, 1]),
        (Dispatch, 12, vec![65_535, 256, 1]),
        (Dispatch, 12, vec![65_535, 257, 1]),
        (Dispatch, 12, vec![65_536, 1, 1]),
        (Dispatch, 12, vec![1, 65_536, 1]),
        (Dispatch, 12, vec![1, 1, 65_536]),
        (Dispatch, 12, vec![300, 300, 300]),
        (Dispatch, 12, vec![256, 256, 256]),
        (Dispatch, 12, vec![65_535, 65_535, 1]),
        (Dispatch, 12, vec![0, u32::MAX, u32::MAX]),
        (Dispatch, 12, vec![0x3f80_0000, 0x3f80_0000, 0x3f80_0000]),
        (Dispatch, 16, vec![7, 3, 2]),
    ]
}

#[test]
fn guard_output_matches_the_cpu_check() {
    let Some(g) = gpu() else {
        eprintln!("no D3D12 device: skipped");
        return;
    };
    check_guard(&g);
}

fn check_guard(g: &Gpu) {
    let cases = cases();
    unsafe {
        let guard = ArgGuard::new(&g.dev).expect("guard");
        let n = cases.len() as u64;
        let up = buffer(&g.dev, 256 * n, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE);
        let mut p = std::ptr::null_mut();
        up.Map(0, None, Some(&mut p)).unwrap();
        for (k, (_, _, w)) in cases.iter().enumerate() {
            std::ptr::copy_nonoverlapping(w.as_ptr(), (p as *mut u8).add(256 * k) as *mut u32, w.len());
        }
        let src = buffer(&g.dev, 256 * n, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_NONE);
        let alloc: ID3D12CommandAllocator = g.dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let l: ID3D12GraphicsCommandList = g.dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
        l.ResourceBarrier(&[transition(&src, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
        l.CopyBufferRegion(&src, 0, &up, 0, 256 * n);
        l.ResourceBarrier(&[transition(&src, D3D12_RESOURCE_STATE_COPY_DEST, INDIRECT_DRAW_READ)]);
        let back = buffer(&g.dev, 256 * n, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE);
        for (k, (kind, stride, _)) in cases.iter().enumerate() {
            guard.forget_piece(l.as_raw() as usize);
            let s = IndirectSource { resource: src.clone(), offset: 256 * k as u64, transition: true, va: 0, from: "test" };
            let (checked, gback) = guard.record(&l, &s, *kind, *stride, 1).expect("guard record");
            let out = if *kind == IndirectKind::Dispatch { bb_d3d12::draw::WIDE_STRIDE as u64 } else { kind.arg_bytes() as u64 };
            assert!(checked.offset + out <= GUARD_RING);
            l.CopyBufferRegion(&back, 256 * k as u64, &checked.resource, checked.offset, out);
            l.ResourceBarrier(&[gback]);
        }
        l.ResourceBarrier(&[transition(&src, INDIRECT_DRAW_READ, D3D12_RESOURCE_STATE_COMMON)]);
        g.run(&l);
        let mut r = std::ptr::null_mut();
        back.Map(0, None, Some(&mut r)).unwrap();
        let mut wrong = Vec::new();
        for (k, (kind, _, w)) in cases.iter().enumerate() {
            let dispatch = *kind == IndirectKind::Dispatch;
            let got = std::slice::from_raw_parts((r as *const u8).add(256 * k) as *const u32, if dispatch { 5 } else { w.len() }).to_vec();
            let mut want = w.clone();
            let mut refused = check_indirect_args(*kind, &mut want).is_some();
            if !refused && bb_d3d12::argguard::cost_of(*kind, w) > bb_d3d12::argguard::budget() as u64 {
                want[0] = 0;
                refused = true;
            }
            if dispatch {
                want = bb_d3d12::draw::wide_args([want[0], want[1], want[2]]).to_vec();
            }
            let ok = got == want;
            eprintln!("{kind:?} {w:x?}: GPU copy {got:x?}, CPU check {}: {}", if refused { "refuses" } else { "keeps" }, if ok { "same" } else { "DIFFERENT" });
            if !ok {
                wrong.push(k);
            }
        }
        let messages = debug_messages(&g.dev, g.debug);
        for m in &messages {
            eprintln!("debug layer: {m}");
        }
        assert!(wrong.is_empty(), "cases {wrong:?} differ");
        assert!(messages.is_empty(), "{} debug layer messages", messages.len());
    }
}

const VS: &str = r#"
cbuffer c : register(b0) { uint4 row0; uint4 row1; };
RWByteAddressBuffer o : register(u0);
float4 main(uint v : SV_VertexID, uint i : SV_InstanceID) : SV_Position {
    bool kept = row0.x == 11 && row1.z == 15;
    uint at = (v + 16 * i) & 63;
    if (v < 64 && i < 64) o.Store(at * 4, kept ? 1 + row1.x * 1000 + row1.y : 0xDEAD);
    else o.InterlockedAdd(252, 1);
    return float4(0, 0, 0, 1);
}
"#;

struct DrawCase {
    name: &'static str,
    kind: IndirectKind,
    stride: u32,
    words: [u32; 5],
    want: (usize, u32),
}

const DRAWS: &[DrawCase] = &[
    DrawCase { name: "indexed 6 x 2", kind: IndirectKind::DrawIndexed, stride: 20, words: [6, 2, 0, 5, 3], want: (12, 1 + 5 * 1000 + 3) },
    DrawCase { name: "draw 3 x 1", kind: IndirectKind::Draw, stride: 16, words: [3, 1, 7, 2, 0], want: (3, 1 + 7 * 1000 + 2) },
    DrawCase { name: "draw over", kind: IndirectKind::Draw, stride: 16, words: [9_000, 8_000, 0, 4, 0], want: (0, 0) },
    DrawCase { name: "indexed over", kind: IndirectKind::DrawIndexed, stride: 20, words: [6, 12_000_000, 0, 6, 1], want: (0, 0) },
    DrawCase { name: "indexed 4 x 3", kind: IndirectKind::DrawIndexed, stride: 20, words: [4, 3, 0, 9, 1], want: (12, 1 + 9 * 1000 + 1) },
    DrawCase { name: "draw 2 x 4", kind: IndirectKind::Draw, stride: 16, words: [2, 4, 0, 6, 0], want: (8, 1 + 6) },
];

#[test]
fn guarded_indirect_draws_from_a_gpu_buffer() {
    let Some(g) = gpu() else {
        eprintln!("no D3D12 device: skipped");
        return;
    };
    check_guard(&g);
    unsafe {
        let dev = &g.dev;
        let guard = ArgGuard::new(dev).expect("guard");
        let root_view = |t: D3D12_ROOT_PARAMETER_TYPE, reg: u32| D3D12_ROOT_PARAMETER { ParameterType: t, Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: reg, RegisterSpace: 0 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL };
        let params = [root_view(D3D12_ROOT_PARAMETER_TYPE_CBV, 0), root_view(D3D12_ROOT_PARAMETER_TYPE_UAV, 0)];
        let rs_desc = D3D12_ROOT_SIGNATURE_DESC { NumParameters: params.len() as u32, pParameters: params.as_ptr(), ..Default::default() };
        let mut blob = None;
        D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None).unwrap();
        let blob = blob.unwrap();
        let root: ID3D12RootSignature = dev.CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())).unwrap();
        bb_d3d12::dxc::WAIT_FULLY.with(|w| w.set(true));
        let vs = bb_d3d12::dxc::compile(VS, "vs_6_6").expect("compile vs");
        let mut gdesc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())),
            VS: D3D12_SHADER_BYTECODE { pShaderBytecode: vs.as_ptr() as *const _, BytecodeLength: vs.len() },
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC { FillMode: D3D12_FILL_MODE_SOLID, CullMode: D3D12_CULL_MODE_NONE, DepthClipEnable: true.into(), ..Default::default() },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_POINT,
            NumRenderTargets: 0,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        gdesc.DepthStencilState.DepthEnable = false.into();
        let draw_pso: ID3D12PipelineState = dev.CreateGraphicsPipelineState(&gdesc).expect("graphics pipeline");
        drop(std::mem::ManuallyDrop::into_inner(gdesc.pRootSignature));
        let ring = buffer(dev, 8192, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE);
        let mut p = std::ptr::null_mut();
        ring.Map(0, None, Some(&mut p)).unwrap();
        let p = p as *mut u8;
        let block: [u32; 8] = [11, 12, 13, 14, 0xAAAA, 0xBBBB, 15, 16];
        for (k, c) in DRAWS.iter().enumerate() {
            std::ptr::copy_nonoverlapping(block.as_ptr(), p.add(256 * (1 + k)) as *mut u32, 8);
            std::ptr::copy_nonoverlapping(c.words.as_ptr(), p.add(4096 + 256 * k) as *mut u32, 5);
        }
        let args = buffer(dev, 256 * DRAWS.len() as u64, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_NONE);
        let ibuf = buffer(dev, 256, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE);
        let mut q = std::ptr::null_mut();
        ibuf.Map(0, None, Some(&mut q)).unwrap();
        std::ptr::copy_nonoverlapping([0u16, 1, 2, 3, 4, 5].as_ptr(), q as *mut u16, 6);
        let patch = buffer(dev, 65536, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_NONE);
        let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let l: ID3D12GraphicsCommandList = dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
        l.ResourceBarrier(&[transition(&args, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
        l.CopyBufferRegion(&args, 0, &ring, 4096, 256 * DRAWS.len() as u64);
        l.ResourceBarrier(&[transition(&args, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON)]);
        let mut outs = Vec::new();
        for (k, c) in DRAWS.iter().enumerate() {
            let k = k as u64;
            let out = buffer(dev, 256, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
            let source = IndirectSource { resource: args.clone(), offset: 256 * k, transition: true, va: 0, from: "GPU-written buffer" };
            let plan = IndirectPlan { signature: pc_command_signature(dev, c.kind, c.stride).expect("signature"), max: 1, args: source, count: None };
            l.SetGraphicsRootSignature(&root);
            l.SetPipelineState(&draw_pso);
            let (to, back) = plan.transitions(INDIRECT_DRAW_READ);
            l.ResourceBarrier(&to);
            let (checked, gback) = guard.record(&l, &plan.args, c.kind, c.stride, 1).expect("guard record");
            l.SetPipelineState(&draw_pso);
            let checked = IndirectPlan { signature: plan.signature.clone(), max: 1, args: checked, count: None };
            let place = 256 * k;
            record_constants_patch(&l, &patch, &ring, &[(256 * (1 + k), place, 32, 16)], &checked.args, draw_start_pair(c.kind).unwrap());
            l.SetGraphicsRootConstantBufferView(0, patch.GetGPUVirtualAddress() + place);
            l.SetGraphicsRootUnorderedAccessView(1, out.GetGPUVirtualAddress());
            l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_POINTLIST);
            l.IASetIndexBuffer(Some(&D3D12_INDEX_BUFFER_VIEW { BufferLocation: ibuf.GetGPUVirtualAddress(), SizeInBytes: 12, Format: DXGI_FORMAT_R16_UINT }));
            l.RSSetViewports(&[D3D12_VIEWPORT { Width: 1.0, Height: 1.0, MaxDepth: 1.0, ..Default::default() }]);
            l.RSSetScissorRects(&[windows::Win32::Foundation::RECT { left: 0, top: 0, right: 1, bottom: 1 }]);
            l.OMSetRenderTargets(0, None, false, None);
            l.ResourceBarrier(&[transition(&out, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
            checked.call(&l);
            let mut after = vec![transition(&patch, D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER, D3D12_RESOURCE_STATE_COMMON), transition(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON), gback];
            after.extend(back);
            l.ResourceBarrier(&after);
            outs.push(out);
        }
        let back = buffer(dev, 256 * DRAWS.len() as u64, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE);
        for (k, out) in outs.iter().enumerate() {
            l.CopyBufferRegion(&back, 256 * k as u64, out, 0, 256);
        }
        let t = std::time::Instant::now();
        g.run(&l);
        eprintln!("the list ran in {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
        let mut r = std::ptr::null_mut();
        back.Map(0, None, Some(&mut r)).unwrap();
        let mut failures = Vec::new();
        for (k, c) in DRAWS.iter().enumerate() {
            let got = std::slice::from_raw_parts((r as *const u32).add(64 * k), 64);
            let written: Vec<(usize, u32)> = got.iter().copied().enumerate().filter(|(_, v)| *v != 0).collect();
            let ok = written.len() == c.want.0 && written.iter().all(|(_, v)| *v == c.want.1);
            eprintln!("{:<14} {} slots written, values {:?}: {}", c.name, written.len(), written.iter().map(|w| w.1).collect::<std::collections::BTreeSet<_>>(), if ok { "as expected" } else { "WRONG" });
            if !ok {
                failures.push(c.name);
            }
        }
        let messages = debug_messages(dev, g.debug);
        for m in &messages {
            eprintln!("debug layer: {m}");
        }
        assert!(failures.is_empty(), "{failures:?}");
        assert!(messages.is_empty(), "{} debug layer messages", messages.len());
        let _ = CHECKED_READ;
    }
}

unsafe fn debug_messages(dev: &ID3D12Device, debug: bool) -> Vec<String> {
    let mut messages = Vec::new();
    if !debug {
        return messages;
    }
    unsafe {
        if let Ok(q) = dev.cast::<ID3D12InfoQueue>() {
            for i in 0..q.GetNumStoredMessages() {
                let mut len = 0usize;
                let _ = q.GetMessage(i, None, &mut len);
                let mut buf = vec![0u64; len.div_ceil(8)];
                let m = buf.as_mut_ptr() as *mut D3D12_MESSAGE;
                if q.GetMessage(i, Some(m), &mut len).is_ok() && (*m).Severity.0 <= D3D12_MESSAGE_SEVERITY_WARNING.0 {
                    messages.push(format!("id {}: {}", (*m).ID.0, std::ffi::CStr::from_ptr((*m).pDescription as *const std::ffi::c_char).to_string_lossy()));
                }
            }
        }
    }
    messages
}

#[test]
fn budget_runs_later_commands_empty_per_piece() {
    let Some(g) = gpu() else {
        eprintln!("no D3D12 device: skipped");
        return;
    };
    unsafe {
        let guard = ArgGuard::with_budget(&g.dev, 1000).expect("guard");
        let calls: Vec<(u32, Vec<(u32, u32)>)> = vec![
            (0, vec![(300, 1), (250, 2), (400, 1), (100, 2)]),
            (0, vec![(1, 1)]),
            (1, (0..70).map(|_| (5, 2)).collect()),
            (1, vec![(400, 1)]),
            (1, vec![(300, 1)]),
        ];
        let want: Vec<Vec<u32>> = vec![vec![300, 250, 0, 100], vec![0], vec![5; 70], vec![0], vec![300]];
        let total: usize = calls.iter().map(|(_, c)| c.len()).sum();
        let up = buffer(&g.dev, 16 * total as u64, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE);
        let mut p = std::ptr::null_mut();
        up.Map(0, None, Some(&mut p)).unwrap();
        let mut k = 0;
        for (_, c) in &calls {
            for (n, i) in c {
                std::ptr::copy_nonoverlapping([*n, *i, 0, 0].as_ptr(), (p as *mut u32).add(4 * k), 4);
                k += 1;
            }
        }
        let src = buffer(&g.dev, 16 * total as u64, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_NONE);
        let back = buffer(&g.dev, 16 * total as u64, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE);
        let alloc: ID3D12CommandAllocator = g.dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let l: ID3D12GraphicsCommandList = g.dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
        l.ResourceBarrier(&[transition(&src, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
        l.CopyBufferRegion(&src, 0, &up, 0, 16 * total as u64);
        l.ResourceBarrier(&[transition(&src, D3D12_RESOURCE_STATE_COPY_DEST, INDIRECT_DRAW_READ)]);
        let mut first = 0u64;
        let mut piece = None;
        for (pc, c) in &calls {
            if piece != Some(*pc) {
                guard.forget_piece(l.as_raw() as usize);
                piece = Some(*pc);
            }
            let s = IndirectSource { resource: src.clone(), offset: 16 * first, transition: true, va: 0, from: "test" };
            let (checked, gback) = guard.record(&l, &s, IndirectKind::Draw, 16, c.len() as u32).expect("guard record");
            l.CopyBufferRegion(&back, 16 * first, &checked.resource, checked.offset, 16 * c.len() as u64);
            l.ResourceBarrier(&[gback]);
            first += c.len() as u64;
        }
        l.ResourceBarrier(&[transition(&src, INDIRECT_DRAW_READ, D3D12_RESOURCE_STATE_COMMON)]);
        g.run(&l);
        let mut r = std::ptr::null_mut();
        back.Map(0, None, Some(&mut r)).unwrap();
        let got: Vec<u32> = (0..total).map(|k| *(r as *const u32).add(4 * k)).collect();
        let instances: Vec<u32> = (0..total).map(|k| *(r as *const u32).add(4 * k + 1)).collect();
        let want_flat: Vec<u32> = want.concat();
        eprintln!("first counts after the guard: {got:?}");
        assert_eq!(got, want_flat, "first counts");
        let want_instances: Vec<u32> = calls.iter().flat_map(|(_, c)| c.iter().map(|x| x.1)).collect();
        assert_eq!(instances, want_instances, "the other words are copied unchanged");
        let t = guard.totals();
        eprintln!("totals: {t:?}");
        assert!(t[TALLY_REFUSED_BUDGET] <= 3 && t[TALLY_REFUSED_BOUND] == 0, "totals {t:?}");
        let messages = debug_messages(&g.dev, g.debug);
        for m in &messages {
            eprintln!("debug layer: {m}");
        }
        assert!(messages.is_empty(), "{} debug layer messages", messages.len());
    }
}

#[test]
fn guard_reads_an_upload_heap_source() {
    let Some(g) = gpu() else {
        eprintln!("no D3D12 device: skipped");
        return;
    };
    unsafe {
        let guard = ArgGuard::new(&g.dev).expect("guard");
        let up = buffer(&g.dev, 256, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE);
        let mut p = std::ptr::null_mut();
        up.Map(0, None, Some(&mut p)).unwrap();
        let words: [u32; 10] = [6, 2, 0, 5, 3, 64, 1 << 21, 0, 0, 0];
        std::ptr::copy_nonoverlapping(words.as_ptr(), p as *mut u32, words.len());
        let back = buffer(&g.dev, 256, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE);
        let alloc: ID3D12CommandAllocator = g.dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let l: ID3D12GraphicsCommandList = g.dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
        let s = IndirectSource { resource: up.clone(), offset: 0, transition: false, va: 0, from: "test ring" };
        let (checked, gback) = guard.record(&l, &s, IndirectKind::DrawIndexed, 20, 2).expect("guard record");
        l.CopyBufferRegion(&back, 0, &checked.resource, checked.offset, 40);
        l.ResourceBarrier(&[gback]);
        g.run(&l);
        let mut r = std::ptr::null_mut();
        back.Map(0, None, Some(&mut r)).unwrap();
        let got = std::slice::from_raw_parts(r as *const u32, 10).to_vec();
        eprintln!("checked copy: {got:?}");
        assert_eq!(got, vec![6, 2, 0, 5, 3, 0, 1 << 21, 0, 0, 0]);
        let messages = debug_messages(&g.dev, g.debug);
        for m in &messages {
            eprintln!("debug layer: {m}");
        }
        assert!(messages.is_empty(), "{} debug layer messages", messages.len());
    }
}
