
use super::{branch_target, At, Format, Inner, Instr, Operand, Stage, Tx};

#[derive(Clone, Debug)]
pub(super) struct Region {
    pub(super) guard: usize,
    pub(super) m: u32,
    pub(super) used: bool,
    pub(super) off: bool,
}

#[derive(Clone, Debug)]
pub(super) struct End {
    pub(super) a: u32,
    pub(super) used: bool,
    pub(super) off: bool,
}

#[derive(Clone, Debug, Default)]
pub(super) struct H113 {
    pub(super) regions: Vec<Region>,
    pub(super) ends: Vec<End>,
    pub(super) plain: bool,
    pub(super) true_if: bool,
    pub(super) alias: std::collections::BTreeMap<u32, u32>,
}

pub(super) fn pure(i: &Instr) -> bool {
    let n = i.name;
    let cross = matches!(n, "V_READLANE_B32" | "V_WRITELANE_B32" | "V_READFIRSTLANE_B32" | "V_PERMLANE16_B32" | "V_PERMLANEX16_B32");
    match i.format {
        Format::Vop1 | Format::Vop2 => !cross && !matches!(i.bits(8, 0), 250 | 233 | 234),
        Format::Vop3a | Format::Vop3b | Format::Vop3p => !cross,
        Format::Vintrp => true,
        Format::Mimg => n.starts_with("IMAGE_SAMPLE") || n.starts_with("IMAGE_GATHER4") || n.starts_with("IMAGE_LOAD") || n == "IMAGE_GET_RESINFO" || n == "IMAGE_GET_LOD" || n.starts_with("IMAGE_MSAA_LOAD"),
        Format::Mubuf => n.starts_with("BUFFER_LOAD_") && i.bits(16, 16) == 0,
        Format::Mtbuf => n.starts_with("TBUFFER_LOAD_"),
        Format::Global | Format::Flat | Format::Scratch => n.contains("_LOAD_") && !n.contains("LDS"),
        _ => false,
    }
}

thread_local! {
    static MODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TEST_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(super) fn without<T>(f: impl FnOnce() -> T) -> T {
    let prev = TEST_OFF.with(|o| o.replace(true));
    let r = f();
    TEST_OFF.with(|o| o.set(prev));
    r
}

fn on(tx: &Tx) -> bool {
    tx.h9.on && MODE.with(|m| m.get())
}

pub(super) fn retry(first: Result<super::Translation, super::Error>, again: impl FnOnce() -> Result<super::Translation, super::Error>) -> Result<super::Translation, super::Error> {
    let e = match first {
        Ok(t) => return Ok(t),
        Err(e) => e,
    };
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *OFF.get_or_init(|| std::env::var("BLACKBEBE_H113_OFF").as_deref() == Ok("1")) || TEST_OFF.with(|o| o.get()) {
        return Err(e);
    }
    let prev = MODE.with(|m| m.replace(true));
    let r = again();
    MODE.with(|m| m.set(prev));
    let at = |m: &str| m.strip_prefix("+0x").and_then(|r| usize::from_str_radix(r.split(|c: char| !c.is_ascii_hexdigit()).next().unwrap_or(""), 16).ok());
    match r {
        Ok(t) => Ok(t),
        Err(e2) => Err(if at(&e2.0) > at(&e.0) { e2 } else { e }),
    }
}

fn trace() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var_os("BLACKBEBE_H113_TRACE").is_some())
}

fn scalar_effect(n: &str) -> bool {
    ["S_STORE", "S_BUFFER_STORE", "S_ATOMIC", "S_BUFFER_ATOMIC", "S_SCRATCH_STORE", "S_SENDMSG", "S_TRAP", "S_SETHALT", "S_TTRACEDATA"].iter().any(|p| n.starts_with(p))
}

fn ends_with_vm_export(code: &[Instr], index: &At) -> bool {
    let n = code.len();
    if n < 2 || code[n - 1].name != "S_ENDPGM" || code[n - 2].format != Format::Exp || code[n - 2].bits(11, 11) != 1 || code[n - 2].bits(12, 12) != 1 {
        return false;
    }
    !code.iter().any(|c| super::is_branch(c.name) && branch_target(index, c) == Some(n - 1))
}

