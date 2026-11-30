
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

const N: u32 = 1024;

fn value(i: u32) -> u32 {
    match i % 8 {
        0 => i & 0xFF,
        1 => 0xFF,
        2 => 0x100,
        3 => 0x100 + (i & 0xFF),
        4 => i.wrapping_mul(0x9E37_79B9),
        5 => 0xFFFF_FFFF,
        6 => 0x7FFF_FFFF,
        _ => i >> 3,
    }
}

const VALUE_HLSL: &str = "uint value(uint i) { switch (i % 8u) { case 0u: return i & 0xFFu; case 1u: return 0xFFu; case 2u: return 0x100u; case 3u: return 0x100u + (i & 0xFFu); case 4u: return i * 0x9E3779B9u; case 5u: return 0xFFFFFFFFu; case 6u: return 0x7FFFFFFFu; default: return i >> 3; } }\n";

unsafe fn buffer(dev: &ID3D12Device, width: u64, flags: D3D12_RESOURCE_FLAGS, heap: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    let h = D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: width, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, Flags: flags, ..Default::default() };
    let mut r: Option<ID3D12Resource> = None;
    unsafe { dev.CreateCommittedResource(&h, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut r) }.expect("buffer");
    r.unwrap()
}

fn transition(r: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Anonymous: D3D12_RESOURCE_BARRIER_0 { Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER { pResource: unsafe { std::mem::transmute_copy(r) }, Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, StateBefore: before, StateAfter: after }) },
        ..Default::default()
    }
}

