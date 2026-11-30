
use bb_d3d12::resident::CardFill;
use bb_d3d12::ring::Ring;
use bb_d3d12::watched::Versions;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3, IDXGIFactory4};
use windows::core::Interface;

const CS: &str = "ByteAddressBuffer src : register(t0);\nRWByteAddressBuffer dst : register(u0);\n[numthreads(64, 1, 1)]\nvoid main(uint3 id : SV_DispatchThreadID) { dst.Store(id.x * 4, src.Load(id.x * 4)); }\n";

fn desc(width: u64, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: width, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, Flags: flags, ..Default::default() }
}

unsafe fn buffer(dev: &ID3D12Device, ty: D3D12_HEAP_TYPE, width: u64, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    let mut r: Option<ID3D12Resource> = None;
    unsafe { dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: ty, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &desc(width, flags), state, None, &mut r) }.unwrap();
    r.unwrap()
}

fn barrier(r: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    bb_d3d12::present::barrier(r, before, after)
}

fn ws() -> u64 {
    use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    let mut pm = PROCESS_MEMORY_COUNTERS { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    unsafe {
        let _ = K32GetProcessMemoryInfo(windows::Win32::System::Threading::GetCurrentProcess(), &mut pm, pm.cb);
    }
    pm.WorkingSetSize as u64
}

struct Reader {
    dev: ID3D12Device,
    q: ID3D12CommandQueue,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    out: ID3D12Resource,
    back: ID3D12Resource,
    alloc: ID3D12CommandAllocator,
    done: ID3D12Fence,
    n: u64,
}

impl Reader {
    unsafe fn read(&mut self, src: &ID3D12Resource, bytes: u64, fill: &ID3D12Fence, need: u64) -> Vec<u8> {
        unsafe {
            self.alloc.Reset().unwrap();
            let l: ID3D12GraphicsCommandList = self.dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &self.alloc, &self.pso).unwrap();
            l.SetComputeRootSignature(&self.root);
            l.SetComputeRootShaderResourceView(0, src.GetGPUVirtualAddress());
            l.SetComputeRootUnorderedAccessView(1, self.out.GetGPUVirtualAddress());
            l.Dispatch((bytes / 4).div_ceil(64) as u32, 1, 1);
            l.ResourceBarrier(&[barrier(&self.out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            l.CopyBufferRegion(&self.back, 0, &self.out, 0, bytes);
            l.ResourceBarrier(&[barrier(&self.out, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
            l.Close().unwrap();
            self.q.Wait(fill, need).unwrap();
            self.q.ExecuteCommandLists(&[Some(l.cast().unwrap())]);
            self.n += 1;
            self.q.Signal(&self.done, self.n).unwrap();
            self.done.SetEventOnCompletion(self.n, windows::Win32::Foundation::HANDLE::default()).unwrap();
            let mut p = std::ptr::null_mut();
            self.back.Map(0, None, Some(&mut p)).unwrap();
            let v = std::slice::from_raw_parts(p as *const u8, bytes as usize).to_vec();
            self.back.Unmap(0, None);
            v
        }
    }
}

#[test]
fn card_copies_hold_the_titles_bytes_and_see_rewrites() {
    bb_d3d12::dxc::WAIT_FULLY.with(|w| w.set(true));
    if std::env::var_os("H97_DEBUG").is_some() {
        let mut dbg: Option<ID3D12Debug> = None;
        if unsafe { D3D12GetDebugInterface(&mut dbg) }.is_ok() {
            unsafe { dbg.unwrap().EnableDebugLayer() };
        }
    }
    let mut dev: Option<ID3D12Device> = None;
    if unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev) }.is_err() {
        println!("skipped: no device");
        return;
    }
    let dev = dev.unwrap();
    let ring = Ring::new(&dev);
    let fill = CardFill::new(&dev).unwrap();
    const BYTES: u64 = (1 << 20) + 4096;
    let mut mem = vec![0u8; (BYTES + 65536 * 2) as usize];
    let base = mem.as_ptr() as u64;
    let va = base.next_multiple_of(65536) + 12288;
    let off0 = (va - base) as usize;
    for (i, b) in mem[off0..off0 + BYTES as usize].iter_mut().enumerate() {
        *b = (i as u32).wrapping_mul(2654435761).to_le_bytes()[1];
    }
    unsafe {
        let cs = bb_d3d12::dxc::compile(CS, "cs_6_0").expect("the reading shader compiles");
        let params = [
            D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV, Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 0 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
            D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV, Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 0 } }, ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
        ];
        let rs = D3D12_ROOT_SIGNATURE_DESC { NumParameters: 2, pParameters: params.as_ptr(), ..Default::default() };
        let mut blob = None;
        D3D12SerializeRootSignature(&rs, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None).unwrap();
        let blob = blob.unwrap();
        let root: ID3D12RootSignature = dev.CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())).unwrap();
        let pso: ID3D12PipelineState = dev
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC { pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())), CS: D3D12_SHADER_BYTECODE { pShaderBytecode: cs.as_ptr() as *const _, BytecodeLength: cs.len() }, ..Default::default() })
            .unwrap();
        let mut reader = Reader {
            dev: dev.clone(),
            q: dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).unwrap(),
            root,
            pso,
            out: buffer(&dev, D3D12_HEAP_TYPE_DEFAULT, BYTES, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
            back: buffer(&dev, D3D12_HEAP_TYPE_READBACK, BYTES, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST),
            alloc: dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap(),
            done: dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap(),
            n: 0,
        };

        let copy = buffer(&dev, D3D12_HEAP_TYPE_DEFAULT, BYTES.next_multiple_of(65536), D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON);
        let mut versions = Versions::default();
        let mut held: Vec<u64> = Vec::new();
        let fill_once = |versions: &Versions, held: &mut Vec<u64>| -> (u64, u64) {
            let (got, v) = fill
                .record(&copy, |l| {
                    versions.bring_runs(va, BYTES, held, &mut |off, len| {
                        let at = ring.alloc(len.next_multiple_of(256), 256)?;
                        l.CopyBufferRegion(&copy, off, &at.res, at.off, len);
                        Some(at.cpu as *mut u8)
                    })
                })
                .unwrap();
            fill.flush(v, &ring);
            (got.expect("ring room"), v)
        };
        versions.update(va, BYTES);
        let (copied, v1) = fill_once(&versions, &mut held);
        assert_eq!(copied, BYTES, "the first fill copies the whole view");
        let got = reader.read(&copy, BYTES, fill.fence(), v1);
        assert!(got == mem[off0..off0 + BYTES as usize], "the shader read other bytes than the title's");
        println!("first fill: {copied} bytes in card memory, read by a shader exactly (fill value {v1})");

        let page = (va - va % 65536) + 2 * 65536;
        let p0 = (page - base) as usize;
        for b in &mut mem[p0..p0 + 65536] {
            *b ^= 0xa5;
        }
        let before = held.clone();
        versions.update(va, BYTES);
        assert_ne!(held, versions.ver, "the rewritten chunk has a new version");
        let (copied, v2) = fill_once(&versions, &mut held);
        assert_eq!(copied, 65536, "only the rewritten chunk is copied again");
        assert_eq!(held.iter().zip(&before).filter(|(a, b)| a != b).count(), 1);
        let got = reader.read(&copy, BYTES, fill.fence(), v2);
        assert!(got == mem[off0..off0 + BYTES as usize], "the rewrite was not seen, or other bytes changed");
        println!("rewrite between frames: {copied} bytes copied again (fill value {v2}); the shader sees the new bytes and the rest unchanged");
        versions.update(va, BYTES);
        assert_eq!(held, versions.ver, "nothing changed since: nothing to copy");
        if let Ok(q) = dev.cast::<ID3D12InfoQueue>() {
            let mut bad = Vec::new();
            for i in 0..q.GetNumStoredMessages() {
                let mut len = 0usize;
                let _ = q.GetMessage(i, None, &mut len);
                let mut buf = vec![0u64; len.div_ceil(8)];
                let m = buf.as_mut_ptr() as *mut D3D12_MESSAGE;
                if q.GetMessage(i, Some(m), &mut len).is_ok() && (*m).Severity.0 <= D3D12_MESSAGE_SEVERITY_WARNING.0 {
                    bad.push(format!("severity {} id {}: {}", (*m).Severity.0, (*m).ID.0, std::ffi::CStr::from_ptr((*m).pDescription as *const std::ffi::c_char).to_string_lossy()));
                }
            }
            println!("debug layer: {} messages stored, {} warnings or worse{}", q.GetNumStoredMessages(), bad.len(), bad.iter().map(|b| format!("
  {b}")).collect::<String>());
            assert!(!bad.iter().any(|b| b.starts_with("severity 0") || b.starts_with("severity 1")), "errors from the debug layer");
        }
    }
}

#[test]
fn card_copies_cost_no_system_memory() {
    const MB: u64 = 1 << 20;
    let mut dev: Option<ID3D12Device> = None;
    if unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev) }.is_err() {
        println!("skipped: no device");
        return;
    }
    let dev = dev.unwrap();
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory1().unwrap();
        let adapter: IDXGIAdapter3 = factory.EnumAdapterByLuid(dev.GetAdapterLuid()).unwrap();
        let usage = || {
            let mut m = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            let mut l = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut m).unwrap();
            adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut l).unwrap();
            (m.CurrentUsage as i64, l.CurrentUsage as i64, ws() as i64)
        };
        let src = vec![0x3cu8; (32 * MB) as usize];
        let a = usage();
        let mut upload = Vec::new();
        for _ in 0..4 {
            let r = buffer(&dev, D3D12_HEAP_TYPE_UPLOAD, 32 * MB, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
            let mut p = std::ptr::null_mut();
            r.Map(0, None, Some(&mut p)).unwrap();
            std::ptr::copy_nonoverlapping(src.as_ptr(), p as *mut u8, src.len());
            upload.push(r);
        }
        let b = usage();
        drop(upload);
        let ring = Ring::new(&dev);
        let fill = CardFill::new(&dev).unwrap();
        let c = usage();
        let mut card = Vec::new();
        let mut last = 0;
        for _ in 0..4 {
            let r = buffer(&dev, D3D12_HEAP_TYPE_DEFAULT, 32 * MB, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON);
            let (_, v) = fill
                .record(&r, |l| {
                    let at = ring.alloc(32 * MB, 256).unwrap();
                    std::ptr::copy_nonoverlapping(src.as_ptr(), at.cpu as *mut u8, src.len());
                    l.CopyBufferRegion(&r, 0, &at.res, at.off, 32 * MB);
                })
                .unwrap();
            fill.flush(v, &ring);
            fill.fence().SetEventOnCompletion(v, windows::Win32::Foundation::HANDLE::default()).unwrap();
            last = v;
            card.push(r);
        }
        let d = usage();
        let mb = |x: i64| x as f64 / MB as f64;
        println!(
            "4 x 32 MB copies: upload heaps (before) system memory {:+.0} MB, card {:+.0} MB, working set {:+.0} MB; card memory (H97) system memory {:+.0} MB, card {:+.0} MB, working set {:+.0} MB (ring held {} MB: 1 chunk reused by every fill once done; {last} fills)",
            mb(b.0 - a.0),
            mb(b.1 - a.1),
            mb(b.2 - a.2),
            mb(d.0 - c.0),
            mb(d.1 - c.1),
            mb(d.2 - c.2),
            ring.held().0 >> 20
        );
        assert!(d.0 - c.0 < (b.0 - a.0) / 2, "card copies should not take system memory like the upload heaps");
    }
}
