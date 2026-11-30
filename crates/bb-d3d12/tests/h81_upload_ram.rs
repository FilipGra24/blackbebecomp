
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows_sys::Win32::System::Memory as M;

const MB: f64 = 1048576.0;

fn counters() -> (u64, u64) {
    let mut pm = PROCESS_MEMORY_COUNTERS_EX { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
    unsafe {
        let _ = K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pm as *mut _ as *mut PROCESS_MEMORY_COUNTERS, pm.cb);
    }
    (pm.PrivateUsage as u64, pm.WorkingSetSize as u64)
}

fn region(p: usize) -> (&'static str, usize, u64, u64) {
    let q = |a: usize| {
        let mut m: M::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let got = unsafe { M::VirtualQuery(a as *const _, &mut m, std::mem::size_of::<M::MEMORY_BASIC_INFORMATION>()) };
        (got != 0).then_some(m)
    };
    let first = q(p).unwrap();
    let base = first.AllocationBase as usize;
    let kind = match first.Type {
        M::MEM_PRIVATE => "MEM_PRIVATE",
        M::MEM_MAPPED => "MEM_MAPPED",
        M::MEM_IMAGE => "MEM_IMAGE",
        _ => "other",
    };
    let (mut at, mut reserved, mut committed) = (base, 0u64, 0u64);
    while let Some(m) = q(at) {
        if m.AllocationBase as usize != base || m.RegionSize == 0 {
            break;
        }
        reserved += m.RegionSize as u64;
        if m.State == M::MEM_COMMIT {
            committed += m.RegionSize as u64;
        }
        at += m.RegionSize;
    }
    (kind, base, reserved, committed)
}

fn buffer(dev: &ID3D12Device, heap: D3D12_HEAP_TYPE, width: u64) -> ID3D12Resource {
    let desc = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: width, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..Default::default() };
    let state = if heap == D3D12_HEAP_TYPE_UPLOAD { D3D12_RESOURCE_STATE_GENERIC_READ } else { D3D12_RESOURCE_STATE_COMMON };
    let mut r: Option<ID3D12Resource> = None;
    unsafe { dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut r).unwrap() };
    r.unwrap()
}

fn line(what: &str, before: (u64, u64), after: (u64, u64)) {
    println!("{what}: commit {:+.1} MB, working set {:+.1} MB", (after.0 as f64 - before.0 as f64) / MB, (after.1 as f64 - before.1 as f64) / MB);
}

