
use super::h59::{reads, writes, V};
use super::{Error, Tx};
use crate::decode::{Format, Instr, Operand};

thread_local! {
    static OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn off() -> bool {
    OFF.with(|o| o.get()) || std::env::var_os("BLACKBEBE_H94_OFF").is_some_and(|v| v == "1")
}

#[cfg(test)]
pub(super) fn without<T>(f: impl FnOnce() -> T) -> T {
    let prev = OFF.with(|o| o.replace(true));
    let r = f();
    OFF.with(|o| o.set(prev));
    r
}

#[derive(Clone, Debug)]
pub(super) struct Cand {
    writer: Instr,
    v: u32,
    sregs: Vec<u32>,
    ex: Option<u32>,
    next: usize,
}

#[derive(Clone, Default)]
pub(super) struct H94 {
    cand: Option<Cand>,
    ready: Option<Cand>,
    using: Option<Cand>,
    pub(super) count: u32,
}

fn scalar_writer(i: &Instr, wave32: bool) -> Option<(u32, Vec<u32>)> {
    let n = i.name;
    let srcs: Vec<Operand> = match i.format {
        Format::Vop1 if !matches!(i.bits(8, 0), 233 | 234 | 249 | 250) => vec![i.src(8, 0)],
        Format::Vop3a if i.op >= 256 && i.bits(14, 11) == 0 => vec![i.src(40, 32), i.src(49, 41), i.src(58, 50)],
        _ => return None,
    };
    let lane_bound = ["V_MBCNT", "V_READLANE", "V_WRITELANE", "V_READFIRSTLANE", "V_MOVREL", "V_SWAP", "V_PERMLANE", "V_INTERP", "V_CNDMASK", "_CO_", "ADDC", "SUBB", "V_DIV_FMAS", "FMAC", "MAC_", "V_NOP", "V_PIPEFLUSH", "V_CLREXCP", "16", "64", "V_CMP", "V_LDEXP_F64", "V_TRIG"];
    if lane_bound.iter().any(|p| n.contains(p)) {
        return None;
    }
    if !srcs.iter().all(|o| matches!(o, Operand::Sgpr(s) if *s < 106) || matches!(o, Operand::Int(_) | Operand::Float(_) | Operand::Literal(_))) {
        return None;
    }
    let d = match i.format {
        Format::Vop1 => i.bits(24, 17),
        _ => i.bits(7, 0),
    };
    if writes(i)? != vec![V + d] {
        return None;
    }
    let sregs: Vec<u32> = reads(i, wave32).into_iter().filter(|r| !matches!(r, 126 | 127)).collect();
    if !sregs.iter().all(|r| *r < 106) {
        return None;
    }
    Some((d, sregs))
}

fn writes_memory(i: &Instr) -> bool {
    match i.format {
        Format::Mubuf | Format::Mtbuf | Format::Mimg | Format::Ds | Format::Flat | Format::Global | Format::Scratch | Format::Exp => true,
        Format::Smem => !i.name.contains("LOAD"),
        _ => false,
    }
}

impl Tx {
    pub(super) fn h94_before(&mut self, i: &Instr) {
        self.h94.ready = None;
        self.h94.using = None;
        let Some(c) = self.h94.cand.take() else { return };
        if off() || i.at != c.next {
            return;
        }
        if i.name == "V_READFIRSTLANE_B32" && i.src(8, 0) == Operand::Vgpr(c.v as u8) {
            self.h94.ready = Some(c);
            return;
        }
        let Some(w) = writes(i) else { return };
        if writes_memory(i) || w.iter().any(|r| *r == V + c.v || matches!(r, 126 | 127) || c.sregs.contains(r)) {
            return;
        }
        let next = i.at + 4 * i.words.len();
        self.h94.cand = Some(Cand { next, ..c });
    }

    pub(super) fn h94_after(&mut self, i: &Instr, ok: bool) {
        self.h94.ready = None;
        if off() || !ok || !self.divergent_here() || !self.rename.is_empty() {
            return;
        }
        let Some((v, sregs)) = scalar_writer(i, self.wave32) else { return };
        let ex = if self.masked {
            match self.ex_id {
                Some(e) => Some(e),
                None => return,
            }
        } else {
            None
        };
        self.h94.cand = Some(Cand { writer: i.clone(), v, sregs, ex, next: i.at + 4 * i.words.len() });
    }

    pub(super) fn h94_end(&mut self) {
        self.h94.cand = None;
    }

    pub(super) fn h94_first_lane(&mut self) -> bool {
        if off() || self.wave32 || !self.masked {
            return false;
        }
        let Some(c) = self.h94.ready.take() else { return false };
        if c.ex.is_some() && c.ex != self.ex_id {
            return false;
        }
        self.h94.using = Some(c);
        true
    }

    pub(super) fn h94_read(&mut self, i: &Instr, d: u32) -> Result<bool, Error> {
        let Some(c) = self.h94.using.take() else { return Ok(false) };
        let t = format!("rf{}_{}", i.at, self.body.len());
        self.line(format!("uint {t} = 0u;"));
        self.line("{".into());
        let saved = std::mem::replace(&mut self.rename, vec![(c.v, t.clone())]);
        let r = self.step(&c.writer);
        self.rename = saved;
        r?;
        self.line("}".into());
        self.line(format!("s{d} = {t}; // H94: every lane on wrote it"));
        self.h94.count += 1;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{translate, Stage};

    fn run(words: &[u32]) -> Result<String, String> {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let ins = crate::decode::decode(&bytes).map_err(|e| e.what)?;
        translate(Stage::Pixel, &ins, &[(4, 4)]).map(|t| t.hlsl(0)).map_err(|e| e.0)
    }

    fn compiles(name: &str, hlsl: &str) {
        let dxc = std::path::Path::new("C:/Program Files (x86)/Windows Kits/10/bin/10.0.26100.0/x64/dxc.exe");
        if !dxc.exists() {
            return;
        }
        let file = std::env::temp_dir().join(format!("bb_h94_{name}.hlsl"));
        std::fs::write(&file, hlsl).unwrap();
        let out = std::process::Command::new(dxc).args(["-nologo", "-T", "ps_6_6", "-E", "main", "-HV", "2021"]).arg(&file).arg("-Fo").arg(file.with_extension("dxil")).output().unwrap();
        assert!(out.status.success(), "{name}: {}\n{hlsl}", String::from_utf8_lossy(&out.stderr));
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_file(file.with_extension("dxil"));
    }

    fn program(between: &[u32]) -> Vec<u32> {
        let mut w = vec![
            0xBE8A_047E,
            0xBE94_0380,
            0xBEB4_0304,
            0x7E34_0300,
            0xBF09_3414,
            0xBF84_0002,
            0x7E10_02C1,
            0xBF82_000D,
            0x8015_1405,
            0x8016_C106,
            0xD559_0008, 0x0059_0015,
        ];
        w.extend(between);
        w.extend([
            0x7E2E_0508,
            0x8017_1717,
            0x7E1E_0217,
            0xBE96_047E,
            0x7C28_34F2,
            0x7E10_0214,
            0x8A96_7E16,
            0xBF84_0003,
            0xBEFE_0416,
            0x8014_8114,
            0x0634_34F2,
        ]);
        let here = w.len() as i32 + 1;
        w.push(0xBF82_0000 | ((4 - here) as u32 & 0xFFFF));
        let out = w.len() as i32;
        w[7] = 0xBF82_0000 | ((out - 8) as u32 & 0xFFFF);
        let scc0 = w.iter().rposition(|x| *x == 0xBF84_0003).unwrap() as i32;
        w[scc0 as usize] = 0xBF84_0000 | ((out - scc0 - 1) as u32 & 0xFFFF);
        w.extend([
            0xBEFE_040A,
            0x7E00_0308,
            0x7E02_030F,
            0xF800_180F, 0x0302_0100,
            0xBF81_0000,
        ]);
        w
    }

    #[test]
    fn first_lane_of_a_scalar_value_is_that_value() {
        let w = program(&[]);
        let h = run(&w).unwrap_or_else(|e| panic!("{e}"));
        assert!(h.contains("// H94: every lane on wrote it"), "{h}");
        compiles("scalar_value", &h);
        let e = super::without(|| run(&w)).expect_err("stops without the rule");
        assert!(e.contains("V_READFIRSTLANE_B32 in a loop that lanes leave at different passes"), "{e}");
    }

    #[test]
    fn a_source_written_between_ends_it() {
        let w = program(&[0x8015_8115]);
        let e = run(&w).expect_err("refused");
        assert!(e.contains("V_READFIRSTLANE_B32 in a loop that lanes leave at different passes"), "{e}");
    }

    #[test]
    fn the_vgpr_written_between_ends_it() {
        let w = program(&[0x7E10_0300]);
        let e = run(&w).expect_err("refused");
        assert!(e.contains("V_READFIRSTLANE_B32 in a loop that lanes leave at different passes"), "{e}");
    }

    #[test]
    fn other_scalar_work_between_keeps_it() {
        let w = program(&[0x8018_8119]);
        let h = run(&w).unwrap_or_else(|e| panic!("{e}"));
        assert!(h.contains("// H94: every lane on wrote it"), "{h}");
    }
}

#[cfg(test)]
mod stale_mask_tests {
    use crate::translate::translate_compute_wave;

    const RSRC2: u32 = 8 << 1 | 1 << 7 | 1 << 11;

    fn run(words: &[u32]) -> Result<String, String> {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let ins = crate::decode::decode(&bytes).map_err(|e| e.what)?;
        let t = translate_compute_wave(&ins, RSRC2, [64, 1, 1], false, false).map_err(|e| e.0)?;
        Ok(t.hlsl(0))
    }

    fn program(high: u32) -> Vec<u32> {
        vec![
            0xD4C4_0014, 0x0002_0004,
            high,
            0xBEFE_0414,
            0x7E02_0281,
            0xBEFE_04C1,
            0xBF81_0000,
        ]
    }

    #[test]
    fn a_mask_whose_high_half_was_written_over_is_not_exec() {
        let r = run(&program(0xBE95_0380));
        match &r {
            Err(e) => assert!(e.contains("EXEC set from Mask(0)"), "{e}"),
            Ok(h) => panic!("the pair s[20:21] translated as the compare's whole mask:\n{h}"),
        }
        let h = run(&program(0xBF80_0000)).unwrap_or_else(|e| panic!("{e}"));
        assert!(h.contains("bb_ex = lm"), "{h}");
    }
}

#[cfg(test)]
mod scan {
    use crate::decode::{decode, Format, Operand};

    #[test]
    #[ignore]
    fn h94_scan() {
        let (Some(dir), Some(out)) = (std::env::var_os("BLACKBEBE_CORPUS"), std::env::var_os("BLACKBEBE_H94_SCAN")) else { return };
        let mut ids = std::collections::BTreeSet::new();
        let (mut n1, mut n2, mut n3) = (0, 0, 0);
        for e in std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()) {
            let f = e.file_name().to_string_lossy().into_owned();
            let Some((id, kind)) = f.trim_end_matches(".bin").split_once('_') else { continue };
            if !(kind == "cs" || kind.ends_with("_isa")) {
                continue;
            }
            let mut code = std::fs::read(e.path()).unwrap();
            if code.starts_with(b"DXBC") {
                match crate::xbox::isa(&code) {
                    Ok((c, _)) => code = c,
                    _ => continue,
                }
            }
            let Ok(ins) = decode(&code) else { continue };
            let odd_w: std::collections::BTreeSet<u32> = ins
                .iter()
                .filter(|i| matches!(i.format, Format::Sop1 | Format::Sop2 | Format::Sopk) && !i.name.contains("64") && !i.name.starts_with("S_CMP") || i.name == "V_READFIRSTLANE_B32" || i.name == "V_READLANE_B32" || i.format == Format::Smem)
                .map(|i| match i.format {
                    Format::Vop1 => i.bits(24, 17),
                    Format::Vop3a | Format::Vop3b => i.bits(7, 0),
                    Format::Smem => i.bits(12, 6),
                    _ => i.bits(22, 16),
                })
                .collect();
            let pair_read = ins.iter().any(|i| {
                kind == "cs" && matches!(i.format, Format::Sop1 | Format::Sop2) && i.name.contains("64") && (i.bits(22, 16) == 126 || i.name.contains("EXEC")) && [i.src(7, 0), i.src(15, 8)].iter().any(|o| matches!(o, Operand::Sgpr(n) if odd_w.contains(&(*n as u32 + 1))) || (matches!(o, Operand::VccLo) && odd_w.contains(&107)))
            });
            let rfl = kind != "cs" && ins.iter().any(|i| i.name == "V_READFIRSTLANE_B32");
            let ab = ins.iter().any(|i| i.name == "V_ALIGNBYTE_B32");
            n1 += rfl as u32;
            n2 += pair_read as u32;
            n3 += ab as u32;
            if rfl || pair_read || ab {
                ids.insert(id.to_string());
            }
        }
        println!("H94SCAN readfirstlane outside compute {n1}, pair read after a 32-bit write {n2}, alignbyte {n3}: {} pipelines", ids.len());
        std::fs::write(out, ids.into_iter().map(|s| s + "\n").collect::<String>()).unwrap();
    }
}
