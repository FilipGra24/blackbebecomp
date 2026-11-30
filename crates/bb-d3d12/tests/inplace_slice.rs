
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualAlloc(address: *const std::ffi::c_void, size: usize, kind: u32, protect: u32) -> *mut std::ffi::c_void;
    fn VirtualFree(address: *mut std::ffi::c_void, size: usize, kind: u32) -> i32;
}
const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_DECOMMIT: u32 = 0x4000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_READWRITE: u32 = 0x04;
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileMappingW(file: isize, attributes: *const std::ffi::c_void, protect: u32, high: u32, low: u32, name: *const u16) -> isize;
    fn MapViewOfFile(mapping: isize, access: u32, high: u32, low: u32, bytes: usize) -> *mut std::ffi::c_void;
    fn UnmapViewOfFile(address: *const std::ffi::c_void) -> i32;
    fn CloseHandle(h: isize) -> i32;
}
const SEC_COMMIT: u32 = 0x0800_0000;
const FILE_MAP_ALL_ACCESS: u32 = 0xF001F;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::Interface;

fn working_set_mb() -> f64 {
    let mut c = PROCESS_MEMORY_COUNTERS { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) }.unwrap();
    c.WorkingSetSize as f64 / (1 << 20) as f64
}

#[test]
fn a_slice_of_a_region_opens_without_pulling_the_region_in() {
    unsafe {
        let mut dev: Option<ID3D12Device> = None;
        if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev).is_err() {
            println!("skipped: no device");
            return;
        }
        let dev = dev.unwrap();
        let Ok(dev13) = dev.cast::<ID3D12Device13>() else {
            println!("skipped: no ID3D12Device13 (OpenExistingHeapFromAddress1)");
            return;
        };
        const GB: usize = 1 << 30;
        const SLICE: usize = 16 << 20;
        let base = VirtualAlloc(std::ptr::null(), GB, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
        assert!(!base.is_null());
        let at = (base as usize + 512 * (1 << 20)) as *const std::ffi::c_void;
        std::ptr::write_bytes(at as *mut u8, 0x5a, SLICE);
        let before = working_set_mb();
        let r: windows::core::Result<ID3D12Heap> = dev13.OpenExistingHeapFromAddress1(at, SLICE);
        let after = working_set_mb();
        println!("slice open: {:?}; working set {before:.0} -> {after:.0} MB (+{:.0})", r.as_ref().map(|_| "ok"), after - before);
        assert!(r.is_ok(), "a 16 MB slice in the middle of a 1 GB region was refused: {r:?}");
        let heap = r.unwrap();
        let desc = heap.GetDesc();
        println!("heap: {} bytes, flags {:#x}, CPU page {:?}, pool {:?}", desc.SizeInBytes, desc.Flags.0, desc.Properties.CPUPageProperty, desc.Properties.MemoryPoolPreference);
        assert_eq!(desc.SizeInBytes, SLICE as u64);
        assert!(after - before < 64.0, "opening the slice pulled {:.0} MB into the working set", after - before);
        let outside = VirtualFree(base, 64 << 20, MEM_DECOMMIT) != 0;
        println!("decommit of 64 MB outside the slice while it is open: {outside:?}");
        assert!(outside, "decommit outside an open slice was refused");
        drop(heap);
        assert!(VirtualFree(base, 0, MEM_RELEASE) != 0);
    }
}

#[test]
fn a_slice_of_a_mapped_section_view_opens() {
    unsafe {
        let mut dev: Option<ID3D12Device> = None;
        if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev).is_err() {
            return;
        }
        let Ok(dev13) = dev.unwrap().cast::<ID3D12Device13>() else { return };
        const GB: usize = 1 << 30;
        const SLICE: usize = 16 << 20;
        let h = CreateFileMappingW(-1, std::ptr::null(), PAGE_READWRITE | SEC_COMMIT, 0, GB as u32, std::ptr::null());
        assert!(h != 0);
        let view = MapViewOfFile(h, FILE_MAP_ALL_ACCESS, 0, 0, GB);
        assert!(!view.is_null());
        let at = (view as usize + 512 * (1 << 20)) as *const std::ffi::c_void;
        std::ptr::write_bytes(at as *mut u8, 0x5a, SLICE);
        let before = working_set_mb();
        let r: windows::core::Result<ID3D12Heap> = dev13.OpenExistingHeapFromAddress1(at, SLICE);
        let after = working_set_mb();
        println!("section view slice open: {:?}; working set {before:.0} -> {after:.0} MB (+{:.0})", r.as_ref().map(|_| "ok").map_err(|e| e.to_string()), after - before);
        let unmapped = UnmapViewOfFile(view) != 0;
        println!("unmap of the view while its slice is open: {unmapped}");
        drop(r);
        if !unmapped {
            UnmapViewOfFile(view);
        }
        CloseHandle(h);
    }
}
