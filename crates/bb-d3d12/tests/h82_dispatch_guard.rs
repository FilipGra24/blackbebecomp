
use bb_d3d12::argguard::ArgGuard;
use bb_d3d12::draw::{INDIRECT_DISPATCH_READ, IndirectPlan, IndirectSource, check_indirect_args, wide_dispatch_signature};
use bb_d3d12::signature::IndirectKind;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

const CS: &str = r#"
cbuffer c : register(b0) { uint k; };
RWByteAddressBuffer o : register(u0);
[numthreads(1, 1, 1)]
void main() { o.InterlockedAdd(4 * k, 1); }
"#;

fn cases() -> Vec<(u32, Vec<u32>)> {
    vec![
        (12, vec![16, 1, 1]),
        (16, vec![7, 3, 2]),
        (12, vec![0, 5, 5]),
        (12, vec![64, 64, 4]),
        (12, vec![65_535, 1, 1]),
        (12, vec![65_536, 1, 1]),
        (12, vec![1, 65_536, 1]),
        (12, vec![65_535, 257, 1]),
        (12, vec![300, 300, 300]),
    ]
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
fn guarded_indirect_dispatches_from_a_gpu_buffer() {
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
            D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS, Anonymous: D3D12_ROOT_PARAMETER_0 { Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 1 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
            D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV, Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 0 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
            D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS, Anonymous: D3D12_ROOT_PARAMETER_0 { Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 1, RegisterSpace: 99, Num32BitValues: 2 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
        ];
        let rs = D3D12_ROOT_SIGNATURE_DESC { NumParameters: params.len() as u32, pParameters: params.as_ptr(), ..Default::default() };
        let mut blob = None;
        D3D12SerializeRootSignature(&rs, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None).unwrap();
        let blob = blob.unwrap();
        let root: ID3D12RootSignature = dev.CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())).unwrap();
        bb_d3d12::dxc::WAIT_FULLY.with(|w| w.set(true));
        let cs = bb_d3d12::dxc::compile(CS, "cs_6_6").expect("compile");
        let pdesc = D3D12_COMPUTE_PIPELINE_STATE_DESC { pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())), CS: D3D12_SHADER_BYTECODE { pShaderBytecode: cs.as_ptr() as *const _, BytecodeLength: cs.len() }, ..Default::default() };
        let pso: ID3D12PipelineState = dev.CreateComputePipelineState(&pdesc).expect("pipeline");
        drop(std::mem::ManuallyDrop::into_inner(pdesc.pRootSignature));

        let cases = cases();
        let n = cases.len() as u64;
        let up = buffer(&dev, 256 * n, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE);
        let mut p = std::ptr::null_mut();
        up.Map(0, None, Some(&mut p)).unwrap();
        for (k, (_, w)) in cases.iter().enumerate() {
            std::ptr::copy_nonoverlapping(w.as_ptr(), (p as *mut u8).add(256 * k) as *mut u32, w.len());
        }
        let mut failed = Vec::new();
        for (qname, t) in [("compute", D3D12_COMMAND_LIST_TYPE_COMPUTE), ("direct", D3D12_COMMAND_LIST_TYPE_DIRECT)] {
            let queue: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: t, ..Default::default() }).unwrap();
            let src = buffer(&dev, 256 * n, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_NONE);
            let out = buffer(&dev, 4 * n, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
            let back = buffer(&dev, 4 * n, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE);
            let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(t).unwrap();
            let l: ID3D12GraphicsCommandList = dev.CreateCommandList(0, t, &alloc, None).unwrap();
            l.ResourceBarrier(&[transition(&src, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
            l.CopyBufferRegion(&src, 0, &up, 0, 256 * n);
            l.ResourceBarrier(&[transition(&src, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON), transition(&out, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
            for (k, (stride, _)) in cases.iter().enumerate() {
                l.ResourceBarrier(&[transition(&src, D3D12_RESOURCE_STATE_COMMON, INDIRECT_DISPATCH_READ)]);
                let s = IndirectSource { resource: src.clone(), offset: 256 * k as u64, transition: true, va: 0, from: "test" };
                guard.forget_piece(l.as_raw() as usize);
                let (checked, gback) = guard.record(&l, &s, IndirectKind::Dispatch, *stride, 1).expect("guard record");
                l.SetComputeRootSignature(&root);
                l.SetPipelineState(&pso);
                l.SetComputeRoot32BitConstant(0, k as u32, 0);
                l.SetComputeRootUnorderedAccessView(1, out.GetGPUVirtualAddress());
                let plan = IndirectPlan { signature: wide_dispatch_signature(&dev, &root, 2).expect("signature"), max: 1, args: checked, count: None };
                plan.call(&l);
                l.ResourceBarrier(&[transition(&src, INDIRECT_DISPATCH_READ, D3D12_RESOURCE_STATE_COMMON), gback]);
            }
            l.ResourceBarrier(&[transition(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            l.CopyBufferRegion(&back, 0, &out, 0, 4 * n);
            l.ResourceBarrier(&[transition(&out, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
            l.Close().expect("close");
            let started = std::time::Instant::now();
            queue.ExecuteCommandLists(&[Some(l.cast::<ID3D12CommandList>().unwrap())]);
            let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            queue.Signal(&fence, 1).unwrap();
            fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).unwrap();
            dev.GetDeviceRemovedReason().expect("device removed");
            eprintln!("{qname} queue: {} guarded indirect dispatches in {:.2} ms", cases.len(), started.elapsed().as_secs_f64() * 1000.0);
            let mut r = std::ptr::null_mut();
            back.Map(0, None, Some(&mut r)).unwrap();
            let got = std::slice::from_raw_parts(r as *const u32, cases.len());
            for (k, (stride, w)) in cases.iter().enumerate() {
                let mut c = w.clone();
                let refused = check_indirect_args(IndirectKind::Dispatch, &mut c);
                let over_budget = bb_d3d12::argguard::cost_of(IndirectKind::Dispatch, w) > bb_d3d12::argguard::budget() as u64;
                let refused = refused.or_else(|| over_budget.then(|| "over the piece's work budget".to_string()));
                let want = if refused.is_some() { 0 } else { w[0] as u64 * w[1] as u64 * w[2] as u64 };
                let ok = got[k] as u64 == want;
                eprintln!("{qname} stride {stride} {w:?}: {} groups ran, want {want} ({}): {}", got[k], refused.as_deref().unwrap_or("kept"), if ok { "ok" } else { "WRONG" });
                if !ok {
                    failed.push(format!("{qname} {w:?}"));
                }
            }
            back.Unmap(0, None);
        }
        let messages = debug_messages(&dev, debug);
        for m in &messages {
            eprintln!("debug layer: {m}");
        }
        assert!(failed.is_empty(), "wrong group counts: {failed:?}");
        assert!(messages.is_empty(), "{} debug layer messages", messages.len());
    }
}
