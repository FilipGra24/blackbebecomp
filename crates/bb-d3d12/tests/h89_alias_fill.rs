use bb_d3d12::aliasfill::{self, Remapper, Sub, build_map};
use bb_d3d12::resource::{ResourceDesc, same_console_layout};
use bb_d3d12::xg::{Computer, layout};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

fn tex(dim: u32, w: u64, h: u32, a: u16, mips: u16, format: u32, flags: u32, lay: u32) -> ResourceDesc {
    ResourceDesc { dimension: dim, alignment: 0, width: w, height: h, depth_or_array_size: a, mip_levels: mips, format, sample_count: 1, sample_quality: 0, layout: lay, flags }
}

const SHAPES: &[(u32, u64, u32, u16, u16)] = &[
    (3, 1280, 720, 1, 1),
    (3, 2048, 512, 1, 1),
    (3, 2304, 576, 1, 1),
    (3, 1280, 320, 1, 1),
    (3, 768, 192, 1, 1),
    (3, 2048, 456, 1, 4),
    (3, 2560, 1440, 1, 1),
    (3, 960, 540, 1, 1),
    (4, 128, 128, 8, 1),
    (3, 128, 128, 6, 1),
    (3, 40, 23, 1, 1),
    (3, 80, 45, 1, 1),
    (3, 160, 90, 1, 1),
    (3, 320, 180, 1, 1),
    (3, 640, 360, 1, 1),
    (3, 192, 108, 1, 1),
    (3, 32, 32, 1, 1),
    (3, 2048, 2048, 1, 1),
];

fn xg_here() -> bool {
    Computer::new(&tex(3, 4, 4, 1, 1, 28, 0, 0)).is_some()
}

fn layout_of(d: &ResourceDesc) -> (Vec<Sub>, u64) {
    let three_d = d.dimension == 4;
    let (mips, slices) = (d.mip_levels.max(1) as u32, if three_d { 1 } else { d.depth_or_array_size.max(1) as u32 });
    let mut subs = Vec::new();
    let mut at = 0u64;
    for slice in 0..slices {
        for mip in 0..mips {
            let (w, h) = (((d.width >> mip).max(1)) as u32, (d.height >> mip).max(1));
            let depth = if three_d { (d.depth_or_array_size as u32 >> mip).max(1) } else { 1 };
            let pitch = (w * 4).next_multiple_of(256);
            at = at.next_multiple_of(512);
            subs.push(Sub { index: mip + slice * mips, offset: at, width: w, height: h, depth, row_pitch: pitch });
            at += pitch as u64 * h as u64 * depth as u64;
        }
    }
    (subs, at)
}

fn value(i: u64, salt: u64) -> u32 {
    let mut x = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ salt;
    x ^= x >> 29;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    (x ^ (x >> 32)) as u32
}

fn linear(subs: &[Sub], total: u64, f: impl Fn(u64) -> u32) -> Vec<u32> {
    let whole = subs.iter().map(|s| s.offset + s.row_pitch as u64 * s.height as u64 * s.depth as u64).max().unwrap_or(0).max(total);
    let mut v = vec![0u32; (whole / 4) as usize];
    for s in subs {
        for z in 0..s.depth as u64 {
            for y in 0..s.height as u64 {
                let first = (s.offset + (z * s.height as u64 + y) * s.row_pitch as u64) / 4;
                for x in 0..s.width as u64 {
                    v[(first + x) as usize] = f(first + x);
                }
            }
        }
    }
    v
}

fn console(wd: &ResourceDesc, rd: &ResourceDesc, subs: &[Sub], total: u64, written: &[u32]) -> (Vec<u32>, Vec<u32>) {
    let (cw, cr) = (Computer::new(wd).unwrap(), Computer::new(rd).unwrap());
    let size = layout(wd).unwrap().size.max(layout(rd).unwrap().size) as usize;
    let mut memory: Vec<u8> = (0..size as u64).map(|i| value(i, 7) as u8).collect();
    let read = |memory: &[u8]| {
        let mut out = vec![0u32; (total / 4) as usize];
        for s in subs {
            let slice = s.row_pitch as usize * s.height as usize;
            let mut back = vec![0u8; slice * s.depth as usize];
            assert_eq!(unsafe { cr.copy_from(back.as_mut_ptr(), s.index, memory.as_ptr(), s.row_pitch, slice as u32) }, 0);
            for z in 0..s.depth as usize {
                for y in 0..s.height as usize {
                    let row = z * slice + y * s.row_pitch as usize;
                    for x in 0..s.width as usize {
                        out[(s.offset as usize + row) / 4 + x] = u32::from_le_bytes(back[row + 4 * x..row + 4 * x + 4].try_into().unwrap());
                    }
                }
            }
        }
        out
    };
    let before = read(&memory);
    for s in subs {
        let slice = s.row_pitch as usize * s.height as usize;
        let start = s.offset as usize;
        let bytes: Vec<u8> = written[start / 4..start / 4 + slice * s.depth as usize / 4].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(unsafe { cw.copy_into(memory.as_mut_ptr(), s.index, bytes.as_ptr(), s.row_pitch, slice as u32) }, 0);
    }
    (read(&memory), before)
}

