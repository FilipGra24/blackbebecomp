
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

const THREADS: u32 = 256;
const OUT: u32 = 20;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as u32
    }
    fn below(&mut self, n: u32) -> u32 {
        self.next() % n
    }
}

fn vexpr(r: &mut Rng) -> String {
    let (a, b, c) = (r.below(8), r.below(8), r.below(8));
    let s = r.below(4);
    match r.below(9) {
        0 => format!("asuint(asfloat(v{a}) * asfloat(v{b}))"),
        1 => format!("asuint(mad(asfloat(v{a}), asfloat(s{s}), asfloat(v{c})))"),
        2 => format!("v{a} + (v{b} ^ s{s})"),
        3 => format!("(v{a} >> (s{s} & 31u)) | (v{c} << 3u)"),
        4 => format!("asuint(asfloat(v{a}) + 1.5f)"),
        5 => format!("bb_in.Load(((v{a} ^ s{s}) & 1023u) * 4u)"),
        6 => format!("f32tof16(asfloat(v{a})) | (v{b} << 16)"),
        7 => format!("v{a} < v{b} ? v{c} : s{s}"),
        _ => format!("asuint(sqrt(abs(asfloat(v{a}))) - asfloat(v{b}))"),
    }
}

fn guard(r: &mut Rng, body: &mut String) {
    body.push_str("    if (bb_ex) {\n");
    let mut declared = false;
    for _ in 0..1 + r.below(2) {
        if !declared && r.below(4) == 0 {
            declared = true;
            let c = r.below(2);
            body.push_str(&format!("        uint c{c} = {};\n", vexpr(r)));
            body.push_str(&format!("        v{} = c{c} + v{};\n", r.below(8), r.below(8)));
        } else {
            body.push_str(&format!("        v{} = {};\n", r.below(8), vexpr(r)));
        }
    }
    body.push_str("    }\n");
}

fn body(r: &mut Rng) -> String {
    let mut b = String::new();
    let mut depth = 0;
    for _ in 0..120 {
        match r.below(20) {
            0..=10 => guard(r, &mut b),
            11 | 12 => b.push_str(&format!("    s{} = s{} * 3u + {}u;\n", r.below(4), r.below(4), r.below(100))),
            13 => b.push_str(&format!("    scc = (s{} != 0u) ? 1u : 0u;\n", r.below(4))),
            14 => {
                let k = r.below(6);
                b.push_str(&format!("    lm{k} = bb_ex && (v{} < v{});\n", r.below(8), r.below(8)));
                if r.below(2) == 0 {
                    b.push_str(&format!("    bb_ex = lm{k};\n"));
                }
            }
            15 => b.push_str("    bb_ex = true;\n"),
            16 if depth < 2 => {
                b.push_str(&format!("    if (s{} > {}u) {{\n", r.below(4), r.below(1000)));
                depth += 1;
            }
            17 if depth > 0 => {
                b.push_str("    }\n");
                depth -= 1;
            }
            18 => {
                b.push_str(&format!("    if (bb_ex) {{\n        v{} = {};\n    }} else {{\n        v{} = {};\n    }}\n", r.below(8), vexpr(r), r.below(8), vexpr(r)));
            }
            _ => {
                b.push_str(&format!("    if (bb_ex) {{\n        lm{} = bb_ex && (v{} != 0u);\n    }}\n", r.below(6), r.below(8)));
            }
        }
    }
    for _ in 0..depth {
        b.push_str("    }\n");
    }
    b
}

fn shader(body: &str) -> String {
    let mut h = String::from("RWByteAddressBuffer bb_out : register(u0);\nByteAddressBuffer bb_in : register(t0);\n[RootSignature(\"UAV(u0), SRV(t0)\")]\n[numthreads(64, 1, 1)]\nvoid main(uint3 tid : SV_DispatchThreadID) {\n");
    for k in 0..8 {
        h.push_str(&format!("    uint v{k} = bb_in.Load(((tid.x * 8u + {k}u) & 1023u) * 4u);\n"));
    }
    for k in 0..4 {
        h.push_str(&format!("    uint s{k} = bb_in.Load({}u);\n", 4096 + k * 4));
    }
    for k in 0..6 {
        h.push_str(&format!("    bool lm{k} = false;\n"));
    }
    h.push_str("    uint scc = 0u;\n    bool bb_ex = (v0 & 3u) != 0u;\n");
    h.push_str(body);
    h.push_str(&format!("    uint o = tid.x * {}u;\n", OUT * 4));
    for k in 0..8 {
        h.push_str(&format!("    bb_out.Store(o + {}u, v{k});\n", k * 4));
    }
    for k in 0..4 {
        h.push_str(&format!("    bb_out.Store(o + {}u, s{k});\n", 32 + k * 4));
    }
    for k in 0..6 {
        h.push_str(&format!("    bb_out.Store(o + {}u, lm{k} ? 1u : 0u);\n", 48 + k * 4));
    }
    h.push_str("    bb_out.Store(o + 72u, scc);\n    bb_out.Store(o + 76u, bb_ex ? 1u : 0u);\n}\n");
    h
}

fn buffer(dev: &ID3D12Device, bytes: u64, heap: D3D12_HEAP_TYPE, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    let d = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: bytes, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, Flags: flags, ..Default::default() };
    let mut r: Option<ID3D12Resource> = None;
    unsafe { dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &d, state, None, &mut r) }.unwrap();
    r.unwrap()
}

fn run(dev: &ID3D12Device, queue: &ID3D12CommandQueue, hlsl: &str, input: &ID3D12Resource) -> Vec<u32> {
    let dxil = bb_d3d12::dxc::compile(hlsl, "cs_6_6").unwrap_or_else(|e| panic!("did not compile: {e}\n{hlsl}"));
    let bytes = (THREADS * OUT * 4) as u64;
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
        list.SetComputeRootShaderResourceView(1, input.GetGPUVirtualAddress());
        list.Dispatch(THREADS / 64, 1, 1);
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
        let v = std::slice::from_raw_parts(p as *const u32, (THREADS * OUT) as usize).to_vec();
        back.Unmap(0, None);
        v
    }
}

#[test]
#[ignore]
fn joined_guards_compute_the_same_on_the_card() {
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
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    let input = buffer(&dev, 4096 + 16, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
    unsafe {
        let mut p = std::ptr::null_mut();
        input.Map(0, None, Some(&mut p)).unwrap();
        for k in 0..1028 {
            (p as *mut u32).add(k).write(r.next() ^ (r.next() << 16));
        }
        input.Unmap(0, None);
    }
    let (mut programs, mut joins, mut words) = (0, 0usize, 0usize);
    for _ in 0..40 {
        let b = body(&mut r);
        let Some(j) = bb_shader::translate::join_guards(&b) else { continue };
        joins += b.matches("if (bb_ex) {").count() - j.matches("if (bb_ex) {").count();
        let (x, y) = (run(&dev, &queue, &shader(&b), &input), run(&dev, &queue, &shader(&j), &input));
        let bad: Vec<usize> = (0..x.len()).filter(|k| x[*k] != y[*k]).collect();
        assert!(bad.is_empty(), "{} of {} dwords differ (first at thread {}, register {})\n--- as written:\n{}\n--- joined:\n{}", bad.len(), x.len(), bad[0] as u32 / OUT, bad[0] as u32 % OUT, shader(&b), shader(&j));
        programs += 1;
        words += x.len();
    }
    println!("{programs} random bodies, {joins} guards joined away, {words} dwords read back: all equal bit for bit");
    assert!(programs >= 30 && joins > 1000);
}
