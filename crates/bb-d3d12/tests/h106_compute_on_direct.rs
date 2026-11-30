
use bb_d3d12::sched::{Op, Value, Work, piece_start, probe_clear, report_after_ms, stall_report, start_on};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

fn device() -> Option<ID3D12Device> {
    let mut dev: Option<ID3D12Device> = None;
    unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev) }.ok()?;
    dev
}

fn queue(dev: &ID3D12Device, t: D3D12_COMMAND_LIST_TYPE, priority: i32) -> ID3D12CommandQueue {
    unsafe { dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: t, Priority: priority, ..Default::default() }) }.unwrap()
}

fn buffers(dev: &ID3D12Device, bytes: u64) -> (ID3D12Resource, ID3D12Resource) {
    let h = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: bytes, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..Default::default() };
    let make = || {
        let mut r: Option<ID3D12Resource> = None;
        unsafe { dev.CreateCommittedResource(&h, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut r) }.unwrap();
        r.unwrap()
    };
    (make(), make())
}

fn copy_list(dev: &ID3D12Device, t: D3D12_COMMAND_LIST_TYPE, dst: &ID3D12Resource, src: &ID3D12Resource, bytes: u64, marked: bool) -> ID3D12GraphicsCommandList {
    unsafe {
        let a: ID3D12CommandAllocator = dev.CreateCommandAllocator(t).unwrap();
        let l: ID3D12GraphicsCommandList = dev.CreateCommandList(0, t, &a, None).unwrap();
        if marked {
            piece_start(&l);
        }
        l.CopyBufferRegion(dst, 0, src, 0, bytes);
        l.Close().unwrap();
        std::mem::forget(a);
        l
    }
}

fn cells(n: usize) -> &'static mut [u64] {
    Box::leak(vec![0u64; n].into_boxed_slice())
}

fn read(c: &u64) -> u64 {
    unsafe { (c as *const u64).read_volatile() }
}

fn wait_until(what: &str, secs: u64, f: impl Fn() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(secs), "{what}: not done after {secs} s");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn compute_queues_are_direct_queues() {
    if bb_d3d12::queue::pc_compute_queues() {
        eprintln!("BLACKBEBE_PC_COMPUTE_QUEUES=1 set: skipped");
        return;
    }
    assert_eq!(bb_d3d12::queue::pc_type(2), D3D12_COMMAND_LIST_TYPE_DIRECT);
    assert_eq!(bb_d3d12::queue::pc_type(0), D3D12_COMMAND_LIST_TYPE_DIRECT);
    assert_eq!(bb_d3d12::queue::pc_type(3), D3D12_COMMAND_LIST_TYPE_COPY);
    assert_eq!(bb_d3d12::queue::pc_type(16), D3D12_COMMAND_LIST_TYPE_COPY);
    let Some(dev) = device() else {
        eprintln!("no D3D12 device: skipped");
        return;
    };
    let t = bb_d3d12::queue::pc_type(2);
    let q = queue(&dev, t, 100);
    let (x, y) = buffers(&dev, 1 << 20);
    let l = copy_list(&dev, t, &y, &x, 1 << 20, false);
    unsafe {
        let f: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        q.ExecuteCommandLists(&[Some(windows::core::Interface::cast(&l).unwrap())]);
        q.Signal(&f, 1).unwrap();
        wait_until("a console compute list on its PC queue", 10, || f.GetCompletedValue() >= 1);
        assert!(dev.GetDeviceRemovedReason().is_ok());
    }
    std::mem::forget((q, l, x, y));
}

