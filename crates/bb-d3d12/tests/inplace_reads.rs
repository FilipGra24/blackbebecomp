
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

const KB64: usize = 64 << 10;

struct Rig {
    dev: ID3D12Device,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    next: std::cell::Cell<u64>,
}

fn rig() -> Option<Rig> {
    unsafe { std::env::set_var("BLACKBEBE_INPLACE_SECTIONS", "1") };
    unsafe {
        let mut dev: Option<ID3D12Device> = None;
        if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev).is_err() {
            println!("skipped: no device");
            return None;
        }
        let dev = dev?;
        let queue: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).ok()?;
        let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
        Some(Rig { dev, queue, fence, next: std::cell::Cell::new(1) })
    }
}

fn desc(width: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: width, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..Default::default() }
}

fn committed(rig: &Rig, t: D3D12_HEAP_TYPE, width: u64, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    let mut r: Option<ID3D12Resource> = None;
    unsafe { rig.dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: t, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &desc(width), state, None, &mut r) }.unwrap();
    r.unwrap()
}

fn run(rig: &Rig, f: &dyn Fn(&ID3D12GraphicsCommandList)) -> f64 {
    unsafe {
        let alloc: ID3D12CommandAllocator = rig.dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList = rig.dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
        f(&list);
        list.Close().unwrap();
        let n = rig.next.get();
        rig.next.set(n + 1);
        let t = std::time::Instant::now();
        rig.queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
        rig.queue.Signal(&rig.fence, n).unwrap();
        rig.fence.SetEventOnCompletion(n, windows::Win32::Foundation::HANDLE::default()).unwrap();
        t.elapsed().as_secs_f64() * 1000.0
    }
}

fn card_reads(rig: &Rig, items: &[(ID3D12Resource, u64, u64)]) -> Vec<u8> {
    let total: u64 = items.iter().map(|i| i.2).sum();
    let back = committed(rig, D3D12_HEAP_TYPE_READBACK, total.max(256), D3D12_RESOURCE_STATE_COPY_DEST);
    run(rig, &|l| {
        let mut at = 0;
        for (b, off, n) in items {
            unsafe { l.CopyBufferRegion(&back, at, b, *off, *n) };
            at += n;
        }
    });
    let mut p = std::ptr::null_mut();
    unsafe {
        back.Map(0, None, Some(&mut p)).unwrap();
        let v = std::slice::from_raw_parts(p as *const u8, total as usize).to_vec();
        back.Unmap(0, None);
        v
    }
}

