
use super::h59::{reads, writes, SCC, V};
use super::{err, Error, Tx, S};
use crate::decode::{Format, Instr, Operand};
use std::collections::BTreeMap;

thread_local! {
    static OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn off() -> bool {
    OFF.with(|o| o.get()) || std::env::var_os("BLACKBEBE_H85_OFF").is_some_and(|v| v == "1")
}

#[cfg(test)]
pub(super) fn without<T>(f: impl FnOnce() -> T) -> T {
    let prev = OFF.with(|o| o.replace(true));
    let r = f();
    OFF.with(|o| o.set(prev));
    r
}

#[derive(Clone, Debug)]
enum Act {
    Skip(Vec<u32>),
    As(Vec<u32>, Vec<u32>),
    Then(Vec<u32>),
    Own { d: u32, x: u32 },
}

#[derive(Clone, Default)]
pub(super) struct H85 {
    plan: BTreeMap<usize, (usize, &'static str, Act)>,
    taken: BTreeMap<usize, bool>,
    pub(super) count: u32,
    bypass: bool,
}

fn touches(i: &Instr, wave32: bool) -> Option<Vec<u32>> {
    let mut r = reads(i, wave32);
    r.extend(writes(i)?);
    Some(r)
}

fn writes_scc(i: &Instr) -> bool {
    let n = i.name;
    matches!(i.format, Format::Sop1 | Format::Sop2 | Format::Sopc | Format::Sopk)
        && ["S_CMP_", "S_CMPK_", "S_BITCMP", "S_AND_", "S_OR_", "S_XOR_", "S_ANDN2_", "S_ORN2_", "S_NAND_", "S_NOR_", "S_XNOR_", "S_LSHL_B", "S_LSHR_B", "S_ASHR_I", "S_BFE_", "S_ADD_U32", "S_SUB_U32", "S_ADD_I32", "S_SUB_I32", "S_MIN_", "S_MAX_", "S_NOT_", "S_BCNT1_"].iter().any(|p| n.starts_with(p))
}

fn is_vector(i: &Instr) -> bool {
    matches!(i.format, Format::Vop1 | Format::Vop2 | Format::Vopc | Format::Vop3a | Format::Vop3b | Format::Vop3p | Format::Vintrp | Format::Mubuf | Format::Mtbuf | Format::Mimg | Format::Ds | Format::Flat | Format::Global | Format::Scratch | Format::Exp)
}

fn sgpr(o: Operand) -> Option<u32> {
    match o {
        Operand::Sgpr(n) => Some(n as u32),
        _ => None,
    }
}

fn scan(code: &[Instr], k: usize, wave32: bool) -> Option<Vec<(usize, &'static str, Act)>> {
    let w = if wave32 { "_B32" } else { "_B64" };
    let first = &code[k];
    let of_exec = |i: &Instr| i.format == Format::Sop1 && i.src(7, 0) == Operand::ExecLo && i.name.ends_with(w) && (i.name.starts_with("S_FF1_I32") || i.name.starts_with("S_BCNT1_I32"));
    if !of_exec(first) {
        return None;
    }
    let pair = |r: u32| if wave32 { vec![r] } else { vec![r, r + 1] };
    let (mut ff1, mut bcnt, mut lshl, mut save, mut jump, mut vmov, mut atomic, mut restore, mut rfl, mut mlo, mut mhi, mut add) = (None, None, None, None, None, None, None, None, None, None, None, None);
    let (mut f, mut c, mut m, mut s, mut x, mut b, mut r) = (0u32, 0u32, 0u32, 0u32, 0u32, 0u32, 0u32);
    let mut scc_differs = false;
    let mut j = k;
    let end = (k + 64).min(code.len());
    while j < end {
        let i = &code[j];
        let n = i.name;
        let mut step = true;
        if ff1.is_none() && n == format!("S_FF1_I32{w}") && i.src(7, 0) == Operand::ExecLo && lshl.is_none() {
            ff1 = Some(j);
            f = i.bits(22, 16);
        } else if bcnt.is_none() && n == format!("S_BCNT1_I32{w}") && i.src(7, 0) == Operand::ExecLo && save.is_none() {
            bcnt = Some(j);
            c = i.bits(22, 16);
            scc_differs = true;
        } else if ff1.is_some() && lshl.is_none() && n == format!("S_LSHL{w}") && i.src(7, 0) == Operand::Int(1) && sgpr(i.src(15, 8)) == Some(f) {
            lshl = Some(j);
            m = i.bits(22, 16);
            scc_differs = true;
        } else if lshl.is_some() && bcnt.is_some() && save.is_none() && n == format!("S_AND_SAVEEXEC{w}") && sgpr(i.src(7, 0)) == Some(m) {
            save = Some(j);
            s = i.bits(22, 16);
            scc_differs = true;
        } else if save.is_some() && jump.is_none() && vmov.is_none() && n == "S_CBRANCH_EXECZ" {
            jump = Some(j);
        } else if save.is_some() && vmov.is_none() && n == "V_MOV_B32" && i.format == Format::Vop1 && sgpr(i.src(8, 0)) == Some(c) {
            vmov = Some(j);
            x = i.bits(24, 17);
        } else if vmov.is_some() && atomic.is_none() && n == "BUFFER_ATOMIC_ADD" && i.bits(47, 40) == x && i.bits(14, 14) == 1 {
            atomic = Some(j);
        } else if atomic.is_some() && restore.is_none() && n == format!("S_MOV{w}") && i.bits(22, 16) == 126 && sgpr(i.src(7, 0)) == Some(s) {
            restore = Some(j);
        } else if restore.is_some() && rfl.is_none() && n == "V_READFIRSTLANE_B32" && i.format == Format::Vop1 && i.src(8, 0) == Operand::Vgpr(x as u8) {
            rfl = Some(j);
            b = i.bits(24, 17);
        } else if rfl.is_some() && mlo.is_none() && n == "V_MBCNT_LO_U32_B32" && i.src(40, 32) == Operand::ExecLo && i.src(49, 41) == Operand::Int(0) {
            mlo = Some(j);
            r = i.bits(7, 0);
        } else if rfl.is_some() && mlo.is_none() && wave32 && n == "V_MBCNT_LO_U32_B32" && i.src(40, 32) == Operand::ExecLo && i.src(49, 41) == Operand::Sgpr(b as u8) && i.bits(10, 8) == 0 {
            mlo = Some(j);
            add = Some(j);
            r = i.bits(7, 0);
        } else if mlo.is_some() && !wave32 && mhi.is_none() && n == "V_MBCNT_HI_U32_B32" && i.bits(7, 0) == r && i.src(40, 32) == Operand::ExecHi && i.src(49, 41) == Operand::Vgpr(r as u8) {
            mhi = Some(j);
        } else if (mhi.is_some() || (wave32 && mlo.is_some())) && add.is_none() && matches!(n, "V_ADD_NC_U32" | "V_ADD_LSHL_U32") {
            let (s0, s1, d) = if i.format == Format::Vop2 { (i.src(8, 0), Operand::Vgpr(i.bits(16, 9) as u8), i.bits(24, 17)) } else { (i.src(40, 32), i.src(49, 41), i.bits(7, 0)) };
            let ok = d == r && ((s0 == Operand::Sgpr(b as u8) && s1 == Operand::Vgpr(r as u8)) || (n == "V_ADD_NC_U32" && s1 == Operand::Sgpr(b as u8) && s0 == Operand::Vgpr(r as u8)));
            if !ok || (i.format != Format::Vop2 && i.bits(10, 8) != 0) {
                return None;
            }
            add = Some(j);
        } else {
            step = false;
        }
        if !step {
            if n.starts_with("S_CBRANCH") || n == "S_BRANCH" || n.starts_with("S_SETPC") || n.starts_with("S_SWAPPC") || n == "S_ENDPGM" {
                return None;
            }
            let wr = writes(i)?;
            if wr.contains(&126) || wr.contains(&127) {
                return None;
            }
            let mut t = touches(i, wave32)?;
            if !(save.is_some() && restore.is_none()) {
                t.retain(|g| !matches!(g, 126 | 127));
            }
            let mut held: Vec<u32> = vec![126, 127];
            if ff1.is_some() && lshl.is_none() {
                held.push(f);
            }
            if bcnt.is_some() && vmov.is_none() {
                held.push(c);
            }
            if lshl.is_some() && save.is_none() {
                held.extend(pair(m));
            }
            if save.is_some() && restore.is_none() {
                held.extend(pair(s));
            }
            if vmov.is_some() && mlo.is_none() {
                held.push(V + x);
            }
            if rfl.is_some() {
                held.push(b);
            }
            if mlo.is_some() {
                held.push(V + r);
            }
            if t.iter().any(|g| held.contains(g)) {
                return None;
            }
            if save.is_some() && restore.is_none() && is_vector(i) {
                return None;
            }
        }
        if !step {
            let rd = reads(i, wave32).contains(&SCC);
            if rd && scc_differs {
                return None;
            }
            if !rd && writes_scc(i) {
                scc_differs = false;
            }
        }
        j += 1;
        if add.is_some() {
            break;
        }
    }
    let (ff1, bcnt, lshl, save, vmov, atomic, restore, rfl, mlo, add) = (ff1?, bcnt?, lshl?, save?, vmov?, atomic?, restore?, rfl?, mlo?, add?);
    if x != r || (!wave32 && mhi.is_none()) {
        return None;
    }
    while scc_differs {
        let i = code.get(j)?;
        if j >= end + 64 || reads(i, wave32).contains(&SCC) || i.name.starts_with("S_CBRANCH") || i.name == "S_BRANCH" || i.name == "S_ENDPGM" || i.name.starts_with("S_SETPC") || i.name.starts_with("S_SWAPPC") {
            return None;
        }
        if writes_scc(i) {
            scc_differs = false;
        }
        j += 1;
    }
    if let Some(jp) = jump {
        let t = code[jp].at as i64 + 4 + 4 * (code[jp].bits(15, 0) as u16 as i16 as i64);
        if t <= code[atomic].at as i64 || t > code[restore].at as i64 || !(save < jp && jp < vmov) {
            return None;
        }
    }
    let mov = |op: u32, d: u32, src: u32| 0xBE80_0000 | d << 16 | op << 8 | src;
    let vzero = |d: u32| 0x7E00_0280 | d << 17;
    let fused = mlo == add;
    let mut out = vec![
        (code[ff1].at, code[ff1].name, Act::Skip(vec![f])),
        (code[bcnt].at, code[bcnt].name, Act::As(vec![mov(3, c, 129)], vec![])),
        (code[lshl].at, code[lshl].name, Act::Skip(pair(m))),
        (code[save].at, code[save].name, Act::As(vec![mov(if wave32 { 3 } else { 4 }, s, 126)], if m != s { pair(m) } else { vec![] })),
        (code[vmov].at, code[vmov].name, Act::Then(vec![c])),
        (code[rfl].at, code[rfl].name, Act::Own { d: b, x }),
    ];
    if fused {
        out.push((code[mlo].at, code[mlo].name, Act::As(vec![0x7E00_0200 | r << 17 | b], vec![b])));
    } else {
        out.push((code[mlo].at, code[mlo].name, Act::As(vec![vzero(r)], vec![])));
        out.push((code[add].at, code[add].name, Act::Then(vec![b])));
    }
    if let Some(h) = mhi {
        out.push((code[h].at, code[h].name, Act::As(vec![vzero(r)], vec![])));
    }
    let _ = (atomic, restore);
    Some(out)
}

impl Tx {
    pub(super) fn h85_scan(&mut self, code: &[Instr], k: usize) {
        if off() {
            return;
        }
        let at = code[k].at;
        if self.h85.plan.contains_key(&at) {
            return;
        }
        if let Some(acts) = scan(code, k, self.wave32) {
            for (a, name, act) in acts {
                self.h85.plan.insert(a, (at, name, act));
            }
        }
    }

    pub(super) fn h85_step(&mut self, i: &Instr) -> Option<Result<(), Error>> {
        if self.h85.bypass {
            return None;
        }
        let (first, name, act) = self.h85.plan.get(&i.at)?.clone();
        if name != i.name {
            return None;
        }
        if i.at == first {
            let take = self.divergent_here();
            self.h85.taken.insert(first, take);
            if take {
                self.h85.count += 1;
            }
        }
        if !self.h85.taken.get(&first).copied().unwrap_or(false) {
            return None;
        }
        let dead = |tx: &mut Tx, regs: &[u32]| {
            for &n in regs {
                if let Some(v) = tx.s.get_mut(n as usize) {
                    *v = S::Diverged;
                }
            }
        };
        let r = match act {
            Act::Skip(regs) => {
                dead(self, &regs);
                Ok(())
            }
            Act::As(words, regs) => {
                let bytes: Vec<u8> = words.iter().chain([0xBF81_0000u32].iter()).flat_map(|w| w.to_le_bytes()).collect();
                match crate::decode::decode(&bytes) {
                    Ok(mut v) if v.len() == 2 => {
                        let mut s = v.remove(0);
                        s.at = i.at;
                        let r = self.exec(&s);
                        dead(self, &regs);
                        r
                    }
                    _ => err(format!("H85: the replacement of {} does not decode", i.name)),
                }
            }
            Act::Then(regs) => {
                self.h85.bypass = true;
                let r = self.exec(i);
                self.h85.bypass = false;
                dead(self, &regs);
                r
            }
            Act::Own { d, x } => match self.u(Operand::Vgpr(x as u8)) {
                Ok(v) => {
                    self.line(format!("s{d} = {v}; // H85: this thread's own slot (its InterlockedAdd)"));
                    self.declare_s(d);
                    Ok(())
                }
                Err(e) => Err(e),
            },
        };
        Some(r)
    }
}

#[cfg(test)]
mod tests {
    use crate::translate::translate_compute_wave;

    const RSRC2: u32 = 8 << 1 | 1 << 7 | 1 << 11;

    fn run(words: &[u32], wave32: bool) -> Result<String, String> {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let ins = crate::decode::decode(&bytes).map_err(|e| e.what)?;
        let t = translate_compute_wave(&ins, RSRC2, [64, 1, 1], wave32, false).map_err(|e| e.0)?;
        Ok(t.hlsl(0))
    }

    fn compiles(name: &str, hlsl: &str) {
        let dxc = std::path::Path::new("C:/Program Files (x86)/Windows Kits/10/bin/10.0.26100.0/x64/dxc.exe");
        if !dxc.exists() {
            return;
        }
        let file = std::env::temp_dir().join(format!("bb_h85_{name}.hlsl"));
        std::fs::write(&file, hlsl).unwrap();
        let out = std::process::Command::new(dxc).args(["-nologo", "-T", "cs_6_6", "-E", "main", "-HV", "2021"]).arg(&file).arg("-Fo").arg(file.with_extension("dxil")).output().unwrap();
        assert!(out.status.success(), "{name}: {}\n{hlsl}", String::from_utf8_lossy(&out.stderr));
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_file(file.with_extension("dxil"));
    }

    pub(super) fn program() -> Vec<u32> {
        let mut w = vec![
            0xBE88_0305,
            0xBE89_0380,
            0x360A_0083,
            0x4A0A_0A81,
            0x7E0C_0300,
            0x2C08_0082,
            0x3608_0881,
            0x4A08_0881,
            0xBE9A_047E,
            0xBE8C_0380,
        ];
        let outer = w.len();
        w.extend([
            0xBEA4_0380,
            0xBEA6_047E,
        ]);
        let head = w.len();
        w.extend([
            0xF408_0A04, 0xFA00_0040,
            0xBEAE_147E,
            0xBEAD_107E,
            0x8FAE_2E81,
            0xBF8C_C07F,
            0x93B0_FF29, 0x000E_0010,
            0x84B0_8130,
            0xBEAE_242E,
            0x932A_302A,
            0xBF88_0009,
            0x872B_FF2B, 0xCFFF_FFFF,
            0x7E0E_022D,
            0x882B_FF2B, 0x3000_0000,
            0x8729_FF29, 0xC000_FFFF,
            0xE0C8_4004, 0x800A_0700,
            0xF408_0A04, 0xFA00_0060,
            0xBEFE_042E,
            0xBF8C_C07F,
            0x93AD_FF29, 0x000E_0010,
            0x84AD_812D,
            0x872B_FF2B, 0xCFFF_FFFF,
            0x932A_2D2A,
            0x882B_FF2B, 0x3000_0000,
            0x8729_FF29, 0xC000_FFFF,
            0xBF8C_3F70,
            0x7E58_0507,
            0xD765_0007, 0x0001_007E,
            0xD766_0007, 0x0002_0E7F,
            0xD747_0007, 0x020A_0E2C,
            0xE070_1000, 0x800A_0607,
            0xBEFE_0426,
            0x8024_8124,
            0x7D24_0A24,
            0xBEA6_3A26,
        ]);
        let at = w.len();
        w.push(0xBF85_0000 | ((head as i32 - at as i32 - 1) as u16 as u32));
        w.extend([
            0xBEFE_041A,
            0x800C_810C,
            0x7D24_080C,
            0xBE9A_3A1A,
        ]);
        let at = w.len();
        w.push(0xBF85_0000 | ((outer as i32 - at as i32 - 1) as u16 as u32));
        w.push(0xBF81_0000);
        w
    }

    #[test]
    fn the_wave_level_translation_keeps_its_own_form() {
        let w = program();
        let h = run(&w, false).unwrap_or_else(|e| panic!("{e}"));
        assert!(!h.contains("// H85") && h.contains("bb_x2("), "{h}");
        assert_eq!(h, super::without(|| run(&w, false)).unwrap());
    }

    fn decoded(w: &[u32]) -> Vec<crate::decode::Instr> {
        let bytes: Vec<u8> = w.iter().flat_map(|w| w.to_le_bytes()).collect();
        crate::decode::decode(&bytes).unwrap()
    }

    #[test]
    fn the_form_and_what_breaks_it() {
        let w = program();
        let code = decoded(&w);
        let k = code.iter().position(|i| i.name == "S_FF1_I32_B64").unwrap();
        let plan = super::scan(&code, k, false).expect("the form");
        let names: Vec<&str> = plan.iter().map(|p| p.1).collect();
        assert_eq!(names, ["S_FF1_I32_B64", "S_BCNT1_I32_B64", "S_LSHL_B64", "S_AND_SAVEEXEC_B64", "V_MOV_B32", "V_READFIRSTLANE_B32", "V_MBCNT_LO_U32_B32", "V_ADD_LSHL_U32", "V_MBCNT_HI_U32_B32"]);
        let at = w.iter().position(|x| *x == 0xBEAD_107E).unwrap() + 1;
        for (extra, why) in [(0x8532_8081u32, "s_cselect_b32 s50, 1, 0: SCC read"), (0x7E10_022D, "v_mov_b32 v8, s45: the count read")] {
            let mut v = w.clone();
            v.insert(at, extra);
            let code = decoded(&v);
            let k = code.iter().position(|i| i.name == "S_FF1_I32_B64").unwrap();
            assert!(super::scan(&code, k, false).is_none(), "{why}");
        }
        let w32: Vec<u32> = w
            .iter()
            .map(|x| match *x {
                0xBEAE_147E => 0xBEAE_137E,
                0xBEAD_107E => 0xBEAD_0F7E,
                0x8FAE_2E81 => 0x8F2E_2E81,
                0xBEAE_242E => 0xBEAE_3C2E,
                0xBEFE_042E => 0xBEFE_032E,
                x => x,
            })
            .collect();
        let mut w32 = w32;
        let m = w32.iter().position(|x| *x == 0xD765_0007).unwrap();
        w32.splice(m..m + 6, [0xD765_0007, 0x0000_587E, 0x340E_0E82, 0xBF80_0000, 0xBF80_0000, 0xBF80_0000]);
        let code = decoded(&w32);
        let k = code.iter().position(|i| i.name == "S_FF1_I32_B32").unwrap();
        let plan = super::scan(&code, k, true).expect("the wave32 form");
        assert_eq!(plan.len(), 7);
    }

    #[test]
    fn the_title_writers_translate() {
        let Some(dir) = std::env::var_os("BLACKBEBE_CORPUS").map(std::path::PathBuf::from) else { return };
        for n in ["011115", "011116"] {
            let Ok(code) = std::fs::read(dir.join(format!("{n}_cs_isa.bin"))) else { return };
            let packet: Vec<u32> = std::fs::read(dir.join(format!("{n}_sc_packet.bin"))).unwrap().chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
            let nt = [packet[3] & 0xFFFF, packet[3] >> 16, packet[4] & 0xFFFF];
            let ins = crate::decode::decode(&code).unwrap();
            let go = || crate::translate::with_code(&code, || translate_compute_wave(&ins, packet[6], nt, packet[4] & 0x10_0000 != 0, false));
            let e = super::without(go).err().expect("stops without the rule").0;
            assert!(e.contains("S_FF1_I32_B64 in a loop that lanes leave at different passes"), "{n}: {e}");
            let h = go().unwrap_or_else(|e| panic!("{n}: {}", e.0)).hlsl(0);
            assert!(h.contains("s45 = 1u;") || h.contains("s66 = 1u;"), "{n}");
            assert!(h.contains("// H85: this thread's own slot") && h.contains(".InterlockedAdd("), "{n}");
            compiles(n, &h);
        }
    }
}