#[test]
fn run138_shape_on_direct_queues() {
    let Some(dev) = device() else {
        eprintln!("no D3D12 device: skipped");
        return;
    };
    let t = bb_d3d12::queue::pc_type(2);
    let q0 = queue(&dev, D3D12_COMMAND_LIST_TYPE_DIRECT, 0);
    let (q1, q2) = (queue(&dev, t, 100), queue(&dev, t, 0));
    let (w0, w1, w2) = (start_on("t138 type 0", q0, &dev), start_on("t138 type 2 high", q1, &dev), start_on("t138 type 2", q2, &dev));
    let fill_q = queue(&dev, D3D12_COMMAND_LIST_TYPE_COPY, 0);
    let fill_f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap();
    const MB: u64 = 1 << 20;
    let (x, y) = buffers(&dev, 16 * MB);
    let (u, v) = buffers(&dev, 4 * MB);
    let (r, s) = buffers(&dev, MB);
    let l0 = copy_list(&dev, D3D12_COMMAND_LIST_TYPE_DIRECT, &y, &x, 16 * MB, false);
    let l1 = copy_list(&dev, t, &v, &u, 4 * MB, false);
    let l2 = copy_list(&dev, t, &u, &v, 4 * MB, false);
    let lf = copy_list(&dev, D3D12_COMMAND_LIST_TYPE_COPY, &s, &r, MB, false);
    let c = cells(4);
    let (a0, a1, a2, done) = (&c[0] as *const u64 as u64, &c[1] as *const u64 as u64, &c[2] as *const u64 as u64, &c[3] as *const u64 as u64);
    let started = Instant::now();
    const FRAMES: u64 = 300;
    for n in 1..=FRAMES {
        unsafe {
            fill_q.ExecuteCommandLists(&[Some(windows::core::Interface::cast(&lf).unwrap())]);
            fill_q.Signal(&fill_f, n).unwrap();
        }
        w1.send(Work::WaitFence(fill_f.clone(), n));
        w1.send(Work::Ops(vec![Op::Wait { address: a0, func: 7, reference: n, mask: u64::MAX, bytes: 8 }, Op::Pc(l1.clone()), Op::Write { address: a1, value: Value::Plain(n), bytes: 8 }]));
        w2.send(Work::WaitFence(fill_f.clone(), n));
        w2.send(Work::Ops(vec![Op::Wait { address: a0, func: 7, reference: n, mask: u64::MAX, bytes: 8 }, Op::Pc(l2.clone()), Op::Write { address: a2, value: Value::Plain(n), bytes: 8 }]));
        w0.send(Work::Ops(vec![
            Op::Pc(l0.clone()),
            Op::Write { address: a0, value: Value::Plain(n), bytes: 8 },
            Op::Wait { address: a1, func: 7, reference: n, mask: u64::MAX, bytes: 8 },
            Op::Wait { address: a2, func: 7, reference: n, mask: u64::MAX, bytes: 8 },
            Op::Write { address: done, value: Value::Plain(n), bytes: 8 },
        ]));
    }
    wait_until("300 frames of the run-138 shape on direct queues", 60, || read(&c[3]) == FRAMES);
    eprintln!("run-138 shape: {FRAMES} frames on PC direct queues (one HIGH) in {:.0} ms", started.elapsed().as_secs_f64() * 1000.0);
    assert_eq!((read(&c[0]), read(&c[1]), read(&c[2])), (FRAMES, FRAMES, FRAMES));
    assert!(unsafe { dev.GetDeviceRemovedReason() }.is_ok());
    std::mem::forget((w0, w1, w2, fill_q, l0, l1, l2, lf, x, y, u, v, r, s));
}

#[test]
fn present_work_is_listed() {
    let Some(dev) = device() else {
        eprintln!("no D3D12 device: skipped");
        return;
    };
    report_after_ms(300);
    let q = queue(&dev, D3D12_COMMAND_LIST_TYPE_DIRECT, 0);
    let w = start_on("t106 present", q.clone(), &dev);
    let hold: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap();
    let (x, y) = buffers(&dev, 1 << 20);
    let l = copy_list(&dev, D3D12_COMMAND_LIST_TYPE_DIRECT, &y, &x, 1 << 20, true);
    let raw = windows::core::Interface::as_raw(&l) as usize;
    let c = cells(1);
    let cell = &c[0] as *const u64 as u64;
    let (pq, ph) = (q.clone(), hold.clone());
    w.send(Work::Then(Box::new(move || unsafe {
        let _ = pq.Wait(&ph, 1);
    })));
    w.send(Work::Ops(vec![Op::Pc(l.clone()), Op::Write { address: cell, value: Value::Plain(1), bytes: 8 }]));
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(read(&c[0]), 0, "nothing after the held present may complete");
    let report = stall_report(u64::MAX);
    for line in &report {
        eprintln!("report: {line}");
    }
    let line = report.iter().find(|l| l.starts_with("queue t106 present")).expect("a line for the queue");
    let present = line.find("the layer's own submissions after a drain").expect("the present's work listed unfinished");
    let piece = line.find(&format!("{raw:#x} submitted")).expect("the next piece listed");
    assert!(present < piece, "the present's work comes before the piece: {line}");
    assert!(line.contains("[GPU has not started it]"), "the piece after the held present is not started: {line}");
    assert!(report.iter().any(|l| l.starts_with("PC memory at this report: ")), "the memory line");
    unsafe { hold.Signal(1) }.unwrap();
    wait_until("the held present released", 10, || read(&c[0]) == 1);
    std::thread::sleep(Duration::from_millis(100));
    let after = stall_report(u64::MAX);
    let line = after.iter().find(|l| l.starts_with("queue t106 present")).unwrap();
    assert!(!line.contains("not finished"), "nothing left unfinished once released: {line}");
    report_after_ms(5000);
    assert!(unsafe { dev.GetDeviceRemovedReason() }.is_ok());
    std::mem::forget((w, q, l, x, y));
}

#[test]
fn shader_work_probe() {
    let Some(dev) = device() else {
        eprintln!("no D3D12 device: skipped");
        return;
    };
    for (name, t) in [("direct", D3D12_COMMAND_LIST_TYPE_DIRECT), ("compute", D3D12_COMMAND_LIST_TYPE_COMPUTE)] {
        let ms = probe_clear(&dev, t).unwrap_or_else(|e| panic!("{name}: {e}"));
        eprintln!("unordered-access clear on a new {name} queue: {ms:.2} ms");
        assert!(ms < 2000.0);
    }
    assert!(unsafe { dev.GetDeviceRemovedReason() }.is_ok());
}