impl Tx {
    fn h113_tail_ok(&self, code: &[Instr], index: &At, k: usize, m: u32) -> bool {
        self.stage == Stage::Pixel && self.loops.is_empty() && self.div_depth == 0 && self.discarding == 0 && self.mfacts[m as usize].known.is_none() && ends_with_vm_export(code, index) && self.h113_exec_ok(code, k, Some(m)) && !code[k + 1..].iter().any(|c| scalar_effect(c.name))
    }

    fn h113_exec_ok(&self, code: &[Instr], k: usize, m: Option<u32>) -> bool {
        let i = &code[k];
        let cselect_none = k > 0 && {
            let p = &code[k - 1];
            matches!(p.name, "S_CSELECT_B64" | "S_CSELECT_B32") && p.bits(22, 16) == 126 && p.src(7, 0) == Operand::ExecLo && p.src(15, 8) == Operand::Int(0)
        };
        let none = match i.name {
            "S_CBRANCH_EXECZ" => true,
            "S_CBRANCH_SCC0" => cselect_none || self.ex_none_scc == Some(0),
            "S_CBRANCH_SCC1" => self.ex_none_scc == Some(1),
            _ => false,
        };
        none || (self.masked && self.exec_facts().none) || m.is_some_and(|m| self.ex_within(m))
    }

    pub(super) fn h113_enter(&mut self, code: &[Instr], index: &At, inner: &Inner, m: u32, no_alt: bool, i: &Instr) -> bool {
        let Inner::Code(_, hi) = *inner else { return false };
        if !on(self) || !no_alt || hi != code.len() {
            return false;
        }
        let Some(&k) = index.get(&i.at) else { return false };
        if !self.h113_tail_ok(code, index, k, m) {
            return false;
        }
        let guard = self.guards.len() - 1;
        self.h113.regions.push(Region { guard, m, used: false, off: false });
        true
    }

    pub(super) fn h113_leave(&mut self, opened: bool) -> bool {
        if !opened {
            return false;
        }
        self.h113.regions.pop().is_some_and(|r| r.used)
    }

    pub(super) fn h113_allows(&mut self, g: usize, i: &Instr) -> bool {
        if !pure(i) {
            return false;
        }
        match self.h113.regions.iter_mut().find(|r| r.guard == g && !r.off) {
            Some(r) => {
                r.used = true;
                true
            }
            None => false,
        }
    }

    pub(super) fn h113_skip_before(&self, code: &[Instr], index: &At, k: usize, m: u32, t: usize) -> bool {
        if trace() {
            eprintln!("H113 skip +{:#x} m{m} t{t}/{} tail {} every {} known {:?} exec {}", code[k].at, code.len(), self.h113_tail_ok(code, index, k, m), self.h113_every_thread_here(), self.mfacts[m as usize].known, self.h113_exec_ok(code, k, Some(m)));
        }
        if !on(self) || t < code.len() || !self.h113_tail_ok(code, index, k, m) || !self.h113_every_thread_here() {
            return false;
        }
        match self.allow.iter().find(|(u, _)| *u == t) {
            None => true,
            Some((_, a)) => self.h113.ends.iter().any(|e| e.a == *a && !e.off),
        }
    }

    pub(super) fn h113_skip_after(&mut self, ok: bool, t: usize) {
        if !ok {
            return;
        }
        if let Some(&(_, a)) = self.allow.iter().find(|(u, _)| *u == t) {
            if !self.h113.ends.iter().any(|e| e.a == a) {
                self.h113.ends.push(End { a, used: false, off: false });
            }
        }
    }

    pub(super) fn h113_allows_end(&mut self, a: u32, i: &Instr) -> bool {
        if !pure(i) {
            return false;
        }
        match self.h113.ends.iter_mut().find(|e| e.a == a && !e.off) {
            Some(e) => {
                e.used = true;
                true
            }
            None => false,
        }
    }