#[test]
fn what_buffers_cost_in_process_ram() {
    let mut dev: Option<ID3D12Device> = None;
    if unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev) }.is_err() {
        println!("skipped: no device");
        return;
    }
    let dev = dev.unwrap();
    for (n, width) in [(4u64, 64u64 << 10), (4, 1 << 20), (4, 24 << 20)] {
        let c0 = counters();
        let bufs: Vec<ID3D12Resource> = (0..n).map(|_| buffer(&dev, D3D12_HEAP_TYPE_UPLOAD, width)).collect();
        let c1 = counters();
        line(&format!("{n} upload buffers of {:.2} MB, created", width as f64 / MB), c0, c1);
        let ptrs: Vec<usize> = bufs
            .iter()
            .map(|b| {
                let mut p = std::ptr::null_mut();
                unsafe { b.Map(0, None, Some(&mut p)).unwrap() };
                p as usize
            })
            .collect();
        let c2 = counters();
        line("  mapped", c1, c2);
        for &p in &ptrs {
            unsafe { std::ptr::write_bytes(p as *mut u8, 0x5A, width as usize) };
        }
        let c3 = counters();
        line("  written once", c2, c3);
        for &p in &ptrs[..1] {
            let (kind, base, reserved, committed) = region(p);
            println!("  VirtualQuery of a mapped pointer {p:#x}: {kind}, allocation {base:#x} of {:.2} MB reserved, {:.2} MB committed", reserved as f64 / MB, committed as f64 / MB);
        }
        let distinct: std::collections::HashSet<usize> = ptrs.iter().map(|&p| region(p).1).collect();
        println!("  {} distinct allocations for {n} buffers", distinct.len());
        drop(bufs);
        let c4 = counters();
        line("  released", c3, c4);
    }
    let c0 = counters();
    let again: Vec<ID3D12Resource> = (0..4).map(|_| buffer(&dev, D3D12_HEAP_TYPE_UPLOAD, 24 << 20)).collect();
    let c1 = counters();
    line("4 upload buffers of 24 MB made again after the release", c0, c1);
    drop(again);
    let more: Vec<ID3D12Resource> = (0..8).map(|_| buffer(&dev, D3D12_HEAP_TYPE_UPLOAD, 24 << 20)).collect();
    let c2 = counters();
    line("8 upload buffers of 24 MB after releasing those 4", c1, c2);
    drop(more);
    let c3 = counters();
    line("  released", c2, c3);
    let c0 = counters();
    let mut heap: Option<ID3D12Heap> = None;
    let hd = D3D12_HEAP_DESC { SizeInBytes: 96 << 20, Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() }, Alignment: 0, Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS };
    unsafe { dev.CreateHeap(&hd, &mut heap).unwrap() };
    let heap = heap.unwrap();
    let c1 = counters();
    line("an upload heap of 96 MB, created", c0, c1);
    drop(heap);
    let c2 = counters();
    line("  released", c1, c2);
    let dev3: ID3D12Device3 = windows::core::Interface::cast(&dev).unwrap();
    let c0 = counters();
    let mem = unsafe { M::VirtualAlloc(std::ptr::null(), 96 << 20, M::MEM_RESERVE | M::MEM_COMMIT, M::PAGE_READWRITE) };
    let opened: ID3D12Heap = unsafe { dev3.OpenExistingHeapFromAddress(mem).unwrap() };
    let c1 = counters();
    line("our own 96 MB opened as a heap", c0, c1);
    unsafe { std::ptr::write_bytes(mem as *mut u8, 1, 96 << 20) };
    let c2 = counters();
    line("  written once", c1, c2);
    drop(opened);
    unsafe { M::VirtualFree(mem, 0, M::MEM_RELEASE) };
    let c3 = counters();
    line("  heap released and memory freed", c2, c3);
    let c0 = counters();
    let mem = unsafe { M::VirtualAlloc(std::ptr::null(), 192 << 20, M::MEM_RESERVE | M::MEM_COMMIT, M::PAGE_READWRITE) };
    let c1 = counters();
    line("192 MB committed, not touched", c0, c1);
    let opened: ID3D12Heap = unsafe { dev3.OpenExistingHeapFromAddress(mem).unwrap() };
    let c2 = counters();
    line("  opened as a heap (no byte written)", c1, c2);
    drop(opened);
    let c3 = counters();
    line("  heap released (memory still committed)", c2, c3);
    unsafe { M::VirtualFree(mem, 0, M::MEM_RELEASE) };
    let c0 = counters();
    let raw = unsafe { M::CreateFileMappingW(windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE, std::ptr::null(), M::PAGE_READWRITE | M::SEC_COMMIT, 0, 192 << 20, std::ptr::null()) };
    assert!(!raw.is_null());
    let section = windows::Win32::Foundation::HANDLE(raw as *mut _);
    let c1 = counters();
    line("a 192 MB page-file section, not mapped or touched", c0, c1);
    let opened: ID3D12Heap = unsafe { dev3.OpenExistingHeapFromFileMapping(section).unwrap() };
    let c2 = counters();
    line("  opened as a heap by its handle (no byte written)", c1, c2);
    drop(opened);
    unsafe { windows_sys::Win32::Foundation::CloseHandle(raw) };
    let c3 = counters();
    line("  heap and section released", c2, c3);
    let (p0, _) = private_walk();
    let c0 = counters();
    let d = buffer(&dev, D3D12_HEAP_TYPE_DEFAULT, 256 << 20);
    let c1 = counters();
    let (p1, _) = private_walk();
    line("a default-heap buffer of 256 MB, created", c0, c1);
    println!("  committed MEM_PRIVATE address space (VirtualQuery walk): {:+.1} MB", (p1 as f64 - p0 as f64) / MB);
    drop(d);
    let c2 = counters();
    line("  released", c1, c2);
}

fn private_walk() -> (u64, u64) {
    let (mut at, mut private, mut mapped) = (0x10000usize, 0u64, 0u64);
    while at < 0x7FFF_FFFF_0000 {
        let mut m: M::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { M::VirtualQuery(at as *const _, &mut m, std::mem::size_of::<M::MEMORY_BASIC_INFORMATION>()) } == 0 || m.RegionSize == 0 {
            break;
        }
        if m.State == M::MEM_COMMIT {
            if m.Type == M::MEM_PRIVATE {
                private += m.RegionSize as u64;
            } else if m.Type == M::MEM_MAPPED {
                mapped += m.RegionSize as u64;
            }
        }
        at += m.RegionSize;
    }
    (private, mapped)
}
