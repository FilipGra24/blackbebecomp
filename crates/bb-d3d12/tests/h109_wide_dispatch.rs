
use bb_d3d12::argguard::ArgGuard;
use bb_d3d12::draw::{INDIRECT_DISPATCH_READ, IndirectPlan, IndirectSource, check_indirect_args, wide_args, wide_dispatch_signature, wide_shape};
use bb_d3d12::signature::IndirectKind;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

#[test]
fn wide_shapes_cover_every_group_once() {
    let mut xs: Vec<u32> = vec![65_535, 65_536, 65_537, 77_456, 77_500, 77_568, 98_304, 115_200, 131_070, 131_071, 131_072, 196_605, 196_606, 1 << 20, (1 << 24) - 1, 1 << 24];
    xs.extend((0..2000u32).map(|k| 65_536 + k * 7919));
    for &x in &xs {
        for y in [1u32, 2, 3, 255, 256] {
            let Some(s) = wide_shape(x, y, 1) else {
                let k = x.div_ceil(x.div_ceil(x.div_ceil(65_535)));
                assert!(k as u64 * y as u64 > 65_535, "{x} x {y} refused");
                continue;
            };
            let [w, rows, _] = s.groups;
            assert!(w <= 65_535 && rows <= 65_535, "{x} x {y}: {s:?}");
            if x <= 65_535 {
                assert_eq!(s, bb_d3d12::draw::WideShape { groups: [x, y, 1], constants: [0, 0] });
                continue;
            }
            assert_eq!(s.constants, [x, w]);
            let k = x.div_ceil(w);
            assert_eq!(rows, k * y, "{x} x {y}");
            assert!(k * w >= x && k * w - x < k, "{x}: W {w} K {k}");
            if x < 400_000 && y == 1 {
                let mut seen = vec![0u8; x as usize];
                let mut empty = 0;
                for q in 0..rows {
                    for p in 0..w {
                        let cx = (q % k) * w + p;
                        assert_eq!(q / k, 0);
                        if cx >= x {
                            empty += 1;
                        } else {
                            seen[cx as usize] += 1;
                        }
                    }
                }
                assert!(seen.iter().all(|&n| n == 1), "{x}");
                assert_eq!(empty, k * w - x);
            }
        }
    }
    for x in [77_456u32, 77_568, 98_000, 115_200] {
        let mut w = [x, 1, 1];
        assert_eq!(check_indirect_args(IndirectKind::Dispatch, &mut w), None, "{x}");
        assert_eq!(w[0], x);
    }
    let mut w = [70_000, 40_000, 1];
    assert!(check_indirect_args(IndirectKind::Dispatch, &mut w).is_some());
    assert_eq!(w[0], 0);
    assert_eq!(wide_args([115_200, 1, 1]), [115_200, 57_600, 57_600, 2, 1]);
    assert_eq!(wide_args([1000, 2, 3]), [0, 0, 1000, 2, 3]);
    assert_eq!(wide_args([70_000, 40_000, 1]), [0, 0, 0, 40_000, 1]);
}

fn shader() -> String {
    format!(
        "{}cbuffer T : register(b2) {{ uint tx; uint ty; uint tz; uint base; }};\nRWByteAddressBuffer o : register(u0);\n[numthreads(64, 1, 1)]\nvoid main(uint3 bb_gid_pc : SV_GroupID, uint3 bb_tid : SV_GroupThreadID) {{\n{}    GroupMemoryBarrierWithGroupSync();\n    if (bb_gid.x >= tx || bb_gid.y >= ty || bb_gid.z >= tz) {{ o.InterlockedAdd(0, 1); return; }}\n    o.InterlockedAdd(4u * (base + (bb_gid.z * ty + bb_gid.y) * tx + bb_gid.x), 1);\n}}\n",
        bb_shader::translate::WIDE_HLSL,
        bb_shader::translate::WIDE_ENTRY
    )
}