fn pattern(p: *mut u8, n: usize, seed: u32) {
    for k in 0..n {
        unsafe { p.add(k).write((k as u32).wrapping_mul(2654435761).rotate_left(seed % 31 + 1) as u8 ^ seed as u8) };
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[test]
fn commit_changes_after_open() {
    let Some(rig) = rig() else { return };
    let w = bb_d3d12::titlemem::TitleWindows::new(&rig.dev).unwrap();
    let n = 8 << 20;
    let v = unsafe { bb_xmem::XMemVirtualAlloc(std::ptr::null_mut(), n, 0x2000, 0x2, 0x4) } as *mut u8;
    assert!(!v.is_null(), "reserve");
    assert!(!unsafe { bb_xmem::XMemVirtualAlloc(v as *mut _, 1 << 20, 0x1000, 0x2, 0x4) }.is_null(), "commit the first MB");
    pattern(v, 1 << 20, 1);
    let first = w.lookup(v as u64, 4096);
    println!("open with 1 of 8 MB committed: {}", match &first { Ok((_, off)) => format!("ok (buffer offset {off})"), Err(m) => format!("refused: {m:?}") });
    assert_eq!(first.as_ref().err(), Some(&bb_d3d12::titlemem::Miss::Refused), "measured 2026-11-30: a partly committed region is refused (E_INVALIDARG)");
    assert!(!unsafe { bb_xmem::XMemVirtualAlloc(v.add(1 << 20) as *mut _, n - (1 << 20), 0x1000, 0x2, 0x4) }.is_null(), "commit the rest");
    pattern(v, n, 2);
    let opened = w.lookup(v as u64, 4096);
    println!("after the rest was committed: {}", if opened.is_ok() { "opened" } else { "still refused" });
    let (buf, base_off) = opened.expect("a wholly committed region opens after an earlier refusal");
    let ok1 = card_reads(&rig, &[(buf.clone(), base_off, n as u64)]) == unsafe { std::slice::from_raw_parts(v, n) };
    let dec = unsafe { bb_xmem::VirtualFreeX(v as *mut _, 1 << 20, 0x4000) } != 0;
    let rec = !unsafe { bb_xmem::XMemVirtualAlloc(v as *mut _, 1 << 20, 0x1000, 0x2, 0x4) }.is_null();
    pattern(v, 1 << 20, 3);
    let seen3 = card_reads(&rig, &[(buf.clone(), base_off, 1 << 20)]);
    let ok3 = seen3 == unsafe { std::slice::from_raw_parts(v, 1 << 20) };
    let zeros3 = seen3.iter().all(|&b| b == 0);
    pattern(unsafe { v.add(1 << 20) }, 1 << 20, 4);
    let ok5 = card_reads(&rig, &[(buf.clone(), base_off + (1 << 20), 1 << 20)]) == unsafe { std::slice::from_raw_parts(v.add(1 << 20), 1 << 20) };
    let again = w.lookup(v as u64, 4096);
    let ok4 = match &again {
        Ok((b, off)) => card_reads(&rig, &[(b.clone(), *off, 1 << 20)]) == unsafe { std::slice::from_raw_parts(v, 1 << 20) },
        Err(_) => false,
    };
    println!(
        "card read of the 8 MB at open: equal {ok1}; the first MB decommitted ({dec}) and committed again ({rec}), read through the OLD heap: equal {ok3} (all zeros {zeros3}); untouched pages through the old heap: equal {ok5}; through lookup after the changes: {} equal {ok4}; entries replaced so far {}",
        if again.as_ref().is_ok_and(|(b, _)| b.as_raw() != buf.as_raw()) { "a new heap," } else { "the same heap," },
        w.reopened()
    );
    let other = unsafe { bb_xmem::XMemVirtualAlloc(std::ptr::null_mut(), n, 0x3000, 0x2, 0x4) } as *mut u8;
    let dec_free = unsafe { bb_xmem::VirtualFreeX(other as *mut _, 1 << 20, 0x4000) } != 0;
    let plain = unsafe { windows_sys::Win32::System::Memory::VirtualAlloc(std::ptr::null(), n, 0x3000, 0x4) };
    let d3: ID3D12Device3 = rig.dev.cast().unwrap();
    let held: ID3D12Heap = unsafe { d3.OpenExistingHeapFromAddress(plain) }.unwrap();
    let dec_plain = unsafe { windows_sys::Win32::System::Memory::VirtualFree(plain, 1 << 20, 0x4000) } != 0;
    let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    let rel_plain = unsafe { windows_sys::Win32::System::Memory::VirtualFree(plain, 0, 0x8000) } != 0;
    let err2 = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    drop(held);
    let dec_after = rel_plain || unsafe { windows_sys::Win32::System::Memory::VirtualFree(plain, 1 << 20, 0x4000) } != 0;
    println!("decommit: in a region with no heap {dec_free}; plain VirtualFree with a heap open: decommit {dec_plain} (error {err}), release {rel_plain} (error {err2}); decommit after the heap was released {dec_after}");
    let small = bb_d3d12::titlemem::TitleWindows::new(&rig.dev).unwrap().with_virt_min(16 << 20);
    assert_eq!(small.lookup(other as u64 + (2 << 20), 64).err(), Some(bb_d3d12::titlemem::Miss::SmallRegion));
    assert!(!dec_plain && err == 87, "measured: a decommit inside an opened region is refused (this decides with_virt_min)");
    assert!(ok1, "the card read the committed bytes at open");
    assert!(ok4, "after commit changes the lookup gives a window that reads the CPU's bytes");
}

#[test]
fn many_ranges_read_in_place_equal_the_title_bytes() {
    let Some(rig) = rig() else { return };
    unsafe { std::env::set_var("BLACKBEBE_INPLACE_SECTIONS", "1") };
    let w = bb_d3d12::titlemem::TitleWindows::new(&rig.dev).unwrap();
    let n = 64 << 20;
    let v = unsafe { bb_xmem::XMemVirtualAlloc(std::ptr::null_mut(), n, 0x3000, 0x2, 0x4) } as *mut u8;
    assert!(!v.is_null());
    pattern(v, n, 7);
    let mut count = 64usize;
    let mut pages = [0usize; 64];
    assert_eq!(unsafe { bb_xmem::physical::XMemAllocatePhysicalPages(0x2, &mut count, pages.as_mut_ptr()) }, 1);
    let res = unsafe { bb_xmem::XMemVirtualAlloc(std::ptr::null_mut(), 64 * KB64, bb_xmem::MEM_64K_PAGES | 0x2000, 0x2 | bb_xmem::XMEM_MAPPABLE, 0x4) } as *mut u8;
    assert!(!res.is_null());
    let mut order = pages;
    order[..32].reverse();
    assert!(!unsafe { bb_xmem::physical::XMemMapPhysicalPages(res as *mut _, 64, order.as_ptr()) }.is_null());
    pattern(res, 64 * KB64, 9);
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let mut items = Vec::new();
    let mut taken = Vec::new();
    let (mut misses, mut virt, mut phys) = (0, 0, 0);
    for k in 0..4096 {
        let len = 16 * (1 + rng.next() % 1024);
        let va = if k % 2 == 0 { v as u64 + (rng.next() % (n as u64 - len)) / 16 * 16 } else { res as u64 + (rng.next() % 64) * KB64 as u64 + (rng.next() % (KB64 as u64 - len)) / 16 * 16 };
        match w.lookup(va, len) {
            Ok((b, off)) => {
                items.push((b, off, len));
                taken.push((va, len));
                if k % 2 == 0 { virt += 1 } else { phys += 1 }
            }
            Err(_) => misses += 1,
        }
    }
    let now = |taken: &[(u64, u64)]| taken.iter().flat_map(|&(va, len)| unsafe { std::slice::from_raw_parts(va as *const u8, len as usize) }.to_vec()).collect::<Vec<u8>>();
    let expect = now(&taken);
    let got = card_reads(&rig, &items);
    let differ = got.iter().zip(&expect).filter(|(a, b)| a != b).count();
    println!("4,096 ranges (16 B - 16 KB): {virt} in a virtual region and {phys} in physical pages read in place, {misses} not in a window; {} bytes compared, {differ} differ", expect.len());
    assert_eq!(misses, 0, "ranges inside one view: every one has a window");
    assert_eq!(differ, 0, "the card read exactly the CPU's bytes");
    pattern(v, n, 21);
    pattern(res, 64 * KB64, 23);
    let expect2 = now(&taken);
    let got2 = card_reads(&rig, &items);
    let differ2 = got2.iter().zip(&expect2).filter(|(a, b)| a != b).count();
    println!("after the CPU rewrote both: {differ2} bytes differ");
    assert_eq!(differ2, 0, "the card saw the CPU's new bytes with no flush");
    let mut order2 = pages;
    order2.reverse();
    let remapped = !unsafe { bb_xmem::physical::XMemMapPhysicalPages(res as *mut _, 64, order2.as_ptr()) }.is_null();
    pattern(res, 64 * KB64, 29);
    let mut items3 = Vec::new();
    let mut taken3 = Vec::new();
    for p in 0..64u64 {
        let (va, len) = (res as u64 + p * KB64 as u64 + 4096, 8192);
        if let Ok((b, off)) = w.lookup(va, len) {
            items3.push((b, off, len));
            taken3.push((va, len));
        }
    }
    let differ3 = card_reads(&rig, &items3).iter().zip(&now(&taken3)).filter(|(a, b)| a != b).count();
    println!("physical pages mapped again in reverse with the heap open: mapped {remapped}; {} of 64 pages looked up, {differ3} bytes differ", items3.len());
    assert!(remapped && items3.len() == 64 && differ3 == 0, "remapping under an open section heap");
}

#[test]
fn opening_a_pool_sized_region() {
    let Some(rig) = rig() else { return };
    let w = bb_d3d12::titlemem::TitleWindows::new(&rig.dev).unwrap();
    let n = 1 << 30;
    let v = unsafe { bb_xmem::XMemVirtualAlloc(std::ptr::null_mut(), n, 0x3000, 0x2, 0x4) } as *mut u8;
    assert!(!v.is_null());
    unsafe { std::ptr::write_bytes(v, 0x5a, n) };
    let t = std::time::Instant::now();
    let got = w.lookup(v as u64 + (n as u64 - 4096), 4096);
    let open_ms = t.elapsed().as_secs_f64() * 1000.0;
    let t = std::time::Instant::now();
    for k in 0..1000u64 {
        let _ = w.lookup(v as u64 + k * 4096, 256);
    }
    let hit_us = t.elapsed().as_secs_f64() * 1e6 / 1000.0;
    let ok = match &got {
        Ok((b, off)) => card_reads(&rig, &[(b.clone(), *off, 4096)]).iter().all(|&x| x == 0x5a),
        Err(_) => false,
    };
    println!("a written 1 GB region: opened for the card in {open_ms:.1} ms ({}); its last page read right {ok}; a cached lookup {hit_us:.3} us", if got.is_ok() { "ok" } else { "refused" });
    assert!(ok);
}

#[test]
fn frame_like_batch_cost() {
    let Some(rig) = rig() else { return };
    unsafe { std::env::set_var("BLACKBEBE_INPLACE_WHOLE", "1") };
    let w = bb_d3d12::titlemem::TitleWindows::new(&rig.dev).unwrap();
    unsafe { std::env::remove_var("BLACKBEBE_INPLACE_WHOLE") };
    let n = 100 << 20;
    let v = unsafe { bb_xmem::XMemVirtualAlloc(std::ptr::null_mut(), n, 0x3000, 0x2, 0x4) } as *mut u8;
    assert!(!v.is_null());
    pattern(v, n, 5);
    const VIEWS: usize = 14_800;
    let mut rng = Rng(0xfeed_beef_1234_5678);
    let ranges: Vec<(u64, u64)> = (0..VIEWS)
        .map(|_| {
            let len = 16 * (1 + rng.next() % 2047);
            (v as u64 + (rng.next() % (n as u64 - len)) / 16 * 16, len)
        })
        .collect();
    let bytes: u64 = ranges.iter().map(|r| r.1).sum();
    let ring = committed(&rig, D3D12_HEAP_TYPE_UPLOAD, 1 << 30, D3D12_RESOURCE_STATE_GENERIC_READ);
    let mut rp = std::ptr::null_mut();
    unsafe { ring.Map(0, None, Some(&mut rp)) }.unwrap();
    let views = unsafe { rig.dev.CreateDescriptorHeap::<ID3D12DescriptorHeap>(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: VIEWS as u32, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, NodeMask: 0 }) }.unwrap();
    let inc = unsafe { rig.dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) } as usize;
    let start = unsafe { views.GetCPUDescriptorHandleForHeapStart() }.ptr;
    let view = |k: usize, res: &ID3D12Resource, at: u64, len: u64| {
        let d = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Buffer: D3D12_BUFFER_SRV { FirstElement: at / 4, NumElements: (len / 4) as u32, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW } },
        };
        unsafe { rig.dev.CreateShaderResourceView(res, Some(&d), D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + k * inc }) };
    };
    let _ = w.lookup(v as u64, 16).unwrap();
    let mut ring_ms = Vec::new();
    let mut inplace_ms = Vec::new();
    let mut ring_items = Vec::new();
    let mut inplace_items = Vec::new();
    for pass in 0..5 {
        let t = std::time::Instant::now();
        let mut at = 0u64;
        ring_items.clear();
        for (k, &(va, len)) in ranges.iter().enumerate() {
            unsafe { std::ptr::copy_nonoverlapping(va as *const u8, (rp as *mut u8).add(at as usize), len as usize) };
            view(k, &ring, at, len);
            ring_items.push((ring.clone(), at, len));
            at += len.next_multiple_of(256);
        }
        ring_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        let t = std::time::Instant::now();
        inplace_items.clear();
        for (k, &(va, len)) in ranges.iter().enumerate() {
            let (b, off) = w.lookup(va, len).unwrap();
            view(k, &b, off, len);
            inplace_items.push((b, off, len));
        }
        inplace_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        let _ = pass;
    }
    ring_ms.sort_by(f64::total_cmp);
    inplace_ms.sort_by(f64::total_cmp);
    let vram = committed(&rig, D3D12_HEAP_TYPE_DEFAULT, bytes.next_multiple_of(256) + (VIEWS as u64) * 256, D3D12_RESOURCE_STATE_COMMON);
    let gpu = |items: &[(ID3D12Resource, u64, u64)]| {
        let mut t = Vec::new();
        for _ in 0..3 {
            t.push(run(&rig, &|l| {
                let mut at = 0;
                for (b, off, len) in items {
                    unsafe { l.CopyBufferRegion(&vram, at, b, *off, *len) };
                    at += len.next_multiple_of(256);
                }
            }));
        }
        t.sort_by(f64::total_cmp);
        t[1]
    };
    let (g_ring, g_in) = (gpu(&ring_items), gpu(&inplace_items));
    let a = card_reads(&rig, &ring_items[..512]);
    let b = card_reads(&rig, &inplace_items[..512]);
    println!(
        "a frame of {VIEWS} views, {:.1} MB: recording thread {:.2} ms through the ring (memcpy + view), {:.2} ms in place (lookup + view) (medians of 5); the card copying them: {g_ring:.2} ms from the ring, {g_in:.2} ms in place (medians of 3, with submission); first 512 views equal both ways: {}",
        bytes as f64 / 1e6,
        ring_ms[2],
        inplace_ms[2],
        a == b
    );
    assert!(a == b, "the ring and in place give the same bytes");
}