unsafe fn run(dev: &ID3D12Device, hlsl: &str) -> Vec<u8> {
    unsafe {
        let queue: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).unwrap();
        let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 { Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 { NumParameters: 0, pParameters: std::ptr::null(), NumStaticSamplers: 0, pStaticSamplers: std::ptr::null(), Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED } },
        };
        let mut blob = None;
        D3D12SerializeVersionedRootSignature(&desc, &mut blob, None).unwrap();
        let blob = blob.unwrap();
        let root: ID3D12RootSignature = dev.CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())).unwrap();
        let heap: ID3D12DescriptorHeap = dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: 2, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, NodeMask: 0 }).unwrap();
        let inc = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let at = |k: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: heap.GetCPUDescriptorHandleForHeapStart().ptr + k * inc };
        let up = buffer(dev, N as u64, D3D12_RESOURCE_FLAG_NONE, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ);
        let mut p = std::ptr::null_mut();
        up.Map(0, None, Some(&mut p)).unwrap();
        std::slice::from_raw_parts_mut(p as *mut u8, N as usize).fill(0xA5);
        up.Unmap(0, None);
        let buf = buffer(dev, N as u64, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COPY_DEST);
        let typed = D3D12_UNORDERED_ACCESS_VIEW_DESC { Format: DXGI_FORMAT_R8_UINT, ViewDimension: D3D12_UAV_DIMENSION_BUFFER, Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Buffer: D3D12_BUFFER_UAV { FirstElement: 0, NumElements: N, StructureByteStride: 0, CounterOffsetInBytes: 0, Flags: D3D12_BUFFER_UAV_FLAG_NONE } } };
        dev.CreateUnorderedAccessView(&buf, None, Some(&typed), at(0));
        let raw = D3D12_UNORDERED_ACCESS_VIEW_DESC { Format: DXGI_FORMAT_R32_TYPELESS, ViewDimension: D3D12_UAV_DIMENSION_BUFFER, Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Buffer: D3D12_BUFFER_UAV { FirstElement: 0, NumElements: N / 4, StructureByteStride: 0, CounterOffsetInBytes: 0, Flags: D3D12_BUFFER_UAV_FLAG_RAW } } };
        dev.CreateUnorderedAccessView(&buf, None, Some(&raw), at(1));
        let dxil = bb_d3d12::dxc::compile(hlsl, "cs_6_6").unwrap_or_else(|e| panic!("the shader did not compile: {e}\n{hlsl}"));
        let pd = D3D12_COMPUTE_PIPELINE_STATE_DESC { pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())), CS: D3D12_SHADER_BYTECODE { pShaderBytecode: dxil.as_ptr() as *const _, BytecodeLength: dxil.len() }, ..Default::default() };
        let pso: ID3D12PipelineState = dev.CreateComputePipelineState(&pd).expect("pipeline");
        drop(std::mem::ManuallyDrop::into_inner(pd.pRootSignature));
        let back = buffer(dev, N as u64, D3D12_RESOURCE_FLAG_NONE, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
        let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList = dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
        list.CopyResource(&buf, &up);
        list.ResourceBarrier(&[transition(&buf, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
        list.SetDescriptorHeaps(&[Some(heap.clone())]);
        list.SetComputeRootSignature(&root);
        list.SetPipelineState(&pso);
        list.Dispatch(N / 64, 1, 1);
        list.ResourceBarrier(&[transition(&buf, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
        list.CopyResource(&back, &buf);
        list.Close().unwrap();
        queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
        let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        queue.Signal(&fence, 1).unwrap();
        fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).unwrap();
        assert!(dev.GetDeviceRemovedReason().is_ok(), "device removed: {:?}", dev.GetDeviceRemovedReason());
        let mut p = std::ptr::null_mut();
        back.Map(0, None, Some(&mut p)).unwrap();
        let v = std::slice::from_raw_parts(p as *const u8, N as usize).to_vec();
        back.Unmap(0, None);
        v
    }
}

#[test]
fn r8_uint_stores_match_the_pc_typed_view() {
    unsafe {
        let mut dev: Option<ID3D12Device> = None;
        if D3D12CreateDevice(None, windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0, &mut dev).is_err() {
            println!("skipped: no device");
            return;
        }
        let dev = dev.unwrap();
        bb_d3d12::dxc::WAIT_FULLY.with(|w| w.set(true));
        let pc = run(&dev, &format!("{VALUE_HLSL}[numthreads(64, 1, 1)]\nvoid main(uint i : SV_DispatchThreadID) {{ RWBuffer<uint> t = ResourceDescriptorHeap[0]; t[i] = value(i); }}\n"));
        let stubs = "uint bb_bits(RWByteAddressBuffer b, uint a, uint n) { return b.Load(a & ~3u); }\nuint bb_bfe(uint x, uint o, uint n) { return (x >> o) & ((1u << n) - 1u); }\n";
        let ours = run(&dev, &format!("{VALUE_HLSL}{stubs}{}[numthreads(64, 1, 1)]\nvoid main(uint i : SV_DispatchThreadID) {{ RWByteAddressBuffer r = ResourceDescriptorHeap[1]; uint v = value(i); bb_typed_store(r, i, 62u, uint4(v, v, v, v), 4u); }}\n", bb_shader::translate::typed_rw_hlsl()));
        let sat: Vec<u8> = (0..N).map(|i| value(i).min(0xFF) as u8).collect();
        let low: Vec<u8> = (0..N).map(|i| value(i) as u8).collect();
        let n_sat = (0..N as usize).filter(|&i| pc[i] == sat[i]).count();
        let n_low = (0..N as usize).filter(|&i| pc[i] == low[i]).count();
        let same = (0..N as usize).filter(|&i| pc[i] == ours[i]).count();
        for i in (0..N as usize).filter(|&i| pc[i] != ours[i]).take(6) {
            println!("  byte {i}: value {:#x}: the PC's typed view wrote {:#04x}, bb_typed_store {:#04x}", value(i as u32), pc[i], ours[i]);
        }
        println!("RESULT the PC's R8_UINT view: {n_sat} of {N} bytes are min(value, 0xFF), {n_low} the low byte; bb_typed_store equals it in {same} of {N}");
        assert_eq!(n_sat, N as usize, "the PC's typed R8_UINT store is not min(value, 0xFF)");
        assert_eq!(same, N as usize, "bb_typed_store differs from the PC's typed R8_UINT store");
    }
}