#[derive(Clone, Copy, Debug)]
enum How {
    Direct,
    GpuGuard,
    CpuWide,
}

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
fn wide_dispatches_write_every_console_group_once() {
    let cases: Vec<(How, [u32; 3], bool)> = vec![
        (How::Direct, [115_200, 1, 1], true),
        (How::Direct, [77_500, 1, 1], true),
        (How::Direct, [70_001, 3, 2], true),
        (How::Direct, [1_000, 2, 1], true),
        (How::GpuGuard, [115_200, 1, 1], true),
        (How::GpuGuard, [77_500, 1, 1], true),
        (How::GpuGuard, [77_456, 2, 1], true),
        (How::GpuGuard, [999, 1, 1], true),
        (How::GpuGuard, [70_000, 40_000, 1], false),
        (How::CpuWide, [115_200, 1, 1], true),
        (How::CpuWide, [77_568, 1, 1], true),
        (How::CpuWide, [65_537, 1, 3], true),
    ];
    unsafe {
        let mut dbg: Option<ID3D12Debug> = None;
        let debug = D3D12GetDebugInterface(&mut dbg).is_ok() && dbg.is_some();
        if let Some(d) = &dbg {
            d.EnableDebugLayer();
        }
        let mut dev: Option<ID3D12Device> = None;
        if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev).is_err() {
            eprintln!("no D3D12 device: skipped");
            return;
        }
        let dev = dev.unwrap();
        eprintln!("debug layer: {}", if debug { "on" } else { "not on this PC" });
        let guard = ArgGuard::new(&dev).expect("guard");
        let params = [
            D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_CBV, Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 99 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
            D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS, Anonymous: D3D12_ROOT_PARAMETER_0 { Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 1, RegisterSpace: 99, Num32BitValues: 2 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
            D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS, Anonymous: D3D12_ROOT_PARAMETER_0 { Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 2, RegisterSpace: 0, Num32BitValues: 4 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
            D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV, Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 0 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
        ];
        let rs = D3D12_ROOT_SIGNATURE_DESC { NumParameters: params.len() as u32, pParameters: params.as_ptr(), ..Default::default() };
        let mut blob = None;
        D3D12SerializeRootSignature(&rs, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None).unwrap();
        let blob = blob.unwrap();
        let root: ID3D12RootSignature = dev.CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())).unwrap();
        let layer_root = bb_d3d12::draw::make_compute_root(&dev).expect("layer compute root");
        wide_dispatch_signature(&dev, &layer_root, bb_d3d12::draw::WIDE_ROOT_PARAMETER).expect("wide signature on the layer's root");
        bb_d3d12::dxc::WAIT_FULLY.with(|w| w.set(true));
        let cs = bb_d3d12::dxc::compile(&shader(), "cs_6_6").expect("compile");
        let pdesc = D3D12_COMPUTE_PIPELINE_STATE_DESC { pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())), CS: D3D12_SHADER_BYTECODE { pShaderBytecode: cs.as_ptr() as *const _, BytecodeLength: cs.len() }, ..Default::default() };
        let pso: ID3D12PipelineState = dev.CreateComputePipelineState(&pdesc).expect("pipeline");
        drop(std::mem::ManuallyDrop::into_inner(pdesc.pRootSignature));
        let wsig = wide_dispatch_signature(&dev, &root, 1).expect("wide signature");

        let mut bases = Vec::new();
        let mut words = 1u64;
        for (_, g, runs) in &cases {
            bases.push(words as u32);
            if *runs {
                words += g[0] as u64 * g[1] as u64 * g[2] as u64;
            }
        }
        let n = cases.len() as u64;
        let up = buffer(&dev, 256 * n, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE);
        let mut p = std::ptr::null_mut();
        up.Map(0, None, Some(&mut p)).unwrap();
        for (k, (_, g, _)) in cases.iter().enumerate() {
            std::ptr::copy_nonoverlapping(g.as_ptr(), (p as *mut u8).add(256 * k) as *mut u32, 3);
            let wa = wide_args(*g);
            std::ptr::copy_nonoverlapping(wa.as_ptr(), (p as *mut u8).add(256 * k + 128) as *mut u32, 5);
        }
        let mut failed = Vec::new();
        for (qname, t) in [("compute", D3D12_COMMAND_LIST_TYPE_COMPUTE), ("direct", D3D12_COMMAND_LIST_TYPE_DIRECT)] {
            let queue: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: t, ..Default::default() }).unwrap();
            let src = buffer(&dev, 256 * n, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_NONE);
            let out = buffer(&dev, 4 * words, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
            let back = buffer(&dev, 4 * words, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE);
            let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(t).unwrap();
            let l: ID3D12GraphicsCommandList = dev.CreateCommandList(0, t, &alloc, None).unwrap();
            l.ResourceBarrier(&[transition(&src, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
            l.CopyBufferRegion(&src, 0, &up, 0, 256 * n);
            l.ResourceBarrier(&[transition(&src, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON), transition(&out, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
            for (k, (how, g, runs)) in cases.iter().enumerate() {
                let tc = if *runs { [g[0], g[1], g[2], bases[k]] } else { [0, 0, 0, 0] };
                let set = |l: &ID3D12GraphicsCommandList| {
                    l.SetComputeRootSignature(&root);
                    l.SetPipelineState(&pso);
                    l.SetComputeRoot32BitConstants(2, 4, tc.as_ptr() as *const _, 0);
                    l.SetComputeRootUnorderedAccessView(3, out.GetGPUVirtualAddress());
                };
                match how {
                    How::Direct => {
                        set(&l);
                        let s = wide_shape(g[0], g[1], g[2]).expect("shape");
                        l.SetComputeRoot32BitConstants(1, 2, s.constants.as_ptr() as *const _, 0);
                        l.Dispatch(s.groups[0], s.groups[1], s.groups[2]);
                    }
                    How::GpuGuard => {
                        l.ResourceBarrier(&[transition(&src, D3D12_RESOURCE_STATE_COMMON, INDIRECT_DISPATCH_READ)]);
                        let s = IndirectSource { resource: src.clone(), offset: 256 * k as u64, transition: true, va: 0, from: "test" };
                        guard.forget_piece(l.as_raw() as usize);
                        let (checked, gback) = guard.record(&l, &s, IndirectKind::Dispatch, 12, 1).expect("guard record");
                        set(&l);
                        let plan = IndirectPlan { signature: wsig.clone(), max: 1, args: checked, count: None };
                        plan.call(&l);
                        l.ResourceBarrier(&[transition(&src, INDIRECT_DISPATCH_READ, D3D12_RESOURCE_STATE_COMMON), gback]);
                    }
                    How::CpuWide => {
                        set(&l);
                        let plan = IndirectPlan { signature: wsig.clone(), max: 1, args: IndirectSource { resource: up.clone(), offset: 256 * k as u64 + 128, transition: false, va: 0, from: "test" }, count: None };
                        plan.call(&l);
                    }
                }
            }
            l.ResourceBarrier(&[transition(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            l.CopyBufferRegion(&back, 0, &out, 0, 4 * words);
            l.ResourceBarrier(&[transition(&out, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
            l.Close().expect("close");
            let started = std::time::Instant::now();
            queue.ExecuteCommandLists(&[Some(l.cast::<ID3D12CommandList>().unwrap())]);
            let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            queue.Signal(&fence, 1).unwrap();
            fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).unwrap();
            dev.GetDeviceRemovedReason().expect("device removed");
            eprintln!("{qname} queue: {} wide dispatches in {:.2} ms", cases.len(), started.elapsed().as_secs_f64() * 1000.0);
            let mut r = std::ptr::null_mut();
            back.Map(0, None, Some(&mut r)).unwrap();
            let got = std::slice::from_raw_parts(r as *const u32, words as usize);
            if got[0] != 0 {
                failed.push(format!("{qname}: {} threads in groups outside their console dispatch", got[0]));
            }
            for (k, (how, g, runs)) in cases.iter().enumerate() {
                let count = if *runs { (g[0] as u64 * g[1] as u64 * g[2] as u64) as usize } else { 0 };
                let part = &got[bases[k] as usize..bases[k] as usize + count];
                let want = 64;
                let wrong = part.iter().filter(|&&v| v != want).count();
                let first_bad = part.iter().position(|&v| v != want);
                eprintln!("{qname} {how:?} {g:?}: {} groups, {wrong} wrong (want {want} threads each){}", count, first_bad.map(|i| format!(", first at {i}: {}", part[i])).unwrap_or_default());
                if wrong != 0 {
                    failed.push(format!("{qname} {how:?} {g:?}"));
                }
            }
            back.Unmap(0, None);
        }
        let messages = debug_messages(&dev, debug);
        for m in &messages {
            eprintln!("debug layer: {m}");
        }
        assert!(failed.is_empty(), "wrong: {failed:?}");
        assert!(messages.is_empty(), "{} debug layer messages", messages.len());
    }
}

#[test]
fn render_target_formats_the_pc_refuses() {
    unsafe {
        let mut dev: Option<ID3D12Device> = None;
        if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev).is_err() {
            eprintln!("no D3D12 device: skipped");
            return;
        }
        let dev = dev.unwrap();
        let mut o12 = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        let relaxed = dev.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS12, &mut o12 as *mut _ as *mut _, std::mem::size_of_val(&o12) as u32).is_ok() && o12.RelaxedFormatCastingSupported.as_bool();
        eprintln!("relaxed format casting: {relaxed}");
        let dev10: Option<ID3D12Device10> = dev.cast().ok();
        for (f, cast) in [(86u32, 57u32), (115, 57), (85, 57), (67, 42), (87, 42), (24, 42), (26, 42)] {
            let mut data = D3D12_FEATURE_DATA_FORMAT_SUPPORT { Format: DXGI_FORMAT(f as i32), ..Default::default() };
            let _ = dev.CheckFeatureSupport(D3D12_FEATURE_FORMAT_SUPPORT, &mut data as *mut _ as *mut _, std::mem::size_of_val(&data) as u32);
            let rt = data.Support1.0 & D3D12_FORMAT_SUPPORT1_RENDER_TARGET.0 != 0;
            let blend = data.Support1.0 & D3D12_FORMAT_SUPPORT1_BLENDABLE.0 != 0;
            let made = dev10.as_ref().map(|d10| {
                let desc = D3D12_RESOURCE_DESC1 { Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D, Width: 64, Height: 64, DepthOrArraySize: 1, MipLevels: 1, Format: DXGI_FORMAT(f as i32), SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN, Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, ..Default::default() };
                let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
                let mut r: Option<ID3D12Resource> = None;
                d10.CreateCommittedResource3(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_BARRIER_LAYOUT_COMMON, None, None::<&ID3D12ProtectedResourceSession>, Some(&[DXGI_FORMAT(cast as i32)]), &mut r).map(|_| r.is_some())
            });
            eprintln!("format {f}: render target {rt}, blendable {blend}; made with ALLOW_RENDER_TARGET and castable {cast}: {made:?}");
        }
        dev.GetDeviceRemovedReason().expect("device removed");
    }
}
