
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3, IDXGIFactory4};
use windows::core::Interface;

fn ws() -> u64 {
    use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut pm = PROCESS_MEMORY_COUNTERS { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    unsafe {
        let _ = K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pm, pm.cb);
    }
    pm.WorkingSetSize as u64
}

fn desc(width: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: width, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..Default::default() }
}

#[test]
#[ignore]
fn what_card_memory_in_system_memory_counts() {
    const MB: u64 = 1 << 20;
    unsafe {
        let mut dev: Option<ID3D12Device> = None;
        if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev).is_err() {
            println!("skipped: no device");
            return;
        }
        let dev: ID3D12Device3 = dev.unwrap().cast().unwrap();
        let factory: IDXGIFactory4 = CreateDXGIFactory1().unwrap();
        let adapter: IDXGIAdapter3 = factory.EnumAdapterByLuid(dev.GetAdapterLuid()).unwrap();
        let usage = || {
            let mut m = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            let mut l = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut m).unwrap();
            adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut l).unwrap();
            (m.CurrentUsage, l.CurrentUsage, ws())
        };
        let show = |what: &str, a: (u64, u64, u64), b: (u64, u64, u64)| {
            println!(
                "{what}: card memory in system memory {:+.1} MB, on the card {:+.1} MB, working set {:+.1} MB",
                (b.0 as f64 - a.0 as f64) / MB as f64,
                (b.1 as f64 - a.1 as f64) / MB as f64,
                (b.2 as f64 - a.2 as f64) / MB as f64
            );
            (b.0 as i64 - a.0 as i64, b.2 as i64 - a.2 as i64)
        };
        let region = |p: *mut std::ffi::c_void| {
            let mut m = windows_sys::Win32::System::Memory::MEMORY_BASIC_INFORMATION { BaseAddress: std::ptr::null_mut(), AllocationBase: std::ptr::null_mut(), AllocationProtect: 0, PartitionId: 0, RegionSize: 0, State: 0, Protect: 0, Type: 0 };
            windows_sys::Win32::System::Memory::VirtualQuery(p, &mut m, std::mem::size_of_val(&m));
            format!("type {:#x} protect {:#x} region {} MB", m.Type, m.Protect, m.RegionSize >> 20)
        };
        let first = usage();
        println!("a new device alone: card memory in system memory {:.1} MB, on the card {:.1} MB, working set {:.1} MB", first.0 as f64 / MB as f64, first.1 as f64 / MB as f64, first.2 as f64 / MB as f64);
        let mut kept: Vec<ID3D12Resource> = Vec::new();
        let mut cpu_buffer = |heap: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES, what: &str| -> (i64, i64) {
            let a = usage();
            let mut r: Option<ID3D12Resource> = None;
            dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &desc(64 * MB), state, None, &mut r).unwrap();
            let r = r.unwrap();
            let made = usage();
            let mut p = std::ptr::null_mut();
            r.Map(0, None, Some(&mut p)).unwrap();
            std::ptr::write_bytes(p as *mut u8, 1, (64 * MB) as usize);
            let b = usage();
            show(&format!("{what} 64 MB, created"), a, made);
            println!("  mapped at {p:?}: {}", region(p));
            kept.push(r);
            show(&format!("{what} 64 MB, mapped and written"), a, b)
        };
        let up = cpu_buffer(D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ, "upload buffer");
        let back = cpu_buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, "readback buffer");
        if let Some(w) = bb_d3d12::wsmap::walk() {
            println!("{}", bb_d3d12::wsmap::describe(&w));
        }
        let a = usage();
        let n = 256 * MB as usize;
        let mem = windows_sys::Win32::System::Memory::VirtualAlloc(std::ptr::null(), n, windows_sys::Win32::System::Memory::MEM_RESERVE | windows_sys::Win32::System::Memory::MEM_COMMIT, windows_sys::Win32::System::Memory::PAGE_READWRITE);
        std::ptr::write_bytes(mem as *mut u8, 1, n / 2);
        let written = usage();
        show("256 MB plain memory, 128 MB written", a, written);
        let heap: ID3D12Heap = dev.OpenExistingHeapFromAddress(mem as *const _).unwrap();
        let opened = usage();
        let open = show("the same 256 MB opened as a heap (OpenExistingHeapFromAddress)", written, opened);
        let dflt = {
            let a = usage();
            let mut r: Option<ID3D12Resource> = None;
            dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &desc(64 * MB), D3D12_RESOURCE_STATE_COMMON, None, &mut r).unwrap();
            kept.push(r.unwrap());
            show("default buffer 64 MB", a, usage())
        };
        println!("summary (MB, card memory in system memory / working set): upload {:?}, readback {:?}, opened heap {:?}, default {:?}", (up.0 >> 20, up.1 >> 20), (back.0 >> 20, back.1 >> 20), (open.0 >> 20, open.1 >> 20), (dflt.0 >> 20, dflt.1 >> 20));
        drop(heap);
        drop(kept);
        windows_sys::Win32::System::Memory::VirtualFree(mem, 0, windows_sys::Win32::System::Memory::MEM_RELEASE);
        assert!(up.0 >= (60 * MB) as i64, "an upload buffer counts as card memory in system memory");
    }
}
