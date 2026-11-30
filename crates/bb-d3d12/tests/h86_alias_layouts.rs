use bb_d3d12::resource::{ResourceDesc, same_console_layout};
use bb_d3d12::xg::{Computer, layout};

fn tex(w: u64, h: u32, a: u16, mips: u16, format: u32, flags: u32, lay: u32) -> ResourceDesc {
    ResourceDesc { dimension: 3, alignment: 0, width: w, height: h, depth_or_array_size: a, mip_levels: mips, format, sample_count: 1, sample_quality: 0, layout: lay, flags }
}

const SHAPES: &[(u64, u32, u16, u16)] = &[
    (1280, 720, 1, 1),
    (2048, 512, 1, 1),
    (2304, 576, 1, 1),
    (1280, 320, 1, 1),
    (768, 192, 1, 1),
    (2048, 456, 1, 4),
    (2560, 1440, 1, 1),
    (960, 540, 1, 1),
    (128, 128, 8, 1),
    (128, 128, 6, 1),
    (40, 23, 1, 1),
    (80, 45, 1, 1),
    (160, 90, 1, 1),
    (320, 180, 1, 1),
    (640, 360, 1, 1),
    (192, 108, 1, 1),
    (32, 32, 1, 1),
    (2048, 2048, 1, 1),
];

fn xg_here() -> bool {
    Computer::new(&tex(4, 4, 1, 1, 28, 0, 0)).is_some()
}

#[test]
fn layouts_left_to_xg_differ_for_every_measured_pair() {
    if !xg_here() {
        println!("skipped: no XG");
        return;
    }
    for &(w, h, a, m) in SHAPES {
        for written in [0x300004u32, 0x300005] {
            let (uav, srv) = (tex(w, h, a, m, 42, written, 0), tex(w, h, a, m, 67, 0x300000, 0));
            let (cu, cs) = (Computer::new(&uav).unwrap(), Computer::new(&srv).unwrap());
            println!("{w}x{h}x{a} mips {m}: R32_UINT flags {written:#x} {:?} block {:?} / R9G9B9E5 {:?} block {:?}", layout(&uav), cu.swizzle_block(0), layout(&srv), cs.swizzle_block(0));
            assert!(!same_console_layout(&uav, &srv), "{w}x{h}x{a}: XG lays the pair out alike");
            assert_eq!(cs.swizzle_block(0), Some([12, 32, 32, 1]));
        }
    }
}

#[test]
fn one_named_layout_or_one_set_of_flags_is_the_same_bytes() {
    if !xg_here() {
        println!("skipped: no XG");
        return;
    }
    for &(w, h, a, m) in SHAPES {
        for lay in [0x11bu32, 0x105] {
            let (uav, srv) = (tex(w, h, a, m, 42, 0x300004, lay), tex(w, h, a, m, 67, 0x300000, lay));
            if Computer::new(&uav).is_none() || Computer::new(&srv).is_none() {
                println!("{w}x{h}x{a}: XG takes no layout {lay:#x} here");
                continue;
            }
            assert!(same_console_layout(&uav, &srv), "{w}x{h}x{a} layout {lay:#x}: XG places them differently");
        }
        let (a1, b1) = (tex(w, h, a, m, 42, 0x300004, 0), tex(w, h, a, m, 67, 0x300004, 0));
        assert!(same_console_layout(&a1, &b1), "{w}x{h}x{a}: the format alone changes XG's layout");
    }
}

#[test]
fn reading_through_another_layout_scrambles_in_blocks() {
    if !xg_here() {
        println!("skipped: no XG");
        return;
    }
    let (w, h) = (960u64, 540u32);
    let run = |write: ResourceDesc, read: ResourceDesc| -> (usize, usize, f64) {
        let (cw, cr) = (Computer::new(&write).unwrap(), Computer::new(&read).unwrap());
        let size = layout(&write).unwrap().size.max(layout(&read).unwrap().size) as usize;
        let pitch = (w * 4).next_multiple_of(256) as usize;
        let mut linear = vec![0u8; pitch * h as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                linear[y * pitch + x * 4..y * pitch + x * 4 + 4].copy_from_slice(&((y as u32) << 16 | x as u32).to_le_bytes());
            }
        }
        let mut tiled = vec![0u8; size];
        let mut back = vec![0u8; pitch * h as usize];
        unsafe {
            assert_eq!(cw.copy_into(tiled.as_mut_ptr(), 0, linear.as_ptr(), pitch as u32, (pitch * h as usize) as u32), 0);
            assert_eq!(cr.copy_from(back.as_mut_ptr(), 0, tiled.as_ptr(), pitch as u32, (pitch * h as usize) as u32), 0);
        }
        let (mut wrong, mut sources) = (0usize, Vec::new());
        for by in (0..h as usize).step_by(32) {
            for bx in (0..w as usize).step_by(32) {
                let mut from = std::collections::HashSet::new();
                for y in by..(by + 32).min(h as usize) {
                    for x in bx..(bx + 32).min(w as usize) {
                        let v = u32::from_le_bytes(back[y * pitch + x * 4..y * pitch + x * 4 + 4].try_into().unwrap());
                        if v != ((y as u32) << 16 | x as u32) {
                            wrong += 1;
                        }
                        from.insert(((v >> 16) as usize / 32, (v & 0xffff) as usize / 32));
                    }
                }
                sources.push(from.len());
            }
        }
        let blocks = sources.len();
        (wrong, blocks, sources.iter().sum::<usize>() as f64 / blocks as f64)
    };
    let total = (w * h as u64) as usize;
    let (wrong, blocks, from) = run(tex(w, h as u32, 1, 1, 42, 0x300004, 0), tex(w, h as u32, 1, 1, 67, 0x300000, 0));
    println!("layouts left to XG: {wrong} of {total} texels read from another place; each of {blocks} 32x32 blocks read holds texels of {from:.1} written blocks on average");
    assert!(wrong > total / 2, "{wrong} of {total}");
    let (wrong, _, from) = run(tex(w, h as u32, 1, 1, 42, 0x300004, 0x11b), tex(w, h as u32, 1, 1, 67, 0x300000, 0x11b));
    println!("one named layout (64KB_R_X): {wrong} of {total} texels read from another place ({from:.1} written blocks a block)");
    assert_eq!(wrong, 0);
}