fn gather(map: &[u32], src: &[u32], before: &[u32]) -> Vec<u32> {
    map.iter().zip(before).map(|(m, b)| if *m == aliasfill::NONE { *b } else { src[*m as usize] }).collect()
}

fn texels_differing(subs: &[Sub], a: &[u32], b: &[u32]) -> usize {
    let mut n = 0;
    for s in subs {
        for z in 0..s.depth as u64 {
            for y in 0..s.height as u64 {
                let first = ((s.offset + (z * s.height as u64 + y) * s.row_pitch as u64) / 4) as usize;
                n += (0..s.width as usize).filter(|x| a[first + x] != b[first + x]).count();
            }
        }
    }
    n
}

#[test]
fn remap_gives_the_consoles_texels() {
    if !xg_here() {
        println!("skipped: no XG");
        return;
    }
    for &(dim, w, h, a, m) in SHAPES {
        for (wl, rl, wf) in [(0u32, 0u32, 0x300004u32), (0, 0, 0x300005), (0x11b, 0x11b, 0x300004), (0, 0x105, 0x300004)] {
            let (wd, rd) = (tex(dim, w, h, a, m, 42, wf, wl), tex(dim, w, h, a, m, 67, 0x300000, rl));
            if Computer::new(&wd).is_none() || Computer::new(&rd).is_none() {
                println!("{w}x{h}x{a} dim {dim}: XG takes no layout {wl:#x} / {rl:#x} here");
                continue;
            }
            let (subs, total) = layout_of(&rd);
            let map = build_map(&wd, &rd, &subs, total).expect("a map");
            let written = linear(&subs, total, |i| value(i, 1));
            let (expect, before) = console(&wd, &rd, &subs, total, &written);
            let got = gather(&map.entries, &written, &before);
            let differ = texels_differing(&subs, &got, &expect);
            println!(
                "{w}x{h}x{a} dim {dim} mips {m}: writer flags {wf:#x} layout {wl:#x}, reader layout {rl:#x}: same console layout {}; {} of {} reader texels read another writer texel, {} kept from memory; remap vs console: {differ} differ",
                same_console_layout(&wd, &rd),
                map.moved,
                map.texels,
                map.kept
            );
            assert_eq!(differ, 0, "{w}x{h}x{a} dim {dim}");
            if same_console_layout(&wd, &rd) {
                assert_eq!((map.moved, map.kept), (0, 0), "one layout: the map is the identity");
            }
        }
    }
}

#[test]
fn untouched_pairs_are_not_filled() {
    let (w, r, other) = (0x1000_0001usize, 0x1000_0002usize, 0x1000_0003usize);
    assert_eq!(aliasfill::newer_writer(r, &[w, other]), None, "nothing written yet");
    aliasfill::note_write(w);
    let (who, stamp) = aliasfill::newer_writer(r, &[w, other]).expect("the writer's write is new to the reader");
    assert_eq!(who, w);
    aliasfill::synced(r, stamp);
    assert_eq!(aliasfill::newer_writer(r, &[w, other]), None, "filled once per write");
    aliasfill::note_write(w);
    aliasfill::note_write(r);
    assert_eq!(aliasfill::newer_writer(r, &[w, other]), None, "the reader's own write is newer");
    assert_eq!(aliasfill::newer_writer(other, &[]), None);
    aliasfill::forget(w);
    aliasfill::forget(r);
}

struct Rig {
    dev: ID3D12Device,
    queue: ID3D12CommandQueue,
    alloc: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    next: std::cell::Cell<u64>,
    keep: std::cell::RefCell<Vec<ID3D12Resource>>,
}

