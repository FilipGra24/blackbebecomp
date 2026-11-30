
use bb_d3d12::ring::{CHUNK, Ring, recording};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

fn raw(r: &ID3D12Resource) -> usize {
    r.as_raw() as usize
}

fn buffer(dev: &ID3D12Device, ty: D3D12_HEAP_TYPE, bytes: u64, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    let desc = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: bytes, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..Default::default() };
    let mut r: Option<ID3D12Resource> = None;
    unsafe { dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: ty, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut r) }.unwrap();
    r.unwrap()
}

fn wait(f: &ID3D12Fence, v: u64) {
    unsafe { f.SetEventOnCompletion(v, windows::Win32::Foundation::HANDLE::default()) }.unwrap();
}

#[test]
fn a_chunk_is_written_again_right_after_its_reader_completed() {
    let mut dev: Option<ID3D12Device> = None;
    if unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev) }.is_err() {
        println!("skipped: no device");
        return;
    }
    let dev = dev.unwrap();
    let ring = Ring::new(&dev);
    unsafe {
        let q: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).unwrap();
        let gate: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let worker: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let back = buffer(&dev, D3D12_HEAP_TYPE_READBACK, 4096, D3D12_RESOURCE_STATE_COPY_DEST);
        let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();

        let (a, b) = {
            let _r = recording(0x1000);
            (ring.alloc(CHUNK, 256).unwrap(), ring.alloc(1 << 20, 256).unwrap())
        };
        assert_ne!(raw(&a.res), raw(&b.res));
        std::ptr::write_bytes(a.cpu as *mut u8, 0x5a, 4096);
        let l: ID3D12GraphicsCommandList = dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
        l.CopyBufferRegion(&back, 0, &a.res, a.off, 4096);
        l.Close().unwrap();
        q.Wait(&gate, 1).unwrap();
        q.ExecuteCommandLists(&[Some(l.cast().unwrap())]);
        q.Signal(&worker, 1).unwrap();
        let t = ring.submit(&[0x1000]).expect("list 1 used chunks");
        t.set(&worker, 1);
        ring.release_list(0x1000);
        assert!(!t.is_done());

        let held0 = ring.held().0;
        let c = {
            let _r = recording(0x2000);
            ring.alloc(CHUNK, 256).unwrap()
        };
        assert!(raw(&c.res) != raw(&a.res) && raw(&c.res) != raw(&b.res), "a chunk pending on the GPU was handed out");
        println!("pending: a third chunk made ({} MB held, was {} MB)", ring.held().0 >> 20, held0 >> 20);

        gate.Signal(1).unwrap();
        wait(&worker, 1);
        assert!(t.is_done());
        let held1 = ring.held().0;
        let d = {
            let _r = recording(0x2000);
            ring.alloc(CHUNK, 256).unwrap()
        };
        assert!(raw(&d.res) == raw(&a.res) || raw(&d.res) == raw(&b.res), "the completed chunk was not written again");
        assert_eq!(ring.held().0, held1, "reused, nothing new made");
        assert_eq!(bb_d3d12::present::PRESENTS.load(std::sync::atomic::Ordering::Relaxed), 0, "no frame presented");
        let mut p = std::ptr::null_mut();
        back.Map(0, None, Some(&mut p)).unwrap();
        let got = std::slice::from_raw_parts(p as *const u8, 4096);
        assert!(got.iter().all(|&x| x == 0x5a), "the pending list read changed bytes");
        back.Unmap(0, None);
        println!("completed: chunk written again right after its reader finished, at present 0 ({} MB held)", ring.held().0 >> 20);

        let allocs: Vec<ID3D12CommandAllocator> = (0..20).map(|_| dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap()).collect();
        let start = ring.held().0;
        let mut high = start;
        let mut value = 1u64;
        let mut values = Vec::new();
        for (i, al) in allocs.iter().enumerate() {
            let key = 0x10000 + i;
            let at = {
                let _r = recording(key);
                ring.alloc(24 << 20, 256).unwrap()
            };
            std::ptr::write_bytes(at.cpu as *mut u8, i as u8, 256);
            let l: ID3D12GraphicsCommandList = dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, al, None).unwrap();
            l.CopyBufferRegion(&back, 0, &at.res, at.off, 256);
            l.Close().unwrap();
            q.ExecuteCommandLists(&[Some(l.cast().unwrap())]);
            value += 1;
            q.Signal(&worker, value).unwrap();
            let t = ring.submit(&[key]).unwrap();
            t.set(&worker, value);
            ring.release_list(key);
            values.push(value);
            if values.len() > 3 {
                wait(&worker, values[values.len() - 4]);
            }
            high = high.max(ring.held().0);
        }
        wait(&worker, value);
        println!("burst of 480 MB in 20 lists: ring held at most {} MB (from {} MB); the present rule would hold every chunk (480+ MB) until 16 presents", high >> 20, start >> 20);
        assert!(high <= start + 4 * CHUNK, "held {} MB", high >> 20);
    }
}
