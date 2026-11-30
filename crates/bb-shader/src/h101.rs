
use super::Tx;

fn off() -> bool {
    static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    OFF.with(|o| o.get()) || *ENV.get_or_init(|| std::env::var("BLACKBEBE_H101_OFF").as_deref() == Ok("1"))
}

thread_local! {
    static OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(super) fn without<T>(f: impl FnOnce() -> T) -> T {
    let prev = OFF.with(|o| o.replace(true));
    let r = f();
    OFF.with(|o| o.set(prev));
    r
}

impl Tx {
    pub(super) fn h101_on(&self) -> bool {
        !off()
    }

    pub(super) fn h101_pair_slot(&self) -> bool {
        !off() && !self.wave32
    }
}

#[cfg(test)]
mod tests {
    use crate::translate::translate_compute;

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    fn dxc(h: &str, profile: &str, name: &str) {
        let dir = std::env::temp_dir().join(format!("bb_h101_{name}_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("t.hlsl");
        std::fs::write(&f, h).unwrap();
        let out = std::process::Command::new("C:/Program Files (x86)/Windows Kits/10/bin/10.0.26100.0/x64/dxc.exe").args(["-nologo", "-T", profile, "-E", "main", "-HV", "2021"]).arg(&f).arg("-Fo").arg(dir.join("t.dxil")).output().unwrap();
        assert!(out.status.success(), "{}\n{h}", String::from_utf8_lossy(&out.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nsa_addresses_are_the_named_registers() {
        let code = words(&[0xF088050C, 0x0356585B, 0x565C5A5D, 0x00000054, 0xBF810000]);
        let ins = crate::decode::decode(&code).unwrap();
        assert_eq!(ins[0].words.len(), 4);
        let (r, _) = crate::translate::wave::vgpr_fields(&ins[0]);
        let reads = |v: u32| r.iter().any(|(b, n)| v >= *b && v < b + n);
        for v in [91, 93, 90, 92, 86, 84] {
            assert!(reads(v), "v{v} {r:?}");
        }
        assert!(!reads(95) && !reads(94), "{r:?}");
    }

    #[test]
    fn wave64_mask_pair_through_spill_lanes() {
        let pre = [
            0xD4010016, 0x00027C80,
            0xD7610047, 0x00010216,
            0xD7610047, 0x00010417,
        ];
        let run = |tail: &[u32]| {
            let mut w = pre.to_vec();
            w.extend_from_slice(tail);
            w.extend_from_slice(&[0xD5010000, 0x01210280, 0xBF810000]);
            let ins = crate::decode::decode(&words(&w)).unwrap();
            crate::translate::translate_compute_wave(&ins, 138, [64, 1, 1], false, false).map(|t| t.hlsl(0)).map_err(|e| e.0)
        };
        let h = run(&[0xD7600048, 0x00010347, 0xD7600049, 0x00010547]).unwrap_or_else(|e| panic!("{e}"));
        assert!(h.contains("v0 = lm"), "{h}");
        dxc(&h, "cs_6_6", "pair");
        let e = run(&[0xD7600048, 0x00010547, 0xD7600049, 0x00010347]).unwrap_err();
        assert!(e.contains("where a lane mask is read") || e.contains("s72"), "{e}");
        let e = run(&[0xD7600048, 0x00010347]).unwrap_err();
        assert!(e.contains("lane mask"), "{e}");
    }

    #[test]
    fn scc_through_a_spill_lane() {
        let w = [0xBF068505, 0xD761007F, 0x000110FD, 0xD7600008, 0x0001117F, 0x7E000208, 0xBF810000];
        let ins = crate::decode::decode(&words(&w)).unwrap();
        let h = crate::translate::translate_compute_wave(&ins, 138, [64, 1, 1], false, false).map(|t| t.hlsl(0)).unwrap_or_else(|e| panic!("{}", e.0));
        assert!(h.contains("= scc;"), "{h}");
        dxc(&h, "cs_6_6", "scc");
    }

    #[test]
    fn image_data_registers_by_dmask() {
        let ins = crate::decode::decode(&words(&[0xF09C0128, 0x01504444, 0xBF810000])).unwrap();
        let (r, w) = crate::translate::wave::vgpr_fields(&ins[0]);
        let has = |l: &[(u32, u32)], v: u32| l.iter().any(|(b, n)| v >= *b && v < b + n);
        assert!(has(&r, 68) && has(&r, 70) && has(&w, 68), "{r:?} {w:?}");
        for v in 71..=72 {
            assert!(!has(&r, v) && !has(&w, v), "v{v} {r:?} {w:?}");
        }
        let g = (0xF09C0128u32 & !(0x7F << 18)) | (71 << 18);
        let ins = crate::decode::decode(&words(&[g, 0x01504444, 0xBF810000])).unwrap();
        assert_eq!(ins[0].name, "IMAGE_GATHER4_LZ");
        let (_, w) = crate::translate::wave::vgpr_fields(&ins[0]);
        assert!(has(&w, 71) && !has(&w, 72), "{w:?}");
    }

    const RSRC2: u32 = 0x10 << 1 | 1 << 7;

    #[test]
    fn sdwa_mul_f16_clamp_into_high_half() {
        let code = words(&[0x6A4006F9, 0x04043521, 0xBF810000]);
        let ins = crate::decode::decode(&code).unwrap();
        let h = translate_compute(&ins, RSRC2, [64, 1, 1]).unwrap_or_else(|e| panic!("{}", e.0)).hlsl(0);
        assert!(h.contains("sd0 = (sd0 & 0xFFFF0000u) | bb_f16_rne(asfloat(asuint(f16tof32(sa0 & 0xFFFFu) * f16tof32(sb0 & 0xFFFFu))));"), "{h}");
        assert!(h.contains("v32 = (v32 & ~0xffff0000u) | (((bb_f16_rne(saturate(f16tof32(sd0 & 0xFFFFu))) & 0xFFFFu) & 0xffffu) << 16u);"), "{h}");
        dxc(&h, "cs_6_6", "mulclamp");
    }
}
