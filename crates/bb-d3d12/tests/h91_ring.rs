
use bb_d3d12::ring::{CHUNK, Ring};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::GetCurrentProcess;

fn counters() -> (u64, u64) {
    let mut pm = PROCESS_MEMORY_COUNTERS_EX { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
    unsafe {
        let _ = K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pm as *mut _ as *mut PROCESS_MEMORY_COUNTERS, pm.cb);
    }
    (pm.PrivateUsage as u64, pm.WorkingSetSize as u64)
}

#[test]
fn ring_chunks_cost_what_they_hold_and_reach_the_gpu() {
    let mut dev: Option<ID3D12Device> = None;
    if unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev) }.is_err() {
        println!("skipped: no device");
        return;
    }
    let dev = dev.unwrap();
    let ring = Ring::new(&dev);
    let c0 = counters();
    let first = ring.alloc(4096, 256).unwrap();
    let c1 = counters();
    let mb = |a: u64, b: u64| (b as f64 - a as f64) / 1048576.0;
    println!("first allocation: commit {:+.1} MB, working set {:+.1} MB (the old ring: 1024 MB)", mb(c0.0, c1.0), mb(c0.1, c1.1));
    assert!(c1.0 - c0.0 < 2 * CHUNK, "the first use costs one chunk, not the old 1 GB");
    let mut places = vec![first];
    for k in 0..40u64 {
        places.push(ring.alloc(3 << 20, 512).unwrap_or_else(|| panic!("allocation {k}")));
    }
    let distinct: std::collections::HashSet<usize> = places.iter().map(|a| windows::core::Interface::as_raw(&a.res) as usize).collect();
    assert!(distinct.len() >= 3, "{} chunks", distinct.len());
    let c2 = counters();
    println!("41 allocations (120 MB) in {} chunks: commit {:+.1} MB since the first", distinct.len(), mb(c1.0, c2.0));
    for (i, a) in places.iter().enumerate() {
        unsafe { std::ptr::write_bytes(a.cpu as *mut u8, (i as u8).wrapping_mul(7).wrapping_add(1), 256) };
        assert_eq!(a.va - a.off, unsafe { a.res.GetGPUVirtualAddress() }, "va is the chunk's address plus the offset");
    }
    let n = places.len() as u64;
    let desc = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: n * 256, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..Default::default() };
    let mut back: Option<ID3D12Resource> = None;
    unsafe {
        dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut back).unwrap();
        let back = back.unwrap();
        let q: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).unwrap();
        let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let l: ID3D12GraphicsCommandList = dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
        for (i, a) in places.iter().enumerate() {
            l.CopyBufferRegion(&back, i as u64 * 256, &a.res, a.off, 256);
        }
        l.Close().unwrap();
        q.ExecuteCommandLists(&[Some(windows::core::Interface::cast(&l).unwrap())]);
        let f: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        q.Signal(&f, 1).unwrap();
        f.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).unwrap();
        let mut p = std::ptr::null_mut();
        back.Map(0, None, Some(&mut p)).unwrap();
        let got = std::slice::from_raw_parts(p as *const u8, (n * 256) as usize);
        for i in 0..n as usize {
            let want = (i as u8).wrapping_mul(7).wrapping_add(1);
            assert!(got[i * 256..(i + 1) * 256].iter().all(|&b| b == want), "place {i} read back wrong");
        }
    }
    let a = &places[5];
    assert_eq!(ring.cpu_of(&a.res, a.off), Some(a.cpu));
    let (res, off) = ring.locate(a.va).unwrap();
    assert_eq!((windows::core::Interface::as_raw(&res), off), (windows::core::Interface::as_raw(&a.res), a.off));
    println!("ok: {} places in {} chunks read back exactly", n, distinct.len());
}