impl Rig {
    fn new() -> Option<Rig> {
        unsafe {
            let mut dbg: Option<ID3D12Debug> = None;
            if D3D12GetDebugInterface(&mut dbg).is_ok() {
                dbg.unwrap().EnableDebugLayer();
            }
            let mut dev: Option<ID3D12Device> = None;
            D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev).ok()?;
            let dev = dev?;
            let queue: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).ok()?;
            let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).ok()?;
            let list: ID3D12GraphicsCommandList = dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).ok()?;
            let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
            Some(Rig { dev, queue, alloc, list, fence, next: std::cell::Cell::new(1), keep: Default::default() })
        }
    }

    fn run(&self, f: impl FnOnce(&ID3D12GraphicsCommandList)) {
        unsafe {
            f(&self.list);
            self.list.Close().expect("the list closes");
            self.queue.ExecuteCommandLists(&[Some(windows::core::Interface::cast(&self.list).unwrap())]);
            let n = self.next.get();
            self.next.set(n + 1);
            self.queue.Signal(&self.fence, n).unwrap();
            while self.fence.GetCompletedValue() < n {
                std::thread::yield_now();
            }
            self.dev.GetDeviceRemovedReason().expect("the device is not removed");
            self.alloc.Reset().unwrap();
            self.list.Reset(&self.alloc, None).unwrap();
        }
    }

    fn messages(&self) -> Vec<String> {
        let Ok(q) = windows::core::Interface::cast::<ID3D12InfoQueue>(&self.dev) else { return Vec::new() };
        let mut out = Vec::new();
        unsafe {
            for i in 0..q.GetNumStoredMessages() {
                let mut len = 0usize;
                let _ = q.GetMessage(i, None, &mut len);
                let mut buf = vec![0u8; len];
                let m = buf.as_mut_ptr() as *mut D3D12_MESSAGE;
                if q.GetMessage(i, Some(m), &mut len).is_ok() && (*m).Severity.0 <= D3D12_MESSAGE_SEVERITY_WARNING.0 {
                    out.push(std::ffi::CStr::from_ptr((*m).pDescription as *const std::ffi::c_char).to_string_lossy().replace(['\r', '\n'], " "));
                }
            }
            q.ClearStoredMessages();
        }
        out
    }

    fn buffer(&self, bytes: u64, heap: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
        let desc = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: bytes.max(256), Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..Default::default() };
        let mut r: Option<ID3D12Resource> = None;
        unsafe { self.dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut r) }.unwrap();
        r.unwrap()
    }

    fn texture(&self, d: &ResourceDesc, format: DXGI_FORMAT, flags: D3D12_RESOURCE_FLAGS) -> ID3D12Resource {
        let desc = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION(d.dimension as i32), Width: d.width, Height: d.height, DepthOrArraySize: d.depth_or_array_size, MipLevels: d.mip_levels, Format: format, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Flags: flags, ..Default::default() };
        let mut r: Option<ID3D12Resource> = None;
        unsafe { self.dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut r) }.unwrap();
        r.unwrap()
    }

    fn put(&self, t: &ID3D12Resource, texels: &[u32]) {
        unsafe {
            let (subs, total) = aliasfill::footprints(&self.dev, &t.GetDesc());
            let up = self.buffer(total, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ);
            let mut p = std::ptr::null_mut();
            up.Map(0, None, Some(&mut p)).unwrap();
            std::ptr::copy_nonoverlapping(texels.as_ptr() as *const u8, p as *mut u8, total as usize);
            up.Unmap(0, None);
            let format = t.GetDesc().Format;
            self.run(|l| {
                l.ResourceBarrier(&[bb_d3d12::present::barrier(t, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
                for s in &subs {
                    l.CopyTextureRegion(&location(t, s, None), 0, 0, 0, &location(&up, s, Some(format)), None);
                }
                l.ResourceBarrier(&[bb_d3d12::present::barrier(t, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON)]);
            });
        }
    }

    fn get(&self, t: &ID3D12Resource) -> Vec<u32> {
        unsafe {
            let (subs, total) = aliasfill::footprints(&self.dev, &t.GetDesc());
            let back = self.buffer(total, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
            let format = t.GetDesc().Format;
            self.run(|l| {
                l.ResourceBarrier(&[bb_d3d12::present::barrier(t, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                for s in &subs {
                    l.CopyTextureRegion(&location(&back, s, Some(format)), 0, 0, 0, &location(t, s, None), None);
                }
                l.ResourceBarrier(&[bb_d3d12::present::barrier(t, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
            });
            let mut p = std::ptr::null_mut();
            back.Map(0, None, Some(&mut p)).unwrap();
            let v = std::slice::from_raw_parts(p as *const u32, (total / 4) as usize).to_vec();
            back.Unmap(0, None);
            v
        }
    }

    fn upload(&self, bytes: &[u8]) -> Option<(ID3D12Resource, u64)> {
        let up = self.buffer(bytes.len() as u64, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ);
        unsafe {
            let mut p = std::ptr::null_mut();
            up.Map(0, None, Some(&mut p)).ok()?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len());
            up.Unmap(0, None);
        }
        self.keep.borrow_mut().push(up.clone());
        Some((up, 0))
    }
}

fn location(r: &ID3D12Resource, s: &Sub, footprint: Option<DXGI_FORMAT>) -> D3D12_TEXTURE_COPY_LOCATION {
    match footprint {
        Some(format) => D3D12_TEXTURE_COPY_LOCATION {
            pResource: unsafe { std::mem::transmute_copy(r) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT { Offset: s.offset, Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: format, Width: s.width, Height: s.height, Depth: s.depth, RowPitch: s.row_pitch } } },
        },
        None => D3D12_TEXTURE_COPY_LOCATION { pResource: unsafe { std::mem::transmute_copy(r) }, Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: s.index } },
    }
}

fn device_case(rig: &Rig, remap: &Remapper, wd: &ResourceDesc, rd: &ResourceDesc) -> (aliasfill::Way, usize, usize, u64) {
    let wt = rig.texture(wd, DXGI_FORMAT_R32_UINT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    let rt = rig.texture(rd, DXGI_FORMAT_R9G9B9E5_SHAREDEXP, D3D12_RESOURCE_FLAG_NONE);
    let (subs, total) = aliasfill::footprints(&rig.dev, &unsafe { rt.GetDesc() });
    let written = linear(&subs, total, |i| value(i, 3));
    let (expect, before) = console(wd, rd, &subs, total, &written);
    rig.put(&wt, &written);
    rig.put(&rt, &before);
    let map = if same_console_layout(wd, rd) { None } else { Some(remap.gpu_map(build_map(wd, rd, &subs, total).unwrap()).unwrap()) };
    let moved = map.as_ref().map_or(0, |m| m.moved);
    let mut way = None;
    rig.run(|l| way = Some(unsafe { remap.record(l, &wt, &rt, map.as_ref(), true, &|b| rig.upload(b)) }.expect("the fill is recorded")));
    let got = rig.get(&rt);
    let writer_after = rig.get(&wt);
    (way.unwrap(), texels_differing(&subs, &got, &expect), texels_differing(&subs, &writer_after, &written), moved)
}

#[test]
fn same_layout_copy_on_the_gpu() {
    let (Some(rig), true) = (Rig::new(), xg_here()) else {
        println!("skipped: no device or no XG");
        return;
    };
    let remap = Remapper::new(&rig.dev).expect("the remap pass");
    for &(dim, w, h, a, m) in &[(3u32, 960u64, 540u32, 1u16, 1u16), (3, 2048, 456, 1, 4), (3, 128, 128, 6, 1), (4, 128, 128, 8, 1)] {
        let (wd, rd) = (tex(dim, w, h, a, m, 42, 0x300004, 0x11b), tex(dim, w, h, a, m, 67, 0x300000, 0x11b));
        if !same_console_layout(&wd, &rd) {
            println!("{w}x{h}x{a} dim {dim}: XG takes no shared layout here");
            continue;
        }
        let (way, differ, writer_changed, _) = device_case(&rig, &remap, &wd, &rd);
        let msgs = rig.messages();
        println!("{w}x{h}x{a} dim {dim} mips {m}, one layout: {way:?}; {differ} reader texels differ from the console's; writer texels changed {writer_changed}; debug layer: {msgs:?}");
        assert_eq!((way, differ, writer_changed), (aliasfill::Way::Copy, 0, 0));
        assert!(msgs.is_empty(), "{msgs:?}");
    }
}

#[test]
fn other_layouts_remap_on_the_gpu() {
    let (Some(rig), true) = (Rig::new(), xg_here()) else {
        println!("skipped: no device or no XG");
        return;
    };
    let remap = Remapper::new(&rig.dev).expect("the remap pass");
    for &(dim, w, h, a, m, wf) in &[(3u32, 960u64, 540u32, 1u16, 1u16, 0x300004u32), (3, 2560, 1440, 1, 1, 0x300004), (3, 2048, 456, 1, 4, 0x300004), (3, 128, 128, 6, 1, 0x300004), (4, 128, 128, 8, 1, 0x300004), (4, 128, 128, 8, 1, 0x300005), (3, 40, 23, 1, 1, 0x300005)] {
        let (wd, rd) = (tex(dim, w, h, a, m, 42, wf, 0), tex(dim, w, h, a, m, 67, 0x300000, 0));
        let want = if same_console_layout(&wd, &rd) { aliasfill::Way::Copy } else { aliasfill::Way::Remap };
        let (way, differ, writer_changed, moved) = device_case(&rig, &remap, &wd, &rd);
        let msgs = rig.messages();
        println!("{w}x{h}x{a} dim {dim} mips {m}, writer flags {wf:#x}, layouts left to XG: {way:?}, {moved} texels moved; {differ} reader texels differ from the console's; writer texels changed {writer_changed}; debug layer: {msgs:?}");
        assert_eq!((way, differ, writer_changed), (want, 0, 0));
        assert!(msgs.is_empty(), "{msgs:?}");
    }
}
