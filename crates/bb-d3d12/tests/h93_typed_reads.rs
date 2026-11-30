
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

const N: u32 = 256;
const BYTES: u32 = N * 16;

const HELPERS: &str = "uint bb_bfe(uint x, uint o, uint w) { return w == 0u ? 0u : (w >= 32u ? x >> o : (x >> o) & ((1u << w) - 1u)); }\nuint bb_bits(ByteAddressBuffer b, uint a, uint n) { uint w = b.Load(a & ~3u) >> ((a & 3u) * 8u); if (n < 32u && (a & 3u) * 8u + n > 32u) w |= b.Load((a & ~3u) + 4u) << (32u - (a & 3u) * 8u); return n == 32u ? w : (w & ((1u << n) - 1u)); }\n";

fn source() -> Vec<u8> {
    let special: [u32; 24] = [
        0, 0x8000_0000, 0x0000_0001, 0x807F_FFFF, 0x7F80_0000, 0xFF80_0000, 0x7F80_0001, 0x7FC0_0000, 0xFFFF_FFFF, 0x3F80_0000, 0xBF80_0000, 0x0080_0000,
        0x8000_0001, 0xFC00_7C00, 0x7E00_7C01, 0xC000_3C00,
        0x8180_8180, 0x7FFF_7FFF, 0x8080_8080, 0x8181_8181,
        0x8001_8000, 0x7FFF_FFFF, 0xC000_03FF, 0x3FFF_FC00,
    ];
    let mut v = Vec::with_capacity(BYTES as usize);
    let mut x: u32 = 0x1234_5678;
    for k in 0..BYTES / 4 {
        let w = if k < 256 {
            special[(k as usize * 7 + k as usize / 24) % special.len()]
        } else {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        v.extend_from_slice(&w.to_le_bytes());
    }
    v
}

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

fn formats(dev: &ID3D12Device) -> Vec<(u32, u32, &'static str, bool)> {
    let mut out = Vec::new();
    for f in 0..=132u32 {
        let Some((comps, _)) = bb_shader::translate::vertex_format(f) else { continue };
        let mut s = D3D12_FEATURE_DATA_FORMAT_SUPPORT { Format: DXGI_FORMAT(f as i32), ..Default::default() };
        let ok = unsafe { dev.CheckFeatureSupport(D3D12_FEATURE_FORMAT_SUPPORT, &mut s as *mut _ as *mut _, std::mem::size_of_val(&s) as u32) }.is_ok();
        if !ok || s.Support1.0 & D3D12_FORMAT_SUPPORT1_BUFFER.0 == 0 {
            println!("format {f}: the PC has no typed buffer view of it (not compared)");
            continue;
        }
        let bytes = comps.iter().map(|c| c.1).sum::<u32>() / 8;
        let ty = if comps.iter().any(|c| matches!(c.2, 'f' | 'h' | 'u' | 's')) { "float4" } else if comps.iter().any(|c| c.2 == 'S') { "int4" } else { "uint4" };
        out.push((f, bytes, ty, comps.iter().any(|c| matches!(c.2, 'u' | 's'))));
    }
    out
}

#[test]
fn typed_reads_match_the_pc_typed_views() {
    unsafe {
        let mut dev: Option<ID3D12Device> = None;
        if D3D12CreateDevice(None, windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0, &mut dev).is_err() {
            println!("skipped: no device");
            return;
        }
        let dev = dev.unwrap();
        bb_d3d12::dxc::WAIT_FULLY.with(|w| w.set(true));
        let fs = formats(&dev);
        let nf = fs.len() as u32;
        let heap: ID3D12DescriptorHeap = dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: 2 + nf, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, NodeMask: 0 }).unwrap();
        let inc = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let at = |k: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: heap.GetCPUDescriptorHandleForHeapStart().ptr + k * inc };
        let src_bytes = source();
        let up = buffer(&dev, BYTES as u64, D3D12_RESOURCE_FLAG_NONE, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ);
        let mut p = std::ptr::null_mut();
        up.Map(0, None, Some(&mut p)).unwrap();
        std::ptr::copy_nonoverlapping(src_bytes.as_ptr(), p as *mut u8, BYTES as usize);
        up.Unmap(0, None);
        let src = buffer(&dev, BYTES as u64, D3D12_RESOURCE_FLAG_NONE, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COPY_DEST);
        let out_bytes = (nf * N * 2 * 16) as u64;
        let out = buffer(&dev, out_bytes, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COMMON);
        let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC { Format: DXGI_FORMAT_R32_TYPELESS, ViewDimension: D3D12_UAV_DIMENSION_BUFFER, Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Buffer: D3D12_BUFFER_UAV { FirstElement: 0, NumElements: (out_bytes / 4) as u32, StructureByteStride: 0, CounterOffsetInBytes: 0, Flags: D3D12_BUFFER_UAV_FLAG_RAW } } };
        dev.CreateUnorderedAccessView(&out, None, Some(&uav), at(0));
        let srv = |format: DXGI_FORMAT, first: u64, n: u32, flags: D3D12_BUFFER_SRV_FLAGS| D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Buffer: D3D12_BUFFER_SRV { FirstElement: first, NumElements: n, StructureByteStride: 0, Flags: flags } },
        };
        dev.CreateShaderResourceView(&src, Some(&srv(DXGI_FORMAT_R32_TYPELESS, 0, BYTES / 4, D3D12_BUFFER_SRV_FLAG_RAW)), at(1));
        let mut cases = String::new();
        for (j, (f, bytes, ty, _)) in fs.iter().enumerate() {
            dev.CreateShaderResourceView(&src, Some(&srv(DXGI_FORMAT(*f as i32), 0, BYTES / bytes, D3D12_BUFFER_SRV_FLAG_NONE)), at(2 + j));
            cases.push_str(&format!("    case {j}u: {{ Buffer<{ty}> t = ResourceDescriptorHeap[{}]; uint w = {bytes}u | {f}u << 16; o.Store4(k, asuint(t[i])); o.Store4(k + 16u, bb_typed(r, i * (w & 0xFFFFu), w >> 16)); return; }}\n", 2 + j));
        }
        let hlsl = format!("{HELPERS}{}[numthreads(64, 1, 1)]\nvoid main(uint3 id : SV_DispatchThreadID) {{ RWByteAddressBuffer o = ResourceDescriptorHeap[0]; ByteAddressBuffer r = ResourceDescriptorHeap[1]; uint i = id.x, j = id.y, k = (j * {N}u + i) * 32u;\n  switch (j) {{\n{cases}    default: return;\n  }}\n}}\n", bb_shader::translate::typed_hlsl());
        let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 { Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 { NumParameters: 0, pParameters: std::ptr::null(), NumStaticSamplers: 0, pStaticSamplers: std::ptr::null(), Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED } },
        };
        let mut blob = None;
        D3D12SerializeVersionedRootSignature(&desc, &mut blob, None).unwrap();
        let blob = blob.unwrap();
        let root: ID3D12RootSignature = dev.CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())).unwrap();
        let dxil = bb_d3d12::dxc::compile(&hlsl, "cs_6_6").unwrap_or_else(|e| panic!("the shader did not compile: {e}\n{hlsl}"));
        let pd = D3D12_COMPUTE_PIPELINE_STATE_DESC { pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())), CS: D3D12_SHADER_BYTECODE { pShaderBytecode: dxil.as_ptr() as *const _, BytecodeLength: dxil.len() }, ..Default::default() };
        let pso: ID3D12PipelineState = dev.CreateComputePipelineState(&pd).expect("pipeline");
        drop(std::mem::ManuallyDrop::into_inner(pd.pRootSignature));
        let back = buffer(&dev, out_bytes, D3D12_RESOURCE_FLAG_NONE, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
        let queue: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).unwrap();
        let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList = dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
        list.CopyResource(&src, &up);
        list.ResourceBarrier(&[transition(&src, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE), transition(&out, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
        list.SetDescriptorHeaps(&[Some(heap.clone())]);
        list.SetComputeRootSignature(&root);
        list.SetPipelineState(&pso);
        list.Dispatch(N / 64, nf, 1);
        list.ResourceBarrier(&[transition(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
        list.CopyResource(&back, &out);
        list.Close().unwrap();
        queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
        let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        queue.Signal(&fence, 1).unwrap();
        fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).unwrap();
        assert!(dev.GetDeviceRemovedReason().is_ok(), "device removed: {:?}", dev.GetDeviceRemovedReason());
        let mut p = std::ptr::null_mut();
        back.Map(0, None, Some(&mut p)).unwrap();
        let v = std::slice::from_raw_parts(p as *const u32, (out_bytes / 4) as usize).to_vec();
        back.Unmap(0, None);
        let mut bad = Vec::new();
        let mut ulp_formats = Vec::new();
        for (j, (f, _, ty, norm)) in fs.iter().enumerate() {
            let (mut same, mut nan, mut ulp, mut diff) = (0, 0, 0, 0);
            for i in 0..N as usize {
                let k = (j * N as usize + i) * 8;
                for c in 0..4 {
                    let (pc, ours) = (v[k + c], v[k + 4 + c]);
                    if pc == ours {
                        same += 1;
                    } else if *ty == "float4" && f32::from_bits(pc).is_nan() && f32::from_bits(ours).is_nan() {
                        nan += 1;
                    } else if *norm && (pc ^ ours) >> 31 == 0 && (pc as i64 - ours as i64).abs() == 1 {
                        if ulp < 2 {
                            println!("  format {f} element {i} component {c}: one ulp apart: the PC's typed view {pc:#010x} ({}), bb_typed {ours:#010x} ({})", f32::from_bits(pc), f32::from_bits(ours));
                        }
                        ulp += 1;
                    } else {
                        if diff < 3 {
                            println!("  format {f} element {i} component {c}: the PC's typed view {pc:#010x} ({}), bb_typed {ours:#010x} ({})", f32::from_bits(pc), f32::from_bits(ours));
                        }
                        diff += 1;
                    }
                }
            }
            println!("RESULT format {f} ({ty}): {same} components equal, {nan} both NaN with other bits, {ulp} one ulp apart (normalized), {diff} differ");
            if diff > 0 {
                bad.push(*f);
            }
            if ulp > 0 {
                ulp_formats.push(*f);
            }
        }
        println!("RESULT {} formats compared; one ulp apart in normalized formats {ulp_formats:?}; differing: {bad:?}", fs.len());
        assert!(bad.is_empty(), "bb_typed differs from the PC's typed views for formats {bad:?}");
    }
}
