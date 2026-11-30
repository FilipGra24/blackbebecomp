
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

const FORMATS: u32 = 140;
const ADDRS: u32 = 256;
const BYTES: u32 = 8192;

const HELPERS: &str = "uint bb_bfe(uint x, uint o, uint w) { return w == 0u ? 0u : (w >= 32u ? x >> o : (x >> o) & ((1u << w) - 1u)); }\nuint bb_bits(ByteAddressBuffer b, uint a, uint n) { uint w = b.Load(a & ~3u) >> ((a & 3u) * 8u); if (n < 32u && (a & 3u) * 8u + n > 32u) w |= b.Load((a & ~3u) + 4u) << (32u - (a & 3u) * 8u); return n == 32u ? w : (w & ((1u << n) - 1u)); }\nuint bb_bits(RWByteAddressBuffer b, uint a, uint n) { uint w = b.Load(a & ~3u) >> ((a & 3u) * 8u); if (n < 32u && (a & 3u) * 8u + n > 32u) w |= b.Load((a & ~3u) + 4u) << (32u - (a & 3u) * 8u); return n == 32u ? w : (w & ((1u << n) - 1u)); }\n";

fn source() -> Vec<u8> {
    let special: [u32; 24] = [
        0, 0x8000_0000, 0x0000_0001, 0x807F_FFFF, 0x7F80_0000, 0xFF80_0000, 0x7F80_0001, 0x7FC0_0000, 0xFFFF_FFFF, 0x3F80_0000, 0xBF80_0000, 0x0080_0000, 0x8000_0001, 0xFC00_7C00, 0x7E00_7C01, 0xC000_3C00, 0x8180_8180, 0x7FFF_7FFF, 0x8080_8080, 0x8181_8181, 0x8001_8000, 0x7FFF_FFFF, 0xC000_03FF, 0x3FFF_FC00,
    ];
    let mut v = Vec::new();
    let mut x: u32 = 0x9E37_79B9;
    for k in 0..BYTES / 4 {
        let w = if k < 512 {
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

fn buffer(dev: &ID3D12Device, bytes: u64, heap: D3D12_HEAP_TYPE, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    let d = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: bytes, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, Flags: flags, ..Default::default() };
    let mut r: Option<ID3D12Resource> = None;
    unsafe { dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &d, state, None, &mut r) }.unwrap();
    r.unwrap()
}

fn run(dev: &ID3D12Device, queue: &ID3D12CommandQueue, typed: &str, rw: bool, input: &ID3D12Resource) -> Vec<u32> {
    let view = if rw { "RWByteAddressBuffer" } else { "ByteAddressBuffer" };
    let typed = if rw { typed.replace("(ByteAddressBuffer b", "(RWByteAddressBuffer b") } else { typed.to_string() };
    let hlsl = format!("RWByteAddressBuffer bb_out : register(u0);\n{view} bb_in : register({});\n{HELPERS}{typed}[RootSignature(\"UAV(u0), {}\")]\n[numthreads(64, 1, 1)]\nvoid main(uint3 id : SV_DispatchThreadID) {{ uint f = id.x / {ADDRS}u, k = id.x % {ADDRS}u; uint a = k * 29u + (k & 3u); bb_out.Store4(id.x * 16u, bb_typed(bb_in, a, f)); }}\n", if rw { "u1" } else { "t0" }, if rw { "UAV(u1)" } else { "SRV(t0)" });
    let dxil = bb_d3d12::dxc::compile(&hlsl, "cs_6_6").unwrap_or_else(|e| panic!("did not compile: {e}\n{hlsl}"));
    let n = FORMATS * ADDRS;
    let bytes = (n * 16) as u64;
    unsafe {
        let root: ID3D12RootSignature = dev.CreateRootSignature(0, &dxil).unwrap();
        let pd = D3D12_COMPUTE_PIPELINE_STATE_DESC { pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())), CS: D3D12_SHADER_BYTECODE { pShaderBytecode: dxil.as_ptr() as *const _, BytecodeLength: dxil.len() }, ..Default::default() };
        let pso: ID3D12PipelineState = dev.CreateComputePipelineState(&pd).unwrap();
        drop(std::mem::ManuallyDrop::into_inner(pd.pRootSignature));
        let out = buffer(dev, bytes, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON);
        let back = buffer(dev, bytes, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
        let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList = dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
        list.SetComputeRootSignature(&root);
        list.SetPipelineState(&pso);
        list.SetComputeRootUnorderedAccessView(0, out.GetGPUVirtualAddress());
        if rw {
            list.SetComputeRootUnorderedAccessView(1, input.GetGPUVirtualAddress());
        } else {
            list.SetComputeRootShaderResourceView(1, input.GetGPUVirtualAddress());
        }
        list.Dispatch(n / 64, 1, 1);
        let b = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Anonymous: D3D12_RESOURCE_BARRIER_0 { Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER { pResource: std::mem::transmute_copy(&out), Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS, StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE }) },
            ..Default::default()
        };
        list.ResourceBarrier(&[b]);
        list.CopyResource(&back, &out);
        list.Close().unwrap();
        queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
        let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        queue.Signal(&fence, 1).unwrap();
        fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).unwrap();
        assert!(dev.GetDeviceRemovedReason().is_ok(), "device removed");
        let mut p = std::ptr::null_mut();
        back.Map(0, None, Some(&mut p)).unwrap();
        let v = std::slice::from_raw_parts(p as *const u32, (n * 4) as usize).to_vec();
        back.Unmap(0, None);
        v
    }
}

