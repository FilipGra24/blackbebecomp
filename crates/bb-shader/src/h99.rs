
use super::{LoopCx, MRef, Tx};

thread_local! {
    static OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn off() -> bool {
    OFF.with(|o| o.get()) || std::env::var_os("BLACKBEBE_H99_OFF").is_some_and(|v| v == "1")
}

#[cfg(test)]
pub(super) fn without<T>(f: impl FnOnce() -> T) -> T {
    let prev = OFF.with(|o| o.replace(true));
    let r = f();
    OFF.with(|o| o.set(prev));
    r
}

#[derive(Clone, Debug)]
pub(super) struct Way {
    e: MRef,
    last: Option<usize>,
    n: usize,
}

#[derive(Clone, Debug)]
pub(super) struct Join {
    j: u32,
    n: usize,
    n0: usize,
    deep: u32,
    guard: Option<u32>,
    ways: Vec<Way>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct IfStart {
    n0: usize,
    deep: u32,
    guard: Option<u32>,
}

impl Tx {
    pub(super) fn h99_if_start(&self, skip: Option<u32>, cond: &str, has_else: bool) -> Option<IfStart> {
        let l = self.loops.last()?;
        if off() || l.once.is_some() || self.guards.len() != l.guards_at {
            return None;
        }
        let split = skip.is_some() && !has_else && cond.strip_prefix("lm").is_some_and(|u| u.parse::<u32>().is_ok());
        if skip.is_some() && !split {
            return None;
        }
        let deep = self.depth + 1 - l.depth + skip.is_some() as u32;
        Some(IfStart { n0: l.decisions.len(), deep, guard: skip })
    }

    pub(super) fn h99_count(&self) -> usize {
        self.loops.last().map_or(0, |l| l.decisions.len())
    }

    pub(super) fn h99_joined(&mut self, st: Option<IfStart>, ways: &[(super::ExState, usize, bool)], n_then: usize) {
        let Some(st) = st else { return };
        let (true, Some(j)) = (self.masked, self.ex_id) else { return };
        if ways.iter().any(|(e, _, _)| e.ex_poison || (e.masked && e.ex_id == Some(j))) {
            return;
        }
        let mut out = Vec::new();
        for (k, (e, n, arm)) in ways.iter().enumerate() {
            let e = if !e.masked { MRef::All } else { e.ex_id.map(MRef::Id).unwrap_or(MRef::Other) };
            let lo = if k == 0 { st.n0 } else { n_then };
            let last = (*arm && *n > lo).then(|| n - 1);
            out.push(Way { e, last, n: if last.is_some() { *n } else { st.n0 } });
        }
        let n = self.h99_count();
        let l = self.loops.last_mut().unwrap();
        l.h99.push(Join { j, n, n0: st.n0, deep: st.deep, guard: st.guard, ways: out });
    }

    pub(super) fn h99_back(&self, l: &LoopCx, p: u32, back: MRef, entry: Option<MRef>, on: bool) -> bool {
        if off() {
            return false;
        }
        let MRef::Id(b) = back else { return false };
        let n = l.decisions.len();
        let mut guarded = false;
        if !self.h99_join_ok(l, p, b, n, on, 0, &mut guarded) {
            return false;
        }
        if guarded && !on {
            let entry_on = match entry {
                Some(MRef::All) => true,
                Some(MRef::Id(e)) => self.some_lane(e) == Some(None),
                _ => false,
            };
            return entry_on && self.h99_join_ok(l, p, b, n, true, 0, &mut guarded);
        }
        true
    }

    pub(super) fn h99_guard_vacuous(&self, l: &LoopCx, k: usize, gs: &[u32], p: u32, back: MRef, entry: Option<MRef>) -> bool {
        if off() || gs != [p] || !l.h99.iter().any(|r| r.guard == Some(p) && r.n0 <= k && k < r.n) {
            return false;
        }
        let entry_on = match entry {
            Some(MRef::All) => true,
            Some(MRef::Id(e)) => self.some_lane(e) == Some(None),
            _ => false,
        };
        let MRef::Id(b) = back else { return false };
        let mut guarded = false;
        entry_on && self.h99_join_ok(l, p, b, l.decisions.len(), true, 0, &mut guarded)
    }

    #[allow(clippy::too_many_arguments)]
    fn h99_join_ok(&self, l: &LoopCx, p: u32, j: u32, n: usize, on: bool, depth: u32, guarded: &mut bool) -> bool {
        let Some(r) = l.h99.iter().rev().find(|r| r.j == j) else { return false };
        if r.n != n || depth > 6 {
            return false;
        }
        if let Some(g) = r.guard {
            if g != p {
                return false;
            }
            *guarded = true;
        }
        let guards: Vec<u32> = r.guard.into_iter().collect();
        r.ways.iter().all(|w| {
            if let MRef::Id(x) = w.e {
                if self.h99_join_ok(l, p, x, w.n, on, depth + 1, guarded) {
                    return true;
                }
            }
            let d = match w.last {
                Some(k) => {
                    let direct = l.inner.iter().find(|(i, _, _)| *i == k).is_some_and(|(_, gs, deep)| *gs == guards && *deep == r.deep);
                    if !direct {
                        return false;
                    }
                    Some(k)
                }
                None if r.n0 == 0 => None,
                None if !l.inner.iter().any(|(i, _, _)| *i == r.n0 - 1) => Some(r.n0 - 1),
                None => return false,
            };
            let m = d.map_or(p, |k| l.decisions[k].0);
            if on {
                w.e == MRef::Id(m) || (d.is_none() && w.e == MRef::All)
            } else {
                self.within_at(w.e, MRef::Id(m), 0)
            }
        })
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
        let file = std::env::temp_dir().join(format!("bb_h99_{name}.hlsl"));
        std::fs::write(&file, hlsl).unwrap();
        let out = std::process::Command::new(dxc).args(["-nologo", "-T", "ps_6_6", "-E", "main", "-HV", "2021"]).arg(&file).arg("-Fo").arg(file.with_extension("dxil")).output().unwrap();
        assert!(out.status.success(), "{name}: {}\n{hlsl}", String::from_utf8_lossy(&out.stderr));
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_file(file.with_extension("dxil"));
    }

    const STOP: &str = "no mask it carries proved to hold the lanes still in it";

    fn program(then_tail: &[u32], after_if: &[u32]) -> Vec<u32> {
        let mut w = vec![
            0xBE8A_047E,
            0xBE94_0380,
            0xBEB4_0304,
            0xBE9D_0306,
            0xBF09_3414,
            0xBF84_0003,
            0x7E10_02C1,
            0x7E34_02F2,
            0xBF82_0000,
            0x8015_1405,
            0x8016_C107,
            0xD559_0008, 0x0059_0015,
            0x7E2E_0508,
            0x801C_1714,
            0xD402_006A, 0x0000_3A1C,
            0xBF86_0000,
            0xBE96_047E,
            0x7C02_001C,
            0xD501_001A, 0x01A9_E480,
            0x7C28_34F2,
            0x7E10_0214,
            0x8A96_7E16,
            0xBF84_0000,
        ];
        w.extend(then_tail);
        let after = w.len();
        w.extend(after_if);
        let here = w.len() as i32 + 1;
        w.push(0xBF82_0000 | ((4 - here) as u32 & 0xFFFF));
        let out = w.len() as i32;
        let patch = |w: &mut Vec<u32>, at: usize, to: i32| w[at] = (w[at] & 0xFFFF_0000) | ((to - at as i32 - 1) as u32 & 0xFFFF);
        patch(&mut w, 8, out);
        let vccz = w.iter().position(|x| *x == 0xBF86_0000).unwrap();
        patch(&mut w, vccz, after as i32);
        for scc0 in (0..w.len()).filter(|k| w[*k] == 0xBF84_0000).collect::<Vec<_>>() {
            patch(&mut w, scc0, out);
        }
        w.extend([
            0xBEFE_040A,
            0x7E00_0308,
            0x7E02_031A,
            0xF800_180F, 0x0302_0100,
            0xBF81_0000,
        ]);
        w
    }

    #[test]
    fn decision_inside_a_uniform_if() {
        let w = program(&[0xBEFE_0416], &[0x8014_8114]);
        let h = run(&w).unwrap_or_else(|e| panic!("{e}"));
        compiles("uniform_if", &h);
        let e = super::without(|| run(&w)).expect_err("stops without the rule");
        assert!(e.contains(STOP), "{e}");
    }

    #[test]
    fn decision_inside_a_plain_scalar_if() {
        let mut w = program(&[0xBEFE_0416], &[0x8014_8114]);
        let c = w.iter().position(|x| *x == 0xD402_006A).unwrap();
        w[c] = 0xBF06_1D1C;
        w[c + 1] = 0xBF80_0000;
        w[c + 2] = 0xBF84_0000 | (w[c + 2] & 0xFFFF);
        let h = run(&w).unwrap_or_else(|e| panic!("{e}"));
        compiles("plain_if", &h);
        let e = super::without(|| run(&w)).expect_err("stops without the rule");
        assert!(e.contains(STOP), "{e}");
    }

    #[test]
    fn exec_left_at_the_leavers_is_refused() {
        for scalar in [false, true] {
            let mut w = program(&[], &[0x8014_8114]);
            if scalar {
                let c = w.iter().position(|x| *x == 0xD402_006A).unwrap();
                w[c] = 0xBF06_1D1C;
                w[c + 1] = 0xBF80_0000;
                w[c + 2] = 0xBF84_0000 | (w[c + 2] & 0xFFFF);
            }
            let e = run(&w).expect_err("refused");
            assert!(e.contains("lanes leave at different passes"), "{e}");
        }
    }

    #[test]
    fn exec_restored_after_the_decision_is_refused() {
        let w = program(&[0xBEFE_040A], &[0x8014_8114]);
        let e = run(&w).expect_err("refused");
        assert!(e.contains("lanes leave at different passes"), "{e}");
    }

    #[test]
    fn vector_work_after_the_join_is_refused() {
        let w = program(&[0xBEFE_0416], &[0x7E12_0214, 0x8014_8114]);
        let e = run(&w).expect_err("refused");
        assert!(e.contains("lanes leave at different passes") || e.contains("outside its mask"), "{e}");
    }

    #[test]
    fn a_decision_after_the_join_is_refused() {
        let w = program(&[0xBEFE_0416], &[0xBE98_047E, 0x7C22_0C80, 0x8A98_7E18, 0xBF84_0000, 0xBEFE_0418, 0x8014_8114]);
        let e = run(&w).expect_err("refused");
        assert!(e.contains("lanes leave at different passes") || e.contains("does not lie within"), "{e}");
    }

    #[test]
    fn a_decision_in_a_nested_if_is_refused() {
        let mut w = program(&[0xBEFE_0416], &[0x8014_8114]);
        let scc0 = w.iter().rposition(|x| *x & 0xFFFF_0000 == 0xBF84_0000).unwrap();
        w.splice(scc0..scc0, [0xD402_006A, 0x0000_3A1C, 0xBF86_0001]);
        let out_off = (w[scc0 + 3] & 0xFFFF) as i32;
        w[scc0 + 3] = 0xBF84_0000 | (out_off as u32 & 0xFFFF);
        let vccz = w.iter().position(|x| *x & 0xFFFF_0000 == 0xBF86_0000).unwrap();
        w[vccz] += 3;
        w[8] += 3;
        let back = w.iter().rposition(|x| *x & 0xFFFF_0000 == 0xBF82_0000).unwrap();
        w[back] = 0xBF82_0000 | ((4 - back as i32 - 1) as u32 & 0xFFFF);
        let e = run(&w).expect_err("refused");
        assert!(e.contains("lanes leave at different passes") || e.contains("not written yet"), "{e}");
    }
}