    pub(super) fn h113_finish(&mut self, end: usize) -> Result<(), super::Error> {
        let used: Vec<u32> = self.h113.ends.iter().filter(|e| e.used).map(|e| e.a).collect();
        let p0 = self.allow.iter().find(|(u, _)| *u >= end).map(|(_, a)| *a);
        let f = self.exec_facts();
        let ex_ok = p0.is_some_and(|p| self.masked && (f.lies_within(p) || self.ex_within(p)));
        let mut pending = p0;
        for _ in 0..16 {
            match pending.and_then(|p| self.h113.alias.get(&p).copied()) {
                Some(x) => pending = Some(x),
                None => break,
            }
        }
        for a in used {
            if !ex_ok || !pending.is_some_and(|p| self.mask_within(p, a)) {
                return super::err(format!("the jump to the program's end on no lane of lm{a} after code ran outside it: the mask at the end is not within it: not written yet"));
            }
            self.line(format!("if (!lm{a}) discard;"));
        }
        Ok(())
    }

    fn h113_every_thread_here(&self) -> bool {
        let mut open: Vec<bool> = Vec::new();
        for l in self.body.lines() {
            let t = l.trim();
            if t.starts_with("//") {
                continue;
            }
            for c in t.chars() {
                match c {
                    '{' => open.push(t == "{" || t == "if (true) {"),
                    '}' => {
                        if open.pop().is_none() {
                            return false;
                        }
                    }
                    _ => {}
                }
            }
        }
        if trace() {
            let mut st: Vec<String> = Vec::new();
            for l in self.body.lines() {
                for c in l.trim().chars() {
                    match c {
                        '{' => st.push(l.trim().to_string()),
                        '}' => {
                            st.pop();
                        }
                        _ => {}
                    }
                }
            }
            eprintln!("H113 open blocks: {st:?}");
        }
        open.iter().all(|bare| *bare)
    }

