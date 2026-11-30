
use super::{branch_target, is_branch, At, Error, Translation, S, Tx};
use crate::decode::{Format, Instr};

#[derive(Clone, Default)]
pub(super) struct H77 {
    pub live: Option<u128>,
    key: Option<(usize, usize, u64)>,
    pub h83: Option<super::h83::Site>,
    pub h83_dead: u128,
}

thread_local! {
    static OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static MODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CACHE: std::cell::RefCell<Option<(u64, std::rc::Rc<Vec<u128>>)>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn retry(first: Result<Translation, Error>, again: impl FnOnce() -> Result<Translation, Error>) -> Result<Translation, Error> {
    let e = match first {
        Ok(t) => return Ok(t),
        Err(e) => e,
    };
    if OFF.with(|o| o.get()) || env_off() {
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

pub(super) fn with_mode<T>(f: impl FnOnce() -> T) -> T {
    let prev = MODE.with(|m| m.replace(true));
    let r = f();
    MODE.with(|m| m.set(prev));
    r
}

pub(super) fn mode_on() -> bool {
    !OFF.with(|o| o.get()) && MODE.with(|m| m.get()) && !env_off()
}

fn env_off() -> bool {
    static ENV_OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENV_OFF.get_or_init(|| std::env::var_os("BLACKBEBE_H77_OFF").is_some())
}

#[cfg(test)]
pub(crate) fn without<T>(f: impl FnOnce() -> T) -> T {
    OFF.with(|o| o.set(true));
    let r = f();
    OFF.with(|o| o.set(false));
    r
}

const ALL: u128 = (1u128 << 106) - 1;

fn bits(regs: impl IntoIterator<Item = u32>) -> u128 {
    let mut m = 0u128;
    for r in regs {
        if r < 106 {
            m |= 1u128 << r;
        }
    }
    m
}

fn reads(i: &Instr, wave32: bool) -> u128 {
    let mut m = bits(super::h59::reads(i, wave32));
    if i.name.starts_with("V_INTERP_") && matches!(i.format, Format::Vop3a | Format::Vop3b) {
        m = 0;
        for x in [i.bits(49, 41), i.bits(58, 50)] {
            if x < 106 {
                m |= 1u128 << x;
            }
        }
        m |= bits([124]);
    }
    if i.format == Format::Smem && (i.name.contains("STORE") || i.name.contains("ATOMIC")) {
        let d = i.bits(12, 6);
        m |= bits(d..d + 16);
    }
    m
}

fn kills(i: &Instr, wave32: bool) -> u128 {
    bits(super::h59::kills(i, wave32))
}

pub(super) fn live_in(code: &[Instr], index: &At, wave32: bool) -> Vec<u128> {
    let n = code.len();
    let mut live = vec![0u128; n + 1];
    let succ = |k: usize| -> Option<Vec<usize>> {
        let i = &code[k];
        match i.name {
            "S_ENDPGM" | "S_ENDPGM_SAVED" | "S_ENDPGM_ORDERED_PS_DONE" | "S_CODE_END" => Some(Vec::new()),
            _ if is_branch(i.name) => {
                let t = branch_target(index, i)?;
                Some(if i.name == "S_BRANCH" { vec![t] } else { vec![k + 1, t] })
            }
            n if n.starts_with("S_CBRANCH") || n.contains("SETPC") || n.contains("SWAPPC") => None,
            _ => Some(vec![k + 1]),
        }
    };
    let mut changed = true;
    while changed {
        changed = false;
        for k in (0..n).rev() {
            let out = match succ(k) {
                None => ALL,
                Some(s) => s.iter().fold(0u128, |m, &j| m | live.get(j).copied().unwrap_or(ALL)),
            };
            let i = &code[k];
            let v = reads(i, wave32) | (out & !kills(i, wave32));
            if v != live[k] {
                live[k] = v;
                changed = true;
            }
        }
    }
    live
}

impl Tx {
    pub(super) fn h77_at(&mut self, code: &[Instr], index: &At, at: usize) {
        self.h77.h83 = None;
        self.h77.h83_dead = 0;
        if !mode_on() {
            self.h77.live = None;
            return;
        }
        let table = self.h77_table(code, index).1;
        self.h77.live = Some(table.get(at).copied().unwrap_or(ALL));
    }

    pub(super) fn h77_table(&mut self, code: &[Instr], index: &At) -> (u64, std::rc::Rc<Vec<u128>>) {
        let key = match self.h77.key {
            Some((p, l, k)) if (p, l) == (code.as_ptr() as usize, code.len()) => k,
            _ => {
                let mut k = 0xcbf2_9ce4_8422_2325u64 ^ self.wave32 as u64;
                for i in code {
                    for w in &i.words {
                        k = (k ^ *w as u64).wrapping_mul(0x100_0000_01b3);
                    }
                    k = (k ^ i.at as u64).wrapping_mul(0x100_0000_01b3);
                }
                self.h77.key = Some((code.as_ptr() as usize, code.len(), k));
                k
            }
        };
        let table = CACHE.with(|c| {
            let mut c = c.borrow_mut();
            match &*c {
                Some((k, t)) if *k == key => t.clone(),
                _ => {
                    let t = std::rc::Rc::new(live_in(code, index, self.wave32));
                    *c = Some((key, t.clone()));
                    t
                }
            }
        });
        (key, table)
    }

    pub(super) fn h77_done(&mut self) {
        self.h77.live = None;
        self.h77.h83 = None;
        self.h77.h83_dead = 0;
    }

    pub(super) fn h77_carried(&self, n: usize, a: &S, b: &S) -> bool {
        let Some(live) = self.h77.live else { return false };
        if n >= 106 || live >> n & 1 == 0 {
            return false;
        }
        (desc(a) || desc(b)) && (desc(a) || plain(a)) && (desc(b) || plain(b))
    }
}

pub(super) fn desc(x: &S) -> bool {
    matches!(x, S::Desc { table, i, index, .. } if matches!(**table, S::Table(_)) && *i < 8 && !super::is_run(index))
}

pub(super) fn plain(x: &S) -> bool {
    matches!(x, S::Const(_) | S::Value | S::User(_) | S::Lin { .. } | S::UserOr { .. } | S::Group(_))
}

#[cfg(test)]
mod tests {
    use crate::translate::{translate_exports_wave, Exports, Resource, Stage, Translation};

    fn ps(w: &[u32]) -> Result<Translation, String> {
        let bytes: Vec<u8> = w.iter().flat_map(|w| w.to_le_bytes()).collect();
        let ins = crate::decode::decode(&bytes).unwrap();
        translate_exports_wave(Stage::Pixel, &ins, &[], Some(Exports { vs_out_cntl: 0, z_format: 0, db_shader_control: 0x10, ps_input_ena: Some(0) }), Some(true)).map_err(|e| e.0)
    }

    fn compiles(name: &str, hlsl: &str) {
        let dxc = std::path::Path::new("C:/Program Files (x86)/Windows Kits/10/bin/10.0.26100.0/x64/dxc.exe");
        if !dxc.exists() {
            return;
        }
        let file = std::env::temp_dir().join(format!("bb_h77_{name}.hlsl"));
        std::fs::write(&file, hlsl).unwrap();
        let out = std::process::Command::new(dxc).args(["-nologo", "-T", "ps_6_6", "-E", "main", "-HV", "2021"]).arg(&file).arg("-Fo").arg(file.with_extension("dxil")).output().unwrap();
        assert!(out.status.success(), "{name}: {}
{hlsl}", String::from_utf8_lossy(&out.stderr));
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_file(file.with_extension("dxil"));
    }

    fn words(t: &Translation) -> Vec<(Resource, Vec<u32>)> {
        t.word_reads.iter().map(|(k, r)| (t.resources[*k].clone(), r.bits.to_vec())).collect()
    }

    fn shape(tail: &[u32]) -> Vec<u32> {
        let mut w = vec![
            0xBE890380,
            0xF40C0A04, 0xFA000000,
            0xF40C0C04, 0xFA000020,
            0xBF8CC07F,
            0xBF06800A,
            0xBF850002,
            0xBEBC032A,
            0xBF820001,
            0xBEBC0332,
        ];
        w.extend(tail);
        w.extend([
            0x7E020280, 0x7E040280, 0x7E060280,
            0xF800180F, 0x03020100,
            0xBF810000, 0xBF800000,
        ]);
        w
    }

    #[test]
    fn a_descriptor_dword_joined_and_read_is_each_ways_own() {
        let w = shape(&[0x7E00023C]);
        let t = ps(&w).unwrap();
        let h = t.hlsl(0);
        assert!(h.contains("if (scc == 0u) {\n    s60 = r0.Load(8u);\n    } else {\n    s60 = r1.Load(8u);\n    }\n    v0 = s60;"), "{h}");
        compiles("joined", &t.hlsl(2));
        let wr = words(&t);
        assert_eq!(wr.len(), 2, "{wr:?}");
        for (r, b) in &wr {
            assert!(matches!(r, Resource::TableWords { user: 0, offset: 0 | 32, index: None }), "{r:?}");
            assert_eq!(b[2], u32::MAX, "{r:?} {b:x?}");
        }
        let e = super::without(|| ps(&w)).err().unwrap();
        assert!(e.contains("s60 holds Unknown"), "{e}");
    }

    #[test]
    fn a_joined_descriptor_dword_nothing_reads_changes_nothing() {
        for tail in [vec![0x7E000280u32], vec![0xBEBC0380, 0x7E00023C]] {
            let w = shape(&tail);
            let t = ps(&w).unwrap();
            let t0 = super::without(|| ps(&w)).unwrap();
            assert_eq!(t.hlsl(0), t0.hlsl(0));
            assert!(words(&t).is_empty(), "{:?}", words(&t));
            assert!(!t.resources.iter().any(|r| matches!(r, Resource::TableWords { .. })), "{:?}", t.resources);
        }
    }

    #[test]
    fn a_joined_descriptor_used_as_a_descriptor_is_refused() {
        let w = shape(&[0xF420119E, 0xFA000000, 0xBF8CC07F, 0x7E000246]);
        let e = ps(&w).err().unwrap();
        assert!(!e.is_empty());
        println!("{e}");
    }

    #[test]
    fn the_same_dword_on_both_ways_stays_a_descriptor_dword() {
        let mut w = shape(&[0x7E00023C]);
        let at = w.iter().position(|x| *x == 0xBEBC0332).unwrap();
        w[at] = 0xBEBC032A;
        let t = ps(&w).unwrap();
        let t0 = super::without(|| ps(&w)).unwrap();
        assert_eq!(t.hlsl(0), t0.hlsl(0));
    }
}