#[test]
#[ignore]
fn typed_table_reads_as_the_switch_does_on_the_card() {
    bb_d3d12::dxc::WAIT_FULLY.with(|w| w.set(true));
    let mut dev: Option<ID3D12Device> = None;
    let (dev, queue) = unsafe {
        if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev).is_err() {
            println!("skipped: no device");
            return;
        }
        let dev = dev.unwrap();
        let queue: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).unwrap();
        (dev, queue)
    };
    let src = source();
    let up = buffer(&dev, BYTES as u64, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
    let uav = buffer(&dev, BYTES as u64, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST);
    unsafe {
        let mut p = std::ptr::null_mut();
        up.Map(0, None, Some(&mut p)).unwrap();
        std::ptr::copy_nonoverlapping(src.as_ptr(), p as *mut u8, src.len());
        up.Unmap(0, None);
        let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList = dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
        list.CopyResource(&uav, &up);
        let b = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Anonymous: D3D12_RESOURCE_BARRIER_0 { Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER { pResource: std::mem::transmute_copy(&uav), Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, StateBefore: D3D12_RESOURCE_STATE_COPY_DEST, StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS }) },
            ..Default::default()
        };
        list.ResourceBarrier(&[b]);
        list.Close().unwrap();
        queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
        let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        queue.Signal(&fence, 1).unwrap();
        fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).unwrap();
    }
    let (switch, table) = (bb_shader::translate::typed_switch_hlsl(), bb_shader::translate::typed_hlsl());
    assert!(table.contains("bb_tf[88]"), "the table form is off (BLACKBEBE_COMPACT_TYPED=0?)");
    let mut nonzero = 0usize;
    for (rw, input) in [(false, &up), (true, &uav)] {
        let (x, y) = (run(&dev, &queue, &switch, rw, input), run(&dev, &queue, &table, rw, input));
        let bad: Vec<usize> = (0..x.len()).filter(|k| x[*k] != y[*k]).collect();
        if let Some(&k) = bad.first() {
            let (f, a) = (k as u32 / 4 / ADDRS, k as u32 / 4 % ADDRS);
            panic!("{} of {} components differ ({}): first format {f}, address #{a}, component {}: switch {:#010x}, table {:#010x}", bad.len(), x.len(), if rw { "writable view" } else { "read-only view" }, k % 4, x[k], y[k]);
        }
        nonzero += x.iter().filter(|v| **v != 0).count();
        println!("{} view: {} formats x {ADDRS} addresses, {} components: all equal bit for bit", if rw { "writable" } else { "read-only" }, FORMATS, x.len());
    }
    assert!(nonzero > 50_000, "{nonzero}");
}
