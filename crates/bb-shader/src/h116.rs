
use super::h59::{self, op_reg, reads, writes, kills, V, SCC};
use crate::decode::{Format, Instr, Operand};
use std::collections::{BTreeSet, HashMap, HashSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Getter {
    InstanceId,
    Contribution,
    InstanceIndex,
    Geometry,
    Primitive,
}

impl Getter {
    pub fn hlsl(self) -> &'static str {
        match self {
            Getter::InstanceId => "bb_rq.CandidateInstanceID()",
            Getter::Contribution => "bb_rq.CandidateInstanceContributionToHitGroupIndex()",
            Getter::InstanceIndex => "bb_rq.CandidateInstanceIndex()",
            Getter::Geometry => "(bb_rq.CandidateGeometryIndex() << 8)",
            Getter::Primitive => "bb_rq.CandidatePrimitiveIndex()",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Lambda {
    pub lo: usize,
    pub hi: usize,
    pub commit: u32,
    pub cand: u32,
    pub ptrs: Vec<u32>,
    pub hit: Vec<u32>,
    pub loads: Vec<(usize, u32, Getter)>,
    pub skip: BTreeSet<usize>,
    pub reads_t: bool,
    pub carried: Vec<u32>,
    pub inputs: Vec<u32>,
    pub kept: Vec<u32>,
    pub allow: Vec<usize>,
    pub tests: Vec<usize>,
    pub committed: Vec<(u32, u32)>,
}

impl Lambda {
    pub fn runs(&self, k: usize) -> bool {
        (self.lo..self.hi).contains(&k) && !self.skip.contains(&k)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
struct Addr {
    base: bool,
    node: Option<u32>,
    blas: Option<u32>,
    prim: Option<u32>,
    c: u32,
}

impl Addr {
    fn add(a: Addr, b: Addr) -> Option<Addr> {
        let one = |x: Option<u32>, y: Option<u32>| match (x, y) {
            (Some(_), Some(_)) => Err(()),
            (x, y) => Ok(x.or(y)),
        };
        if a.base && b.base {
            return None;
        }
        Some(Addr { base: a.base || b.base, node: one(a.node, b.node).ok()?, blas: one(a.blas, b.blas).ok()?, prim: one(a.prim, b.prim).ok()?, c: a.c.checked_add(b.c)? })
    }
    fn hi(self) -> Addr {
        Addr { c: 0, ..self }
    }
    fn narrow(self) -> bool {
        !self.base && self.node.is_none() && self.blas.is_none()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sym {
    Ptr(u32),
    Shr3(u32),
    And7(u32),
    Sel4(u32),
    Lt2(u32),
    Zero,
    Lo(Addr),
    Hi(Addr),
    Carry(Addr, Addr, Addr),
    Blas(u32),
    Null,
    Mixed,
}

fn tainted(s: Sym) -> bool {
    !matches!(s, Sym::Zero)
}

fn sdwa_dpp(i: &Instr) -> bool {
    matches!(i.format, Format::Vop1 | Format::Vop2 | Format::Vopc) && matches!(i.bits(8, 0), 233 | 234 | 249 | 250)
}

fn valu(i: &Instr) -> Option<(u32, Vec<Operand>, Option<u32>)> {
    if sdwa_dpp(i) {
        return None;
    }
    match i.format {
        Format::Vop1 => Some((i.bits(24, 17), vec![i.src(8, 0)], None)),
        Format::Vop2 => Some((i.bits(24, 17), vec![i.src(8, 0), Operand::Vgpr(i.bits(16, 9) as u8)], None)),
        Format::Vop3a if co_ci(i.name) && i.bits(15, 15) == 0 && i.bits(63, 59) == 0 => Some((i.bits(7, 0), vec![i.src(40, 32), i.src(49, 41), i.src(58, 50)], Some(i.bits(14, 8)))),
        Format::Vop3a if i.op >= 256 && i.bits(15, 8) == 0 && i.bits(63, 59) == 0 => Some((i.bits(7, 0), vec![i.src(40, 32), i.src(49, 41), i.src(58, 50)], None)),
        Format::Vop3b if i.bits(15, 15) == 0 && i.bits(63, 59) == 0 => Some((i.bits(7, 0), vec![i.src(40, 32), i.src(49, 41), i.src(58, 50)], Some(i.bits(14, 8)))),
        _ => None,
    }
}

pub(super) fn co_ci(n: &str) -> bool {
    matches!(n, "V_ADD_CO_CI_U32" | "V_SUB_CO_CI_U32" | "V_SUBREV_CO_CI_U32")
}

pub(super) fn reads_exact(i: &Instr, wave32: bool) -> Vec<u32> {
    let n = i.name;
    let load = n.contains("LOAD") || (i.format == Format::Mimg && (n.starts_with("IMAGE_SAMPLE") || n.starts_with("IMAGE_GATHER")));
    let mut r = reads(i, wave32);
    if !load {
        return r;
    }
    match i.format {
        Format::Mubuf | Format::Mtbuf => {
            let d = V + i.bits(47, 40);
            r.retain(|x| !(d..d + 4).contains(x));
            let (offen, idxen) = (i.bits(12, 12), i.bits(13, 13));
            let a = V + i.bits(39, 32);
            let used = offen + idxen;
            r.retain(|x| !(*x >= a && *x < a + 2 && *x >= a + used));
        }
        Format::Global | Format::Flat | Format::Scratch => {
            let d = V + i.bits(47, 40);
            r.retain(|x| !(d..d + 4).contains(x));
            if i.bits(54, 48) != 125 {
                let a = V + i.bits(39, 32);
                r.retain(|x| *x != a + 1);
            }
        }
        Format::Mimg => {
            let d = V + i.bits(47, 40);
            r.retain(|x| !(d..d + 4).contains(x) || super::h45::mimg_addr(i).iter().any(|a| V + a == *x));
        }
        _ => {}
    }
    r
}

fn load_kills(i: &Instr) -> Vec<u32> {
    let n = i.name;
    let ok = match i.format {
        Format::Mubuf | Format::Mtbuf => i.bits(16, 16) == 0 && n.contains("LOAD") && !n.contains("D16") && i.bits(55, 55) == 0,
        Format::Global => n.starts_with("GLOBAL_LOAD") && !n.contains("D16") && !n.contains("SHORT") && !n.contains("BYTE"),
        _ => false,
    };
    if !ok {
        return Vec::new();
    }
    let c = if n.ends_with("X4") || n.ends_with("XYZW") {
        4
    } else if n.ends_with("X3") || n.ends_with("XYZ") {
        3
    } else if n.ends_with("X2") || n.ends_with("XY") {
        2
    } else if n.ends_with("DWORD") || n.ends_with("_X") {
        1
    } else {
        return Vec::new();
    };
    let d = V + if i.format == Format::Global { i.bits(63, 56) } else { i.bits(47, 40) };
    (d..d + c).collect()
}

fn forbidden(i: &Instr) -> Option<&'static str> {
    let n = i.name;
    if sdwa_dpp(i) && matches!(i.bits(8, 0), 233 | 234 | 250) {
        return Some("a DPP read of other lanes");
    }
    if n.contains("READLANE") || n.contains("READFIRSTLANE") || n.contains("WRITELANE") || n.contains("PERMLANE") || n.contains("MBCNT") {
        return Some("a read of other lanes");
    }
    if i.format == Format::Ds {
        return Some("LDS");
    }
    if n.contains("STORE") || n.contains("ATOMIC") || i.format == Format::Exp {
        return Some("a memory write");
    }
    if n.starts_with("IMAGE_BVH") || n == "S_ENDPGM" || n.contains("SETPC") || n.contains("SWAPPC") || n.contains("GETPC") || n.starts_with("S_SENDMSG") || n == "S_BARRIER" {
        return Some("control the candidate loop cannot hold");
    }
    if (n == "S_BRANCH" || n.starts_with("S_CBRANCH_")) && n != "S_CBRANCH_EXECZ" {
        return Some("a branch other than on EXEC = 0");
    }
    None
}

fn base_pair(code: &[Instr], head: usize, exit: usize, b: u32) -> bool {
    if b % 2 != 0 || h59::writes_in(code, head, exit, b) || h59::writes_in(code, head, exit, b + 1) {
        return false;
    }
    let mut r = b;
    let mut before = head;
    for _ in 0..8 {
        let Some(d) = h59::last_writer(code, 0, before, r) else { return false };
        if h59::last_writer(code, 0, before, r + 1) != Some(d) {
            return false;
        }
        let i = &code[d];
        match i.name {
            "S_MOV_B64" if i.bits(22, 16) == r && i.bits(7, 0) <= 104 => {
                r = i.bits(7, 0);
                before = d;
            }
            "S_AND_B64" if i.bits(22, 16) == r => {
                let (p, q) = (i.bits(7, 0), i.bits(15, 8));
                for (m, src) in [(p, q), (q, p)] {
                    if m > 104 || src > 104 {
                        continue;
                    }
                    let bfm = h59::last_writer(code, 0, d, m).filter(|&k| code[k].name == "S_BFM_B64" && code[k].bits(22, 16) == m && code[k].src(7, 0) == Operand::Int(32) && code[k].src(15, 8) == Operand::Int(8) && h59::last_writer(code, 0, d, m + 1) == Some(k));
                    if bfm.is_none() {
                        continue;
                    }
                    let Some(s) = (0..head).rev().find(|&k| code[k].name == "S_LSHR_B64" && code[k].bits(15, 8) == 136) else { return false };
                    if code[s].bits(7, 0) != src {
                        continue;
                    }
                    let (a, z) = (s.min(d), s.max(d));
                    if !h59::writes_in(code, a + 1, z, src) && !h59::writes_in(code, a + 1, z, src + 1) {
                        return true;
                    }
                }
                return false;
            }
            _ => return false,
        }
    }
    false
}

struct Scopes {
    path: HashMap<usize, Vec<usize>>,
    apart: HashMap<usize, usize>,
    parent: HashMap<usize, usize>,
}

impl Scopes {
    fn chain(&self, mut a: usize) -> Vec<usize> {
        let mut v = vec![a];
        while let Some(&p) = self.parent.get(&a) {
            v.push(p);
            a = p;
        }
        v
    }
    fn disjoint(&self, a: usize, b: usize) -> bool {
        let (ca, cb) = (self.chain(a), self.chain(b));
        ca.iter().any(|x| self.apart.get(x).is_some_and(|t| cb.contains(t))) || cb.iter().any(|y| self.apart.get(y).is_some_and(|t| ca.contains(t)))
    }
}

fn scopes(code: &[Instr], lo: usize, hi: usize) -> Result<Scopes, (usize, String)> {
    let mut stack: Vec<usize> = vec![0];
    let mut nid = 0usize;
    let mut sc = Scopes { path: HashMap::new(), apart: HashMap::new(), parent: HashMap::new() };
    let mut saved: HashMap<u32, usize> = HashMap::new();
    for k in lo..hi {
        let i = &code[k];
        sc.path.insert(k, stack.clone());
        let n = i.name;
        let d = i.bits(22, 16);
        let mut push = |stack: &mut Vec<usize>, sc: &mut Scopes| {
            nid += 1;
            sc.parent.insert(nid, *stack.last().unwrap());
            stack.push(nid);
            nid
        };
        if (n == "S_MOV_B32" || n == "S_MOV_B64") && i.format == Format::Sop1 && i.src(7, 0) == Operand::ExecLo {
            saved.insert(d, stack.len() - 1);
        } else if n.starts_with("S_AND_SAVEEXEC") {
            saved.insert(d, stack.len() - 1);
            push(&mut stack, &mut sc);
        } else if n.starts_with("V_CMPX") {
            push(&mut stack, &mut sc);
        } else if writes(i).is_none_or(|w| w.contains(&126)) {
            let s0 = h59::sgpr_of(i.src(7, 0));
            match (n, i.format) {
                ("S_ANDN2_B32" | "S_ANDN2_B64", Format::Sop2) if d == 126 && i.src(15, 8) == Operand::ExecLo => {
                    let Some(&dp) = s0.and_then(|s| saved.get(&s)) else { return Err((k, "an else part of a mask not saved in the lambda".into())) };
                    if stack.len() < dp + 2 {
                        return Err((k, "an else part with no then part".into()));
                    }
                    let t = *stack.last().unwrap();
                    stack.truncate(dp + 1);
                    let e = push(&mut stack, &mut sc);
                    sc.apart.insert(e, t);
                }
                ("S_MOV_B32" | "S_MOV_B64", Format::Sop1) if d == 126 => {
                    let Some(&dp) = s0.and_then(|s| saved.get(&s)) else { return Err((k, "EXEC restored from a mask not saved in the lambda".into())) };
                    stack.truncate(dp + 1);
                }
                ("S_AND_B32" | "S_AND_B64", Format::Sop2) if d == 126 && (i.src(7, 0) == Operand::ExecLo || i.src(15, 8) == Operand::ExecLo) => {
                    push(&mut stack, &mut sc);
                }
                _ => return Err((k, format!("EXEC written by {n} in the lambda: not followed"))),
            }
        }
    }
    Ok(sc)
}

#[derive(Default)]
struct Hist(HashMap<u32, Vec<(usize, usize, Option<Sym>, bool)>>);

impl Hist {
    fn set(&mut self, r: u32, at: usize, scope: usize, s: Option<Sym>, left_out: bool) {
        self.0.entry(r).or_default().push((at, scope, s, left_out));
    }
    fn get(&self, r: u32, path: &[usize], sc: &Scopes) -> Option<Sym> {
        self.get_before(r, usize::MAX, path, sc, false)
    }
    fn get_before(&self, r: u32, before: usize, path: &[usize], sc: &Scopes, left: bool) -> Option<Sym> {
        let v = self.0.get(&r)?;
        let me = *path.last().unwrap();
        let (mut pany, mut ptaint) = (false, false);
        let mut covered: Vec<usize> = Vec::new();
        let mix = |pany: bool, ptaint: bool, s: Option<Sym>| if !pany { s } else if ptaint || s.is_some_and(tainted) { Some(Sym::Mixed) } else { None };
        for &(at, w, s, lo) in v.iter().rev() {
            if at >= before {
                continue;
            }
            let s = if left && lo && !s.is_some_and(tainted) { Some(Sym::Mixed) } else { s };
            let ch = sc.chain(w);
            if covered.iter().any(|c| ch.contains(c)) || sc.disjoint(w, me) {
                continue;
            }
            if path.contains(&w) {
                return mix(pany, ptaint, s);
            }
            covered.push(w);
            pany = true;
            ptaint |= s.is_some_and(tainted);
            loop {
                let mut grew = false;
                for (&e, &t) in &sc.apart {
                    let Some(&p) = sc.parent.get(&e) else { continue };
                    if covered.contains(&p) || !covered.iter().any(|c| sc.chain(*c).contains(&e)) {
                        continue;
                    }
                    let ct = sc.chain(t);
                    if covered.iter().any(|c| *c != p && ct.contains(c) && sc.chain(*c).contains(&p)) {
                        covered.push(p);
                        grew = true;
                    }
                }
                if !grew {
                    break;
                }
            }
            if covered.iter().any(|c| path.contains(c)) {
                return mix(pany, ptaint, None);
            }
        }
        if ptaint {
            Some(Sym::Mixed)
        } else {
            None
        }
    }
    fn view(&self, path: &[usize], sc: &Scopes) -> HashMap<u32, Sym> {
        self.0.keys().filter_map(|&r| self.get(r, path, sc).map(|s| (r, s))).collect()
    }
}

fn scalar(i: &Instr) -> bool {
    matches!(i.format, Format::Sop1 | Format::Sop2 | Format::Sopk | Format::Sopc | Format::Smem)
}

fn reg_of(o: Operand) -> Option<u32> {
    op_reg(o)
}

pub(super) fn lambda(code: &[Instr], head: usize, exit: usize, t_reg: u32, wave32: bool) -> Result<Lambda, Option<String>> {
    h59::with_precise(|| lambda_inner(code, head, exit, t_reg, wave32))
}

fn lambda_inner(code: &[Instr], head: usize, exit: usize, t_reg: u32, wave32: bool) -> Result<Lambda, Option<String>> {
    let e = |k: usize, what: &str| Some(format!("+{:#x}: any-hit lambda: {what}", code[k].at));
    let tw: Vec<usize> = (head..exit).filter(|&k| writes(&code[k]).is_none_or(|w| w.contains(&(V + t_reg)))).collect();
    let [c, o] = tw[..] else { return Err(None) };
    let Some((_, Operand::Vgpr(keep), Operand::Vgpr(cand), m)) = h59::cndmask(&code[c]) else { return Err(None) };
    if keep as u32 != t_reg || !(code[o].name == "V_MOV_B32" && code[o].format == Format::Vop1 && code[o].src(8, 0) == Operand::Vgpr(cand)) {
        return Err(None);
    }
    let cand = cand as u32;
    let Some(m) = reg_of(m).filter(|&x| x < 106 || x == 106) else { return Err(e(c, "the commit mask is not an SGPR")) };
    let ex = |k: usize| writes(&code[k]).is_none_or(|w| w.contains(&126));
    let arms: Vec<usize> = (c + 1..o).filter(|&k| ex(k)).collect();
    let [a] = arms[..] else { return Err(e(c, "not one EXEC write between the commit and the opaque copies")) };
    let ai = &code[a];
    let andn2 = (ai.name == "S_ANDN2_B32" || ai.name == "S_ANDN2_B64") && ai.bits(22, 16) == 126 && ai.src(15, 8) == Operand::ExecLo;
    let Some(so) = h59::sgpr_of(ai.src(7, 0)).filter(|_| andn2) else { return Err(e(a, &format!("the opaque lanes are made by {} (s_andn2 exec, sO, exec measured)", ai.name))) };
    let mut commits: Vec<(u32, u32)> = Vec::new();
    let mut cb = a;
    while cb > head {
        let k = cb - 1;
        match h59::cndmask(&code[k]) {
            Some((d, Operand::Vgpr(x), Operand::Vgpr(s), mm)) if x as u32 == d && reg_of(mm) == Some(m) => {
                commits.push((d, s as u32));
                cb = k;
            }
            _ => break,
        }
    }
    if cb > c || commits.is_empty() {
        return Err(e(c, "the T commit is not in the block of commits before the opaque lanes"));
    }
    let mut copies: Vec<(u32, u32)> = Vec::new();
    let mut k = a + 1;
    let restore = loop {
        if k >= exit {
            return Err(e(a, "no EXEC restore after the opaque copies"));
        }
        let i = &code[k];
        if ex(k) {
            if (i.name == "S_MOV_B32" || i.name == "S_MOV_B64") && i.bits(22, 16) == 126 && h59::sgpr_of(i.src(7, 0)).is_some() {
                break k;
            }
            return Err(e(k, &format!("the opaque lanes end with {}", i.name)));
        }
        match (i.name, i.format) {
            ("V_MOV_B32", Format::Vop1) => match i.src(8, 0) {
                Operand::Vgpr(s) => copies.push((i.bits(24, 17), s as u32)),
                _ => return Err(e(k, "an opaque-lane write that is not a copy (a loop state: ACCEPT_FIRST_HIT or a shape not measured)")),
            },
            ("V_LSHRREV_B64", Format::Vop3a) if i.src(40, 32) == Operand::Int(0) && i.bits(15, 8) == 0 && i.bits(63, 59) == 0 => match i.src(49, 41) {
                Operand::Vgpr(s) => {
                    copies.push((i.bits(7, 0), s as u32));
                    copies.push((i.bits(7, 0) + 1, s as u32 + 1));
                }
                _ => return Err(e(k, "a 64-bit opaque copy of a non-VGPR")),
            },
            ("S_WAITCNT", _) | ("S_NOP", _) => {}
            (n, _) => return Err(e(k, &format!("{n} among the opaque copies (a loop state: ACCEPT_FIRST_HIT or a shape not measured)"))),
        }
        k += 1;
    };
    let cs: BTreeSet<(u32, u32)> = commits.iter().copied().collect();
    let os: BTreeSet<(u32, u32)> = copies.iter().copied().collect();
    if cs != os {
        return Err(e(a, &format!("the lambda's commits {cs:?} and the opaque copies {os:?} differ")));
    }
    let Some(ks) = h59::last_writer(code, head, cb, so) else { return Err(e(a, "sO is not written in the loop")) };
    let si = &code[ks];
    if !((si.name == "S_MOV_B32" || si.name == "S_MOV_B64") && si.src(7, 0) == Operand::ExecLo) {
        return Err(e(ks, &format!("sO is written by {} (s_mov sO, exec measured)", si.name)));
    }
    let Some(kx) = (ks + 1..cb).find(|&k| ex(k)) else { return Err(e(ks, "no non-opaque cmpx after sO")) };
    let x = &code[kx];
    if !(x.name == "V_CMPX_NE_I32" || x.name == "V_CMPX_NE_U32") || x.format != Format::Vopc || x.src(8, 0) != Operand::Int(1) || sdwa_dpp(x) {
        return Err(e(kx, &format!("the lanes are narrowed by {} (v_cmpx_ne 1, opacity measured)", x.name)));
    }
    let lo = kx + 2;
    if code.get(kx + 1).is_none_or(|b| b.name != "S_CBRANCH_EXECZ" || h59::branch_target(code, b) != Some(a)) {
        return Err(e(kx, "the non-opaque cmpx is not followed by a jump on EXEC = 0 to the opaque lanes"));
    }
    let op = x.bits(16, 9);
    let w = |k: usize, v: u32, name: &str| h59::last_writer(code, head, k, V + v).filter(|&j| code[j].name == name && h59::vdst(&code[j]) == Some(v));
    let Some(ka) = w(kx, op, "V_AND_OR_B32").filter(|&j| matches!((code[j].src(40, 32), code[j].src(49, 41)), (p, q) if (p, q) == (Operand::Vgpr(op as u8), Operand::Int(1)) || (p, q) == (Operand::Int(1), Operand::Vgpr(op as u8)))) else { return Err(e(kx, "the opacity is not (o & 1) | force bits")) };
    let Operand::Vgpr(fb) = code[ka].src(58, 50) else { return Err(e(ka, "the force bits are not a VGPR")) };
    let Some(kb) = w(ka, fb as u32, "V_BFE_U32").filter(|&j| code[j].src(49, 41) == Operand::Int(4) && code[j].src(58, 50) == Operand::Int(2)) else { return Err(e(ka, "the force bits are not bits 4..5 of the ray state")) };
    let Some(kg) = h59::last_writer(code, head, ks, 126) else { return Err(e(ks, "no EXEC gate before the lambda")) };
    let g = &code[kg];
    if !(g.name == "S_AND_SAVEEXEC_B32" || g.name == "S_AND_SAVEEXEC_B64") {
        return Err(e(kg, &format!("the lambda's EXEC gate is {} (s_and_saveexec measured)", g.name)));
    }
    if let Some(k) = (kg + 1..lo).find(|&k| h59::is_branch(code[k].name) && code[k].name != "S_CBRANCH_EXECZ") {
        return Err(e(k, "a branch between the gate and the lambda"));
    }
    let Some(sy) = h59::sgpr_of(g.src(7, 0)) else { return Err(e(kg, "the gate reads a non-register")) };
    let Some(kn) = h59::last_writer(code, head, kg, sy) else { return Err(e(kg, "the gate's mask is not written in the loop")) };
    let n = &code[kn];
    if !(n.name == "S_NOR_B32" || n.name == "S_NOR_B64") || n.bits(22, 16) != sy {
        return Err(e(kn, &format!("the gate's mask is made by {} (s_nor of the failing tests measured)", n.name)));
    }
    let mut tests = Vec::new();
    for s in [n.src(7, 0), n.src(15, 8)] {
        let Some(sg) = h59::sgpr_of(s) else { return Err(e(kn, "the gate's NOR reads a non-register")) };
        h59::or_leaves(code, head, kn, sg, 1, &mut tests).map_err(Some)?;
    }
    let hi = cb;
    for k in lo..hi {
        if let Some(why) = forbidden(&code[k]) {
            return Err(e(k, &format!("{} in the lambda: {why}", code[k].name)));
        }
        if h59::is_branch(code[k].name) && h59::branch_target(code, &code[k]).is_none_or(|t| t <= k || t > hi) {
            return Err(e(k, "a branch out of the lambda"));
        }
    }
    let hit: Vec<u32> = commits.iter().map(|x| x.1).filter(|&s| s != cand && hit_kind(code, head, kx, s)).collect();
    let pend: Vec<u32> = commits.iter().map(|x| x.1).filter(|&s| s != cand && !hit.contains(&s)).collect();
    let sc = scopes(code, lo, hi).map_err(|(k, w)| e(k, &w))?;
    let mut hist = Hist::default();
    for &p in &pend {
        hist.set(V + p, 0, 0, Some(Sym::Ptr(p)), false);
    }
    let mut skip = BTreeSet::new();
    let mut loads = Vec::new();
    let mut nulls: Vec<u32> = Vec::new();
    let mut base_ok: HashMap<u32, bool> = HashMap::new();
    let mut is_base = |r: u32| -> bool { *base_ok.entry(r & !1).or_insert_with(|| r < 104 && base_pair(code, head, exit, r & !1)) };
    for k in lo..hi {
        let i = &code[k];
        let rd = reads_exact(i, wave32);
        let here = sc.path[&k].clone();
        let ws = if scalar(i) { 0 } else { *here.last().unwrap() };
        let mut sym = hist.view(&here, &sc);
        for &r in &rd {
            if r < 104 && !sym.contains_key(&r) && (matches!(i.format, Format::Vop1 | Format::Vop2 | Format::Vop3a | Format::Vop3b)) && is_base(r) {
                let b = Addr { base: true, ..Default::default() };
                let x = if r % 2 == 0 { Sym::Lo(b) } else { Sym::Hi(b) };
                hist.set(r, 0, 0, Some(x), false);
                sym.insert(r, x);
            }
        }
        let get = |o: Operand, sym: &HashMap<u32, Sym>| -> Option<Sym> {
            match o {
                Operand::Int(0) => Some(Sym::Zero),
                o => reg_of(o).and_then(|r| sym.get(&r).copied()),
            }
        };
        let any_t = rd.iter().any(|r| sym.get(r).is_some_and(|s| tainted(*s)));
        let mut out: Option<Vec<(u32, Sym)>> = None;
        let mut keep = false;
        if let Some((d, s, sd)) = valu(i) {
            let g = |j: usize| get(s[j], &sym);
            let lowview = |x: Option<Sym>| -> Option<Addr> {
                match x? {
                    Sym::Lo(a) => Some(a),
                    Sym::Zero => Some(Addr::default()),
                    _ => None,
                }
            };
            let hiview = |x: Option<Sym>, a: Addr| -> bool {
                match x {
                    Some(Sym::Hi(h)) => h == a.hi(),
                    Some(Sym::Zero) => a.narrow(),
                    _ => false,
                }
            };
            out = match i.name {
                "V_MOV_B32" if i.format == Format::Vop1 => match s[0] {
                    Operand::Int(0) => Some(vec![(V + d, Sym::Zero)]),
                    o => g(0).filter(|_| reg_of(o).is_some()).map(|x| vec![(V + d, x)]),
                },
                "V_LSHRREV_B32" if s[0] == Operand::Int(3) => match g(1) {
                    Some(Sym::Ptr(p)) => Some(vec![(V + d, Sym::Shr3(p))]),
                    _ => None,
                },
                "V_AND_B32" if s[0] == Operand::Int(7) => match g(1) {
                    Some(Sym::Ptr(p)) => Some(vec![(V + d, Sym::And7(p))]),
                    _ => None,
                },
                "V_LSHL_ADD_U32" if s[1] == Operand::Int(2) && s[2] == Operand::Int(52) => match g(0) {
                    Some(Sym::And7(p)) => Some(vec![(V + d, Sym::Sel4(p))]),
                    _ => None,
                },
                "V_CNDMASK_B32" => {
                    let mk = if i.format == Format::Vop2 { Some(106) } else { reg_of(s[2]) };
                    match (s[0], s.get(1).copied(), mk.and_then(|r| sym.get(&r).copied())) {
                        (Operand::Int(0), Some(Operand::Int(0)), _) => Some(vec![(V + d, Sym::Zero)]),
                        (Operand::Int(52), Some(x), Some(Sym::Lt2(p))) if get(x, &sym) == Some(Sym::Sel4(p)) => Some(vec![(V + d, Sym::Lo(Addr { prim: Some(p), ..Default::default() }))]),
                        _ => None,
                    }
                }
                "V_LSHLREV_B64" if i.format == Format::Vop3a => match (s[0], reg_of(s[1])) {
                    (Operand::Int(sh), Some(r)) => {
                        let (l, h) = (sym.get(&r).copied(), sym.get(&(r + 1)).copied());
                        let a = match (sh, l, h) {
                            (6, Some(Sym::Shr3(p)), Some(Sym::Zero)) => Some(Addr { node: Some(p), ..Default::default() }),
                            (8, Some(Sym::Blas(q)), Some(Sym::Zero)) => Some(Addr { blas: Some(q), ..Default::default() }),
                            _ => None,
                        };
                        a.map(|a| vec![(V + d, Sym::Lo(a)), (V + d + 1, Sym::Hi(a.hi()))])
                    }
                    _ => None,
                },
                "V_LSHRREV_B64" if i.format == Format::Vop3a && s[0] == Operand::Int(0) => reg_of(s[1]).and_then(|r| Some(vec![(V + d, *sym.get(&r)?), (V + d + 1, *sym.get(&(r + 1))?)])),
                "V_ADD_CO_U32" if i.format == Format::Vop3b => {
                    let (x, y) = (lowview(g(0)), lowview(g(1)));
                    match (x, y, sd) {
                        (Some(x), Some(y), Some(c)) => Addr::add(x, y).map(|t| vec![(V + d, Sym::Lo(t)), (c, Sym::Carry(t, x, y))]),
                        _ => None,
                    }
                }
                "V_ADD_CO_CI_U32" => {
                    let cr = if i.format == Format::Vop2 { Some(106) } else { reg_of(s[2]) };
                    match cr.and_then(|r| sym.get(&r).copied()) {
                        Some(Sym::Carry(t, x, y)) if (hiview(g(0), x) && hiview(g(1), y)) || (hiview(g(0), y) && hiview(g(1), x)) => {
                            let mut v = vec![(V + d, Sym::Hi(t.hi()))];
                            if let Some(c) = sd {
                                v.push((c, Sym::Zero));
                            }
                            Some(v)
                        }
                        _ => None,
                    }
                }
                "V_OR_B32" => {
                    let (cst, r) = match (s[0], s[1]) {
                        (Operand::Int(c), r) if c >= 0 => (Some(c as u32), r),
                        (Operand::Literal(c), r) => (Some(c), r),
                        _ => (None, s[1]),
                    };
                    match (cst, get(r, &sym)) {
                        (Some(cv), Some(Sym::Lo(a))) if cv < 64 && a.prim.is_none() && a.c == 0 && !a.narrow() => Some(vec![(V + d, Sym::Lo(Addr { c: cv, ..a }))]),
                        _ => None,
                    }
                }
                "V_MIN_U32" => match (g(0), g(1)) {
                    (Some(Sym::Ptr(_)), Some(Sym::Ptr(_))) => {
                        keep = true;
                        nulls.push(V + d);
                        Some(vec![(V + d, Sym::Null)])
                    }
                    _ => None,
                },
                _ => None,
            };
        }
        if out.is_none() {
            if let Some((name, dst, a0, b0)) = h59::compare(i).or_else(|| cmpx_of(i)) {
                match (name, a0, get(b0, &sym)) {
                    ("V_CMP_GT_U32", Operand::Int(2), Some(Sym::And7(p))) => out = Some(vec![(dst, Sym::Lt2(p))]),
                    ("V_CMP_NE_I32" | "V_CMP_NE_U32" | "V_CMPX_NE_I32" | "V_CMPX_NE_U32", Operand::Int(0), Some(Sym::Null)) => {
                        keep = true;
                        out = Some(Vec::new());
                    }
                    _ => {}
                }
            }
        }
        if out.is_none() && i.format == Format::Global && i.name.starts_with("GLOBAL_LOAD") && any_t {
            let a = i.bits(39, 32);
            if i.name != "GLOBAL_LOAD_DWORD" || i.bits(54, 48) != 125 {
                return Err(e(k, &format!("{} of a node address (one dword, no SGPR base, measured)", i.name)));
            }
            let off = ((i.bits(11, 0) << 20) as i32) >> 20;
            let (Some(Sym::Lo(at)), Some(Sym::Hi(ah))) = (sym.get(&(V + a)).copied(), sym.get(&(V + a + 1)).copied()) else { return Err(e(k, "a node load whose address is not a node address followed")) };
            if ah != at.hi() || off < 0 {
                return Err(e(k, "a node load's address halves are of different sums"));
            }
            let f = at.c + off as u32;
            let dst = i.bits(63, 56);
            let what = match (at.base, at.node, at.blas, at.prim) {
                (true, Some(p), None, None) => match f {
                    60 => {
                        skip.insert(k);
                        hist.set(V + dst, k, ws, Some(Sym::Blas(p)), true);
                        continue;
                    }
                    48 => Getter::InstanceId,
                    52 => Getter::Contribution,
                    112 => Getter::InstanceIndex,
                    f => return Err(e(k, &format!("instance node +{f}: a getter not written"))),
                },
                (false, Some(l), Some(_), None) if f == 48 && l != at.blas.unwrap() => Getter::Geometry,
                (false, Some(l), Some(_), Some(q)) if f == 0 && l == q && l != at.blas.unwrap() => Getter::Primitive,
                _ => return Err(e(k, &format!("a node load at {at:?} +{off}: not a getter's probe address"))),
            };
            if let Some(b) = at.blas {
                if at.node.is_some_and(|l| l == b) {
                    return Err(e(k, "the leaf and the instance are the same pointer"));
                }
            }
            loads.push((k, dst, what));
            hist.set(V + dst, k, ws, None, false);
            continue;
        }
        match out {
            Some(v) => {
                let all_t = v.iter().any(|x| tainted(x.1));
                let left = (all_t || any_t) && !keep;
                for r in writes(i).unwrap_or_default() {
                    hist.set(r, k, ws, None, left);
                }
                for (r, s) in v {
                    hist.set(r, k, ws, Some(s), left);
                }
                if left {
                    skip.insert(k);
                }
            }
            None => {
                if any_t {
                    let r = rd.iter().find(|r| sym.get(r).is_some_and(|s| tainted(*s))).unwrap();
                    return Err(e(k, &format!("{} reads {} (a node address or pending value: {:?}), not a getter measured", i.name, name(*r), sym[r])));
                }
                match writes(i) {
                    Some(w) => {
                        for r in w {
                            hist.set(r, k, ws, None, false);
                        }
                    }
                    None => return Err(e(k, &format!("{} in the lambda may write any register", i.name))),
                }
            }
        }
    }
    let _ = &nulls;
    let ptrs: Vec<u32> = pend.iter().copied().filter(|p| (lo..hi).any(|k| !skip.contains(&k) && code[k].name == "V_MIN_U32" && reads_exact(&code[k], wave32).contains(&(V + p)))).collect();
    let translated = |k: usize| (lo..hi).contains(&k) && !skip.contains(&k) && !loads.iter().any(|l| l.0 == k);
    let mut walker: HashSet<u32> = HashSet::new();
    let mut left_w: HashSet<u32> = HashSet::new();
    for k in head..exit {
        if translated(k) || loads.iter().any(|l| l.0 == k) {
            continue;
        }
        if (lo..hi).contains(&k) {
            left_w.extend(writes(&code[k]).unwrap_or_default());
            continue;
        }
        match writes(&code[k]) {
            Some(w) => walker.extend(w),
            None => return Err(e(k, "an instruction of the walk may write any register")),
        }
    }
    struct Scope {
        defs: HashSet<u32>,
        then: Option<HashSet<u32>>,
        id: usize,
    }
    let mut nid = 0usize;
    let mut path: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut stack = vec![Scope { defs: [V + cand].into_iter().chain(ptrs.iter().chain(hit.iter()).map(|p| V + p)).collect(), then: None, id: 0 }];
    let jumps: Vec<(usize, usize)> = (lo..hi).filter(|&b| code[b].name == "S_CBRANCH_EXECZ").filter_map(|b| h59::branch_target(code, &code[b]).map(|t| (b, t))).collect();
    let mut saved: HashMap<u32, usize> = HashMap::new();
    let mut reads_t = false;
    let mut carried: BTreeSet<u32> = BTreeSet::new();
    let mut inputs: BTreeSet<u32> = BTreeSet::new();
    let body_writes: HashSet<u32> = (lo..hi).filter(|&k| translated(k) || loads.iter().any(|l| l.0 == k)).flat_map(|k| writes(&code[k]).unwrap_or_default()).collect();
    for k in lo..hi {
        let i = &code[k];
        if skip.contains(&k) {
            continue;
        }
        path.insert(k, stack.iter().map(|s| s.id).collect());
        let rd: Vec<u32> = if loads.iter().any(|l| l.0 == k) { Vec::new() } else { reads_exact(i, wave32) };
        for r in rd {
            if r == 126 || r == 127 {
                continue;
            }
            let defined = stack.iter().any(|s| s.defs.contains(&r));
            if r == V + t_reg && !defined {
                reads_t = true;
                continue;
            }
            if walker.contains(&r) {
                if !defined {
                    return Err(e(k, &format!("{} reads {} where the body has not written it for every lane (the walk's own value)", i.name, name(r))));
                }
            } else if left_w.contains(&r) && !defined && (hist.get_before(r, k, &sc.path[&k], &sc, true).is_some_and(tainted) || hist.get_before(r, usize::MAX, &[0], &sc, true).is_some_and(tainted)) {
                return Err(e(k, &format!("{} reads {} where left-out address code may have written it", i.name, name(r))));
            } else if !defined {
                inputs.insert(r);
                if body_writes.contains(&r) {
                    carried.insert(r);
                }
            }
        }
        let n = i.name;
        let wr = writes(i).unwrap_or_default();
        let d = i.bits(22, 16);
        if (n == "S_MOV_B32" || n == "S_MOV_B64") && i.format == Format::Sop1 && i.src(7, 0) == Operand::ExecLo {
            saved.insert(d, stack.len() - 1);
        } else if n.starts_with("S_AND_SAVEEXEC") {
            saved.insert(d, stack.len() - 1);
            let wave = !jumps.iter().any(|&(b, t)| b < k && k < t);
            let top = stack.len() - 1;
            for r in [d, d + 1].into_iter().take(if n.ends_with("B64") { 2 } else { 1 }) {
                stack[if wave { 0 } else { top }].defs.insert(r);
            }
            { nid += 1; stack.push(Scope { defs: HashSet::new(), then: None, id: nid }); }
        } else if n.starts_with("V_CMPX") {
            { nid += 1; stack.push(Scope { defs: HashSet::new(), then: None, id: nid }); }
        } else if wr.contains(&126) {
            let s0 = h59::sgpr_of(i.src(7, 0));
            match (n, i.format) {
                ("S_ANDN2_B32" | "S_ANDN2_B64", Format::Sop2) if d == 126 && i.src(15, 8) == Operand::ExecLo => {
                    let Some(&dp) = s0.and_then(|s| saved.get(&s)) else { return Err(e(k, "an else part of a mask not saved in the lambda")) };
                    if stack.len() < dp + 2 {
                        return Err(e(k, "an else part with no then part"));
                    }
                    let then = stack[dp + 1].defs.clone();
                    stack.truncate(dp + 1);
                    nid += 1;
                    stack.push(Scope { defs: HashSet::new(), then: Some(then), id: nid });
                }
                ("S_MOV_B32" | "S_MOV_B64", Format::Sop1) if d == 126 => {
                    let Some(&dp) = s0.and_then(|s| saved.get(&s)) else { return Err(e(k, "EXEC restored from a mask not saved in the lambda")) };
                    if stack.len() > dp + 1 {
                        let s = &stack[dp + 1];
                        let join: Vec<u32> = s.then.as_ref().map(|t| t.intersection(&s.defs).copied().collect()).unwrap_or_default();
                        stack.truncate(dp + 1);
                        stack[dp].defs.extend(join);
                    }
                }
                ("S_AND_B32" | "S_AND_B64", Format::Sop2) if d == 126 && (i.src(7, 0) == Operand::ExecLo || i.src(15, 8) == Operand::ExecLo) => {
                    { nid += 1; stack.push(Scope { defs: HashSet::new(), then: None, id: nid }); }
                }
                _ => return Err(e(k, &format!("EXEC written by {n} in the lambda: not followed"))),
            }
            continue;
        }
        let top = stack.len() - 1;
        if loads.iter().any(|l| l.0 == k) {
            stack[top].defs.insert(V + i.bits(63, 56));
        }
        let wave = scalar(i) && !jumps.iter().any(|&(b, t)| b < k && k < t);
        for r in kills(i, wave32).into_iter().chain(load_kills(i)) {
            stack[if wave { 0 } else { top }].defs.insert(r);
        }
    }
    for &(k, dst, g) in &loads {
        if !matches!(g, Getter::InstanceId | Getter::Contribution | Getter::Geometry) {
            continue;
        }
        for j in k + 1..hi {
            let i = &code[j];
            if skip.contains(&j) {
                continue;
            }
            if reads_exact(i, wave32).contains(&(V + dst)) && !sc.disjoint(*sc.path[&j].last().unwrap(), *sc.path[&k].last().unwrap()) {
                let ok = match (g, valu(i)) {
                    (Getter::Geometry, Some((_, s, _))) => i.name == "V_LSHRREV_B32" && s[0] == Operand::Int(8) && s[1] == Operand::Vgpr(dst as u8),
                    (_, Some((_, s, _))) if i.name == "V_AND_B32" => {
                        let other = if s[1] == Operand::Vgpr(dst as u8) { s[0] } else { s[1] };
                        matches!(other, Operand::Literal(m) if m & 0xff00_0000 == 0) || matches!(other, Operand::Int(m) if (0..=64).contains(&m))
                    }
                    _ => false,
                };
                if !ok {
                    return Err(e(j, &format!("the {g:?} dword v{dst} is read by {} (only its getter's bits are the PC's)", i.name)));
                }
            }
            if kills(i, wave32).contains(&(V + dst)) && path.get(&j).and_then(|p| p.last()).is_some_and(|id| path.get(&k).is_some_and(|q| q.contains(id))) {
                break;
            }
        }
    }
    if stack.len() != 1 {
        return Err(e(hi.min(exit - 1), &format!("the lambda ends with EXEC narrowed ({} scopes deep), not its entry EXEC", stack.len() - 1)));
    }
    let _ = restore;
    let allow = vec![kb];
    let kept: Vec<u32> = left_w.iter().copied().filter(|r| !walker.contains(r) && hist.get_before(*r, usize::MAX, &[0], &sc, true).is_none_or(|x| !tainted(x)) && (lo..hi).any(|k| !skip.contains(&k) && writes(&code[k]).is_some_and(|w| w.contains(r)))).collect();
    Ok(Lambda { kept, lo, hi, commit: m, cand, ptrs, hit, loads, skip, reads_t, carried: carried.into_iter().collect(), inputs: inputs.into_iter().collect(), allow, tests, committed: commits })
}

fn hit_kind(code: &[Instr], head: usize, before: usize, h: u32) -> bool {
    let vg = |o: Operand| if let Operand::Vgpr(v) = o { Some(v as u32) } else { None };
    let wr = |k: usize, v: u32, name: &str| h59::last_writer(code, head, k, V + v).filter(|&j| code[j].name == name && h59::vdst(&code[j]) == Some(v));
    let Some(kx) = wr(before, h, "V_XOR_B32").filter(|&j| code[j].format == Format::Vop2) else { return false };
    let (mut state, mut det) = (false, false);
    for x in [vg(code[kx].src(8, 0)), Some(code[kx].bits(16, 9))] {
        let Some(x) = x else { return false };
        if wr(kx, x, "V_BFE_U32").is_some_and(|j| code[j].format == Format::Vop3a && code[j].src(49, 41) == Operand::Int(1) && code[j].src(58, 50) == Operand::Int(1)) {
            state = true;
        } else if let Some(j) = wr(kx, x, "V_CNDMASK_B32") {
            let Some((_, Operand::Literal(0xff), Operand::Vgpr(z), mk)) = h59::cndmask(&code[j]) else { return false };
            let zw = wr(j, z as u32, "V_MOV_B32").is_some_and(|q| code[q].src(8, 0) == Operand::Literal(0xfe));
            let Some(ms) = h59::sgpr_of(mk) else { return false };
            let dt = h59::last_writer(code, head, j, ms).and_then(|q| h59::compare(&code[q]).filter(|x| x.1 == ms));
            det = zw && matches!(dt, Some(("V_CMP_LT_F32", _, Operand::Int(0), Operand::Vgpr(_))));
        } else {
            return false;
        }
    }
    state && det
}

fn cmpx_of(i: &Instr) -> Option<(&'static str, u32, Operand, Operand)> {
    if i.name.starts_with("V_CMPX_") && i.format == Format::Vopc && !sdwa_dpp(i) {
        return Some((i.name, 106, i.src(8, 0), Operand::Vgpr(i.bits(16, 9) as u8)));
    }
    None
}

fn name(r: u32) -> String {
    if (V..SCC).contains(&r) {
        format!("v{}", r - V)
    } else if r == SCC {
        "scc".into()
    } else if r >= 126 {
        "exec".into()
    } else if r >= 106 {
        "vcc".into()
    } else {
        format!("s{r}")
    }
}