    pub(super) fn h113_jump(&mut self, code: &[Instr], index: &At, k: usize) -> Result<(), super::Error> {
        if (self.h113.regions.is_empty() && self.h113.ends.is_empty()) || branch_target(index, &code[k]).is_none_or(|t| t < code.len()) {
            return Ok(());
        }
        for n in 0..self.h113.regions.len() {
            let m = self.h113.regions[n].m;
            if self.h113_exec_ok(code, k, Some(m)) {
                continue;
            }
            let r = &mut self.h113.regions[n];
            if r.used {
                return super::err(format!("+{:#x} {}: a jump to the program's end with lanes outside lm{m} on, after code ran in such lanes, is not written yet", code[k].at, code[k].name));
            }
            r.off = true;
        }
        for n in 0..self.h113.ends.len() {
            let a = self.h113.ends[n].a;
            if self.h113_exec_ok(code, k, Some(a)) {
                continue;
            }
            let e = &mut self.h113.ends[n];
            if e.used {
                return super::err(format!("+{:#x} {}: a jump to the program's end with lanes outside lm{a} on, after code ran in such lanes, is not written yet", code[k].at, code[k].name));
            }
            e.off = true;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::translate::{packet_exports, translate_exports_wave, Stage};

    fn corpus_dir() -> std::path::PathBuf {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runs/corpus");
        if dir.exists() { dir } else { std::path::PathBuf::from("runs/corpus") }
    }

    fn corpus_with(n: &str, edit: impl Fn(&mut Vec<u32>)) -> Option<Result<String, String>> {
        let dir = corpus_dir();
        let (Ok(code), Ok(packet), Ok(meta)) = (std::fs::read(dir.join(format!("{n}_ps_isa.bin"))), std::fs::read(dir.join(format!("{n}_sg_packet.bin"))), std::fs::read(dir.join(format!("{n}_ps_isameta.bin")))) else { return None };
        let mut w: Vec<u32> = code.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        edit(&mut w);
        let code: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
        let packet: Vec<u32> = packet.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        let e = packet_exports(&packet);
        let ins = crate::decode::decode(&code).unwrap();
        Some(crate::translate::with_code(&code, || translate_exports_wave(Stage::Pixel, &ins, &crate::translate::user_layout(&meta), e, crate::translate::packet_ps_wave32(&packet))).map(|t| t.hlsl(8)).map_err(|e| e.0))
    }

    fn title_words(w: &[u32]) {
        assert_eq!(w[0x27c / 4..0x28c / 4], [0x8a8a7e0a, 0x85fe807e, 0xbf840063, 0x7e000280]);
        assert_eq!(w[0x408 / 4..0x414 / 4], [0xf8001c1f, 0x80800905, 0xbf810000]);
    }

    fn compiles(name: &str, hlsl: &str) {
        let dxc = std::path::Path::new("C:/Program Files (x86)/Windows Kits/10/bin/10.0.26100.0/x64/dxc.exe");
        if dxc.exists() {
            let file = std::env::temp_dir().join(format!("bb_h113_{name}.hlsl"));
            std::fs::write(&file, hlsl).unwrap();
            let out = std::process::Command::new(dxc).args(["-nologo", "-T", "ps_6_6", "-E", "main", "-HV", "2021"]).arg(&file).arg("-Fo").arg(file.with_extension("dxil")).output().unwrap();
            assert!(out.status.success(), "{}\n{hlsl}", String::from_utf8_lossy(&out.stderr));
            let _ = std::fs::remove_file(&file);
            let _ = std::fs::remove_file(file.with_extension("dxil"));
        }
    }

    #[test]
    fn pipeline_015378_runs_on_in_the_discarded_lanes() {
        let Some(r) = corpus_with("015378", |w| title_words(w)) else { return };
        match r {
            Ok(h) => {
                assert!(h.contains(") discard;") && h.contains("if (!lm"), "{h}");
                compiles("015378", &h);
            }
            Err(e) => assert!(!e.contains("+0x288") && !e.contains("which a branch on some lane of it may have left"), "{e}"),
        }
    }

    #[test]
    fn last_export_without_vm_is_refused() {
        let Some(r) = corpus_with("015378", |w| {
            title_words(w);
            w[0x408 / 4] &= !(1 << 12);
        }) else { return };
        let e = r.unwrap_err();
        assert!(e.contains("+0x288") && e.contains("which a branch on some lane of it may have left"), "{e}");
    }

    #[test]
    fn jump_with_exec_not_zero_is_refused() {
        let Some(r) = corpus_with("015378", |w| {
            title_words(w);
            w[0x280 / 4] = 0xbf80_0000;
        }) else { return };
        let e = r.unwrap_err();
        assert!(e.contains("+0x288") && e.contains("which a branch on some lane of it may have left"), "{e}");
    }

    #[test]
    fn an_effect_outside_the_live_mask_is_refused() {
        let Some(r) = corpus_with("015378", |w| {
            title_words(w);
            w[0x288 / 4] = 0xd834_0000;
            w[0x28c / 4] = 0x0000_0000;
        }) else { return };
        let e = r.unwrap_err();
        assert!(e.contains("+0x288") && e.contains("runs in lanes outside"), "{e}");
    }

    fn corpus_cs(n: &str, edit: impl Fn(&mut Vec<u32>)) -> Option<Result<String, String>> {
        let dir = corpus_dir();
        let (Ok(code), Ok(packet)) = (std::fs::read(dir.join(format!("{n}_cs_isa.bin"))), std::fs::read(dir.join(format!("{n}_sc_packet.bin")))) else { return None };
        let mut w: Vec<u32> = code.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        edit(&mut w);
        let code: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
        let p: Vec<u32> = packet.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        let ins = crate::decode::decode(&code).unwrap();
        Some(crate::translate::with_code(&code, || crate::translate::translate_compute_wave(&ins, p[6], [p[3] & 0xFFFF, p[3] >> 16, p[4] & 0xFFFF], p[4] & 0x10_0000 != 0, false)).map(|t| t.hlsl(8)).map_err(|e| e.0))
    }

    fn words_010775(w: &[u32]) {
        assert_eq!(w[0xbd0 / 4], 0xbf840006);
        assert_eq!(w[0xbe0 / 4..0xbf0 / 4], [0xd40d006a, 0x00010018, 0xbf820001, 0xbeea0380]);
        assert_eq!(w[0xc10 / 4..0xc18 / 4], [0x8a1b6a7e, 0xbf84009f]);
        assert_eq!(w[0xc40 / 4], 0x0a2e3e28);
    }

    #[test]
    fn pipeline_010775_keeps_the_split_through_the_if() {
        let Some(r) = corpus_cs("010775", |w| words_010775(w)) else { return };
        eprintln!("H113 010775: {}", match &r { Ok(h) => format!("OK {} bytes", h.len()), Err(e) => e.clone() });
        if let Err(e) = r {
            assert!(!e.contains("+0xc40"), "{e}");
        }
    }

    #[test]
    fn a_way_without_split_keeps_the_refusal() {
        let Some(r) = corpus_cs("010775", |w| {
            words_010775(w);
            w[0xbec / 4] = 0xbeea_031b;
        }) else { return };
        let e = r.unwrap_err();
        assert!(e.contains("+0xc40") || e.contains("+0xc1") || e.contains("+0xbec") || e.contains("+0xc4"), "{e}");
    }

    fn words_028232(w: &[u32]) {
        assert_eq!(w[0x32f0 / 4..0x330c / 4], [0x877e7e0e, 0xd401000e, 0x00009880, 0x870e7e0e, 0x932afdf2, 0xd5080012, 0x0000544e]);
    }

    #[test]
    fn pipeline_028232_reads_the_scc_as_the_uniform_test() {
        let Some(r) = corpus_with("028232", |w| words_028232(w)) else { return };
        eprintln!("H113 028232: {}", match &r { Ok(h) => format!("OK {} bytes", h.len()), Err(e) => e.clone() });
        match r {
            Ok(h) => compiles("028232", &h),
            Err(e) => assert!(!e.contains("+0x3300"), "{e}"),
        }
    }

    #[test]
    fn a_scalar_read_of_the_value_is_refused() {
        let Some(r) = corpus_with("028232", |w| {
            words_028232(w);
            w[0x3304 / 4] = 0xbeab_032a;
            w[0x3308 / 4] = 0xbf80_0000;
        }) else { return };
        let e = r.unwrap_err();
        assert!(e.contains("+0x3300") && e.contains("SCC of a lane mask that differs"), "{e}");
    }

    #[test]
    fn pure_instructions() {
        let one = |w: &[u32]| crate::decode::decode(&w.iter().chain([0xbf81_0000u32].iter()).flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>()).unwrap().remove(0);
        assert!(super::pure(&one(&[0x7e000280])));
        assert!(super::pure(&one(&[0xf09c0f10, 0x014e342c])));
        assert!(!super::pure(&one(&[0xf0201f08, 0x80060c0a])));
        assert!(!super::pure(&one(&[0xd8340000, 0x00001300])));
        assert!(!super::pure(&one(&[0xf8001c1f, 0x80800905])));
        assert!(!super::pure(&one(&[0x7e0002fa, 0x000000ff])));
    }
}

impl Tx {
    pub(super) fn h113_split_join(&mut self, paths: &[super::PathEnd], joined: &[(u32, Vec<super::Side>)]) -> Vec<Vec<String>> {
        let mut lines = vec![Vec::new(); paths.len()];
        if !on(self) || !self.h113.plain || paths.len() < 2 {
            return lines;
        }
        let Some(e) = paths[0].ex.ex_id.filter(|_| paths.iter().all(|p| p.ex.masked && p.ex.ex_id == paths[0].ex.ex_id)) else { return lines };
        for (p, sides) in joined {
            let p = *p;
            if self.mfacts[p as usize].split.is_some() || self.mfacts[p as usize].known.is_some() || p == e {
                continue;
            }
            let us: Option<Vec<String>> = sides
                .iter()
                .map(|s| match s {
                    super::Side::None => Some("false".to_string()),
                    super::Side::Id(x) if *x == e => Some("true".to_string()),
                    super::Side::Id(x) => match self.mfacts[*x as usize].split {
                        Some((e2, u)) if e2 == e && self.mfacts[*x as usize].known.is_none() && self.masks[u as usize] => Some(format!("lm{u}")),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            let Some(us) = us else { continue };
            if us.iter().all(|u| u == "false") || us.iter().all(|u| u == "true") {
                continue;
            }
            let u = self.new_mask(true);
            self.mfacts[p as usize].split = Some((e, u));
            for (n, x) in us.into_iter().enumerate() {
                lines[n].push(format!("lm{u} = {x};"));
            }
            if trace() {
                eprintln!("H113 split join: lm{p} = lm{e} AND lm{u}");
            }
        }
        lines
    }
}

impl Tx {
    pub(super) fn h113_scc_read(&mut self, code: &[Instr], index: &At, k: usize) -> Result<bool, super::Error> {
        let i = &code[k];
        let d = i.bits(22, 16);
        let (s0, s1) = (i.src(7, 0), i.src(15, 8));
        let mul = i.name == "S_MUL_I32" && (s0 == Operand::Scc) != (s1 == Operand::Scc);
        if !on(self) || self.stage != Stage::Pixel || !(mul || i.name == "S_CSELECT_B32") || d >= 106 || !self.scc_bad || !self.masked {
            return Ok(false);
        }
        let Some(m) = self.scc_mask else { return Ok(false) };
        let Some((e, u)) = self.mfacts[m as usize].split else { return Ok(false) };
        if self.mfacts[m as usize].known.is_some() || !self.masks[u as usize] || !self.ex_within(e) {
            return Ok(false);
        }
        let (_, live) = self.h77_table(code, index);
        if !reads_ok(code, index, k, d, self.wave32, &live) {
            return Ok(false);
        }
        let e_str = if mul {
            let x = if s0 == Operand::Scc { s1 } else { s0 };
            let x = self.u(x)?;
            format!("lm{u} ? {x} : 0u")
        } else {
            let (a, b) = (self.u(s0)?, self.u(s1)?);
            format!("lm{u} ? {a} : {b}")
        };
        self.line(format!("s{d} = {e_str};"));
        self.sgprs_used = self.sgprs_used.max(d + 1);
        self.sset(d, super::S::Value);
        if trace() {
            eprintln!("H113 scc read +{:#x}: s{d} from lm{u} (some lane of lm{m} = lm{e} AND lm{u})", i.at);
        }
        Ok(true)
    }
}

fn reads_ok(code: &[Instr], index: &At, k: usize, d: u32, wave32: bool, live: &[u128]) -> bool {
    use super::h4::{sgpr_writes, Wr};
    let targets: std::collections::BTreeSet<usize> = code.iter().filter(|c| super::is_branch(c.name)).filter_map(|c| branch_target(index, c)).collect();
    for j in k + 1..code.len() {
        if live[j] >> d & 1 == 0 {
            return true;
        }
        let c = &code[j];
        if targets.contains(&j) || super::is_branch(c.name) || c.name.starts_with("S_ENDPGM") || c.name.starts_with("S_CBRANCH") || c.name.contains("SETPC") || c.name.contains("SWAPPC") {
            return false;
        }
        if match sgpr_writes(c) {
            Wr::All => true,
            Wr::Range(lo, hi) => lo <= 127 && hi >= 126,
            Wr::None => false,
        } {
            return false;
        }
        if super::h59::reads(c, wave32).contains(&d) {
            let valu = matches!(c.format, Format::Vop1 | Format::Vop2 | Format::Vop3a | Format::Vop3b | Format::Vop3p | Format::Vopc);
            let cross = matches!(c.name, "V_WRITELANE_B32" | "V_READLANE_B32" | "V_READFIRSTLANE_B32" | "V_PERMLANE16_B32" | "V_PERMLANEX16_B32");
            if !valu || cross {
                return false;
            }
        }
    }
    false
}

impl Tx {
    pub(super) fn h113_trace_partial(&self, n: usize, c: u32, m: u32, first: u32, start: &[super::S]) {
        if !trace() {
            return;
        }
        let before = self.outside(self.mref_in(start, n), m, first, 0);
        let after = self.outside(super::MRef::Id(c), m, first, 0);
        eprintln!("H113 partial: s{n} = lm{c} known only on lm{m} (outside: before {before:?}, after {after:?}; def {:?}; first {first})", self.mdef[c as usize]);
    }
}
