
use super::{branch_target, err, is_branch, At, Cond, Error, Instr, LoopCx, PathEnd, Translation, Tx};

thread_local! {
    static OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static MODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn env_off() -> bool {
    static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENV.get_or_init(|| std::env::var("BLACKBEBE_H110_OFF").as_deref() == Ok("1"))
}

const STOPS: [&str; 3] = ["a jump out of more than one loop", "a branch outside its region", "S_BRANCH outside an if/else"];

pub(super) fn on() -> bool {
    MODE.with(|m| m.get()) && !OFF.with(|o| o.get()) && !env_off()
}

pub(super) fn retry(first: Result<Translation, Error>, again: impl FnOnce() -> Result<Translation, Error>) -> Result<Translation, Error> {
    let e = match first {
        Ok(t) => return Ok(t),
        Err(e) => e,
    };
    if OFF.with(|o| o.get()) || env_off() {
        return Err(e);
    }
    if !STOPS.iter().any(|s| e.0.contains(s)) {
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

#[cfg(test)]
pub(crate) fn without<T>(f: impl FnOnce() -> T) -> T {
    let prev = OFF.with(|o| o.replace(true));
    let r = f();
    OFF.with(|o| o.set(prev));
    r
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Arms {
    pub then: (usize, usize),
    pub els: (usize, usize),
    pub next: usize,
}

fn chain_end(code: &[Instr], index: &At, at: usize) -> usize {
    let mut k = at;
    for _ in 0..4 {
        match code.get(k).filter(|i| i.name == "S_BRANCH").and_then(|i| branch_target(index, i)) {
            Some(t) if t > k => k = t,
            _ => break,
        }
    }
    k
}

pub(super) fn escape_end(code: &[Instr], index: &At, k: usize, t: usize, hi: usize) -> Option<usize> {
    if !on() {
        return None;
    }
    (k + 1..t).filter(|&b| is_branch(code[b].name)).filter_map(|b| branch_target(index, &code[b])).filter(|x| *x > t && *x <= hi).max()
}

pub(super) fn escape_stop(code: &[Instr], index: &At, e: &Error, k: usize, t: usize, hi: usize) -> bool {
    if !(e.0.contains("a branch outside its region") || e.0.contains("S_BRANCH outside an if/else")) {
        return false;
    }
    let Some(p) = e.0.find("+0x") else { return false };
    let hex: String = e.0[p + 3..].chars().take_while(|c| c.is_ascii_hexdigit()).collect();
    let Ok(at) = usize::from_str_radix(&hex, 16) else { return false };
    let Some(&b) = index.get(&at) else { return false };
    b > k && b < t && branch_target(index, &code[b]).is_some_and(|x| x > t && x <= hi)
}

impl Tx {
    pub(super) fn h110_breaks(&mut self, _code: &[Instr], _index: &At, l: &LoopCx, normal: Vec<(String, PathEnd)>, exit: usize, latch: usize, b: &Instr) -> Result<usize, Error> {
        if !on() {
            return err(format!("+{:#x}: a jump out of more than one loop is not written yet", b.at));
        }
        if l.divergent {
            return err(format!("+{:#x}: a jump out of more than one loop that lanes leave at different passes is not written yet", b.at));
        }
        if l.once.is_some() || l.breaks.is_empty() {
            return err(format!("+{:#x}: a jump out of more than one loop is not written yet", b.at));
        }
        if l.h110_guarded {
            return err(format!("+{:#x}: a jump out of more than one loop from code the console may skip is not written yet", b.at));
        }
        match self.loops.last() {
            Some(o) if exit > o.latch && self.guards.len() == o.guards_at && self.discarding == 0 && self.div_depth == o.div_at => {}
            Some(o) if exit > o.latch => return err(format!("+{:#x}: a jump out of more than one loop from code the console may skip is not written yet", b.at)),
            _ => return err(format!("+{:#x}: a jump out of more than one loop is not written yet", b.at)),
        }
        let mut normal_after = Vec::new();
        let normal_state = match normal.len() {
            1 => normal[0].1.clone(),
            _ => {
                let paths: Vec<PathEnd> = normal.iter().map(|(_, p)| p.clone()).collect();
                let (j, fix, after) = self.join_n(&paths, None, None, u32::MAX)?;
                for ((marker, _), f) in normal.iter().zip(fix) {
                    let text: String = f.iter().map(|l| format!("    {l}\n")).collect();
                    self.body = self.body.replacen(&format!("    {marker}\n"), &text, 1);
                }
                normal_after = after;
                j
            }
        };
        let paths: Vec<PathEnd> = l.breaks.iter().map(|(_, p)| p.clone()).collect();
        let (_, fix, after) = self.join_n(&paths, None, None, u32::MAX)?;
        for ((marker, _), f) in l.breaks.iter().zip(fix) {
            let text: String = f.iter().map(|l| format!("    {l}\n")).collect();
            self.body = self.body.replacen(&format!("    {marker}\n"), &text, 1);
        }
        self.line(format!("if ({} != 0u) {{", l.out));
        self.depth += 1;
        for a in after {
            self.line(a);
        }
        let r = self.jump_out(exit, None, b);
        self.depth -= 1;
        self.line("}".into());
        r?;
        self.set_path(&normal_state);
        for a in normal_after {
            self.line(a);
        }
        Ok(latch + 1)
    }

    pub(super) fn h110_into_later(&mut self, code: &[Instr], index: &At, k: usize, t: usize, hi: usize, cond: Cond) -> Result<Option<Option<usize>>, Error> {
        let j = chain_end(code, index, hi);
        if !on() || !(t > hi && t < j) || j > code.len() {
            return Ok(None);
        }
        if self.loops.last().is_some_and(|l| j > l.latch) {
            return Ok(None);
        }
        if self.allow.iter().any(|(u, _)| *u > k && *u <= j) || self.skip_marks.keys().any(|u| *u > k && *u <= j) {
            return Ok(None);
        }
        let rest = (k + 1, hi);
        let (c, skip, arms) = match cond {
            Cond::Uniform(c) => (c, None, Arms { then: rest, els: (t, j), next: hi }),
            Cond::Any { id, if_some: false } if self.mfacts[id as usize].split.is_some() => {
                let (e, u) = self.mfacts[id as usize].split.unwrap();
                (format!("lm{u}"), Some(e), Arms { then: rest, els: (t, j), next: hi })
            }
            Cond::Any { id, if_some: false } => ("true".into(), Some(id), Arms { then: rest, els: (t, j), next: hi }),
            Cond::Any { id, if_some: true } => ("true".into(), Some(id), Arms { then: (t, j), els: rest, next: hi }),
        };
        self.if_else_arms(code, index, k, t, hi, c, skip, Some(arms)).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use crate::translate::translate_compute_wave;

    const RSRC2: u32 = 8 << 1 | 1 << 7 | 1 << 11;

    fn run_group(words: &[u32], group: [u32; 3], wave32: bool) -> Result<String, String> {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let ins = crate::decode::decode(&bytes).map_err(|e| e.what)?;
        let t = translate_compute_wave(&ins, RSRC2, group, wave32, false).map_err(|e| e.0)?;
        Ok(t.hlsl(0))
    }

    pub(crate) fn compiles(name: &str, hlsl: &str) {
        let dxc = std::path::Path::new("C:/Program Files (x86)/Windows Kits/10/bin/10.0.26100.0/x64/dxc.exe");
        if !dxc.exists() {
            return;
        }
        let file = std::env::temp_dir().join(format!("bb_h110_{name}.hlsl"));
        std::fs::write(&file, hlsl).unwrap();
        let out = std::process::Command::new(dxc).args(["-nologo", "-T", "cs_6_6", "-E", "main", "-HV", "2021"]).arg(&file).arg("-Fo").arg(file.with_extension("dxil")).output().unwrap();
        assert!(out.status.success(), "{name}: {}\n{hlsl}", String::from_utf8_lossy(&out.stderr));
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_file(file.with_extension("dxil"));
    }

    fn shape() -> Vec<u32> {
        vec![
            0xbe8e0380,
            0xbe920304,
            0xbe9e1312,
            0xbf00c11e,
            0xbf840005,
            0x800e810e,
            0xbf0a0e83,
            0xbf850006,
            0xbe920304,
            0xbf82fff8,
            0x8f1f1e81,
            0x8912121f,
            0x7e02021e,
            0xbf82fff4,
            0xbf810000,
        ]
    }

    #[test]
    fn a_jump_out_of_two_loops() {
        let h = run_group(&shape(), [8, 8, 1], false).unwrap();
        assert_eq!(h.matches("[loop] for (;;) {").count(), 2, "{h}");
        assert!(h.contains("if (bb_out9_") && h.contains(" != 0u) {"), "{h}");
        compiles("two_loops", &h);
        let e = super::without(|| run_group(&shape(), [8, 8, 1], false)).unwrap_err();
        assert!(e.contains("a jump out of more than one loop"), "{e}");
    }

    #[test]
    fn a_jump_out_of_three_loops() {
        let mut w = shape();
        w.truncate(13);
        w.push(0xbf018005);
        w.push(0xbf85fff3);
        w.push(0x7e04021e);
        w.push(0xbf82fff1);
        w.push(0xbf810000);
        w[7] = 0xbf850009;
        let h = run_group(&w, [8, 8, 1], false).unwrap();
        assert_eq!(h.matches("[loop] for (;;) {").count(), 3, "{h}");
        assert_eq!(h.matches("if (bb_out").count(), 2, "{h}");
        compiles("three_loops", &h);
    }

    #[test]
    fn a_jump_on_a_lane_mask_stays_refused() {
        let mut w = shape();
        w[6] = 0x7d82000e;
        w[7] = 0xbf860006;
        let e = run_group(&w, [48, 1, 1], true).unwrap_err();
        assert!(e.contains("not written yet"), "{e}");
    }

    fn into_else() -> Vec<u32> {
        vec![
            0x7e220300,
            0x7e1c0300,
            0xbf018004,
            0xbf840004,
            0xbf0c8005,
            0xbf840004,
            0x7e1c5511,
            0xbf820004,
            0x101c230e,
            0xbf850002,
            0x101c230e,
            0x101c230e,
            0x7e220300,
            0xbf810000,
        ]
    }

    #[test]
    fn a_branch_into_the_else_part() {
        let h = run_group(&into_else(), [8, 8, 1], false).unwrap();
        assert_eq!(h.matches("v14 = asuint(asfloat(v14) * asfloat(v17));").count(), 5, "{h}");
        assert_eq!(h.matches("v14 = asuint(1.0f / asfloat(v17));").count(), 1, "{h}");
        compiles("into_else", &h);
        let e = super::without(|| run_group(&into_else(), [8, 8, 1], false)).unwrap_err();
        assert!(e.contains("a branch outside its region"), "{e}");
    }

    #[test]
    fn a_branch_into_the_else_part_on_a_lane_mask_stays_refused() {
        let mut w = into_else();
        w[4] = 0x7c022280;
        w[5] = 0xbf860004;
        assert!(run_group(&w, [48, 1, 1], true).is_err());
    }

    fn past_the_target() -> Vec<u32> {
        vec![
            0x7e220300,
            0x7e0a0300,
            0xbe94037e,
            0x7c222280,
            0xbf880003,
            0x100a0b05,
            0xbf018005,
            0xbf850001,
            0x7e0a0204,
            0xbefe0314,
            0x7e020305,
            0xbf810000,
        ]
    }

    const GROUP: [u32; 3] = [48, 1, 1];

    #[test]
    fn a_branch_just_past_the_target() {
        let h = run_group(&past_the_target(), GROUP, true).unwrap();
        assert_eq!(h.matches("v5 = bb_user(0);").count(), 2, "{h}");
        compiles("past_target", &h);
        let e = super::without(|| run_group(&past_the_target(), GROUP, true)).unwrap_err();
        assert!(e.contains("a branch outside its region"), "{e}");
    }

    #[test]
    fn a_branch_just_past_the_target_on_a_lane_mask_stays_refused() {
        let mut w = past_the_target();
        w[6] = 0x7c020a80;
        w[7] = 0xbf870001;
        assert!(run_group(&w, GROUP, true).is_err());
    }
}
