
use std::sync::OnceLock;

pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("BLACKBEBE_COMPACT").map_or(true, |v| v != "0"))
}

struct Open {
    guard: bool,
    indent: usize,
    clean: bool,
    part: usize,
    declares: bool,
}

fn code(l: &str) -> &str {
    l.find("//").map_or(l, |k| &l[..k]).trim()
}

fn names_ex(t: &str) -> bool {
    let b = t.as_bytes();
    t.match_indices("bb_ex").any(|(k, _)| {
        let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
        (k == 0 || !word(b[k - 1])) && b.get(k + 5).is_none_or(|c| !word(*c))
    })
}

fn plain_assignment(t: &str) -> bool {
    let b = t.as_bytes();
    if !t.ends_with(';') || !b.first().is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_') {
        return false;
    }
    let mut k = 0;
    while k < b.len() && (b[k].is_ascii_alphanumeric() || b[k] == b'_') {
        k += 1;
    }
    let name = &t[..k];
    if matches!(name, "return" | "break" | "continue" | "discard" | "if" | "else" | "for" | "while" | "do" | "switch" | "case" | "default" | "static" | "const") {
        return false;
    }
    loop {
        while b.get(k) == Some(&b' ') {
            k += 1;
        }
        match b.get(k) {
            Some(b'[') => match t[k..].find(']') {
                Some(e) => k += e + 1,
                None => return false,
            },
            Some(b'.') => {
                k += 1;
                while k < b.len() && (b[k].is_ascii_alphanumeric() || b[k] == b'_') {
                    k += 1;
                }
            }
            _ => break,
        }
    }
    let rest = &t[k..];
    let op = ["<<=", ">>=", "+=", "-=", "*=", "/=", "|=", "&=", "^=", "%="].iter().find(|o| rest.starts_with(**o)).map(|o| o.len());
    match op {
        Some(_) => true,
        None => rest.starts_with('=') && !rest.starts_with("=="),
    }
}

pub(super) fn join_guards(body: &str) -> Option<(String, u32)> {
    let mut out: Vec<String> = Vec::new();
    let mut stack: Vec<Open> = Vec::new();
    let mut closed: Option<Open> = None;
    let mut joins = 0u32;
    for line in body.lines() {
        let t = code(line);
        let indent = line.len() - line.trim_start().len();
        let (opens, closes) = (t.matches('{').count(), t.matches('}').count());
        let (starts_close, ends_open) = (t.starts_with('}'), t.ends_with('{'));
        if opens as isize - closes as isize != ends_open as isize - starts_close as isize || opens > 1 + ends_open as usize || closes > 1 + starts_close as usize {
            return None;
        }
        if names_ex(t) && t != "if (bb_ex) {" {
            for o in stack.iter_mut() {
                o.clean = false;
            }
        }
        if starts_close {
            let b = stack.pop()?;
            closed = None;
            out.push(line.to_string());
            if ends_open {
                stack.push(Open { guard: false, indent, clean: false, part: out.len(), declares: false });
            } else if line.trim() == "}" && b.guard && indent == b.indent {
                closed = Some(b);
            }
            continue;
        }
        if t == "if (bb_ex) {" && line.trim() == t {
            if let Some(prev) = closed.take().filter(|p| p.clean && p.indent == indent && out.last().is_some_and(|l| l.trim() == "}")) {
                out.pop();
                if prev.declares {
                    let pad = " ".repeat(indent + 4);
                    out.insert(prev.part, format!("{pad}{{"));
                    out.push(format!("{pad}}}"));
                }
                joins += 1;
            } else {
                out.push(line.to_string());
            }
            stack.push(Open { guard: true, indent, clean: true, part: out.len(), declares: false });
            continue;
        }
        closed = None;
        if let Some(top) = stack.last_mut() {
            if top.guard && !t.is_empty() && !plain_assignment(t) {
                top.declares = true;
            }
        }
        out.push(line.to_string());
        if ends_open {
            stack.push(Open { guard: false, indent, clean: false, part: out.len(), declares: false });
        }
    }
    if !stack.is_empty() || joins == 0 {
        return None;
    }
    let mut s = out.join("\n");
    if body.ends_with('\n') {
        s.push('\n');
    }
    Some((s, joins))
}

pub(super) fn typed_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("BLACKBEBE_COMPACT_TYPED").map_or(true, |v| v != "0"))
}

pub(super) fn typed_table_hlsl() -> String {
    let mut words = Vec::new();
    for f in 0..88u32 {
        let w = match super::vertex_format(f) {
            None => 0,
            Some((comps, bgra)) => {
                let (n, kind) = (comps.len() as u32, comps[0].2);
                let bits = if comps.iter().any(|c| c.1 == 10) { 10 } else { comps[0].1 };
                assert!(comps.iter().all(|c| c.2 == kind) && (bits == 10 || comps.iter().enumerate().all(|(k, c)| c.1 == bits && c.0 == k as u32 * bits)), "format {f}");
                let k = match kind {
                    'f' => 0,
                    'U' => 1,
                    'S' => 2,
                    'h' => 3,
                    'u' => 4,
                    _ => 5,
                };
                let float = matches!(kind, 'f' | 'h' | 'u' | 's') as u32;
                n | bits << 3 | k << 9 | float << 12 | (bgra as u32) << 13
            }
        };
        words.push(format!("{w}u"));
    }
    let mut h = String::from("#ifndef BB_TF_TABLE\n#define BB_TF_TABLE\n");
    h.push_str(&format!("static const uint bb_tf[88] = {{ {} }};\n#endif\n", words.join(", ")));
    h.push_str(
        "uint bb_tc(ByteAddressBuffer b, uint a, uint d, uint c) {
    uint n = d & 7u, B = (d >> 3) & 63u, k = (d >> 9) & 7u;
    uint from = ((d >> 13) & 1u) != 0u && c < 3u ? 2u - c : c;
    if (from >= n) return c == 3u ? (((d >> 12) & 1u) != 0u ? asuint(1.0f) : 1u) : 0u;
    uint w = B == 10u ? (from == 3u ? 2u : 10u) : B;
    uint raw = B == 10u ? bb_bfe(bb_bits(b, a, 32u), from * 10u, w) : bb_bits(b, a + from * (B >> 3), B);
    switch (k) {
    case 2u: return uint(int(raw << (32u - w)) >> (32u - w));
    case 3u: return asuint(f16tof32(raw));
    case 4u: switch (w) { case 8u: return asuint(float(raw) / 255.0f); case 16u: return asuint(float(raw) / 65535.0f); case 10u: return asuint(float(raw) / 1023.0f); default: return asuint(float(raw) / 3.0f); }
    case 5u: { int s = int(raw << (32u - w)) >> (32u - w); return w == 8u ? asuint(max(float(s) / 127.0f, -1.0f)) : asuint(max(float(s) / 32767.0f, -1.0f)); }
    default: return raw;
    }
}
uint4 bb_typed(ByteAddressBuffer b, uint a, uint f) {
    uint d = f < 88u ? bb_tf[f] : 0u;
    if (d == 0u) return uint4(0u, 0u, 0u, 0u);
    return uint4(bb_tc(b, a, d, 0u), bb_tc(b, a, d, 1u), bb_tc(b, a, d, 2u), bb_tc(b, a, d, 3u));
}
",
    );
    h
}

#[cfg(test)]
mod tests {
    use super::join_guards;

    #[test]
    fn typed_table_covers_the_switch_forms_formats() {
        let h = super::typed_table_hlsl();
        let row = h.split("bb_tf[88] = { ").nth(1).unwrap().split(" }").next().unwrap();
        let words: Vec<u32> = row.split(", ").map(|w| w.trim_end_matches('u').parse().unwrap()).collect();
        assert_eq!(words.len(), 88);
        for f in 0..133u32 {
            let known = crate::translate::vertex_format(f).is_some();
            assert!(f < 88 || !known, "format {f} past the table");
            if f < 88 {
                assert_eq!(words[f as usize] != 0, known, "format {f}");
            }
        }
        assert_eq!(words[24], 4 | 10 << 3 | 4 << 9 | 1 << 12);
        assert_eq!(words[87], 4 | 8 << 3 | 4 << 9 | 1 << 12 | 1 << 13);
        assert_eq!(words[43], 1 | 32 << 3 | 2 << 9);
    }

    #[test]
    #[ignore]
    fn h104_files() {
        let (Ok(i), Ok(o)) = (std::env::var("BLACKBEBE_H104_IN"), std::env::var("BLACKBEBE_H104_OUT")) else { return };
        for e in std::fs::read_dir(&i).unwrap().filter_map(|e| e.ok()).filter(|e| e.path().extension().is_some_and(|x| x == "hlsl")) {
            let src = String::from_utf8_lossy(&std::fs::read(e.path()).unwrap()).into_owned();
            let open = src.find(" main(").map(|k| k + src[k..].find('\n').unwrap() + 1).unwrap();
            let close = src.trim_end().rfind('\n').unwrap() + 1;
            let (head, body, tail) = (&src[..open], &src[open..close], &src[close..]);
            let (joined, n) = join_guards(body).unwrap_or((body.to_string(), 0));
            let (old, new) = (crate::translate::typed_switch_hlsl(), crate::translate::typed_hlsl());
            let rw = |s: &str| s.replace("(ByteAddressBuffer b", "(RWByteAddressBuffer b");
            let typed = head.matches(old.as_str()).count() + head.matches(rw(&old).as_str()).count();
            let head = head.replace(old.as_str(), &new).replace(rw(&old).as_str(), &rw(&new));
            std::fs::write(std::path::Path::new(&o).join(e.file_name()), format!("{head}{joined}{tail}")).unwrap();
            println!("{} lines {} -> {} joins {n} typed helpers {typed}", e.file_name().to_string_lossy(), src.lines().count(), format!("{head}{joined}{tail}").lines().count());
        }
    }

    #[test]
    fn back_to_back_guards_join() {
        let b = "    if (bb_ex) {\n        v1 = v0;\n    }\n    if (bb_ex) {\n        v2 = v1;\n    }\n";
        let (j, n) = join_guards(b).unwrap();
        assert_eq!(n, 1);
        assert_eq!(j, "    if (bb_ex) {\n        v1 = v0;\n        v2 = v1;\n    }\n");
    }

    #[test]
    fn a_guard_that_names_the_condition_ends_the_join() {
        let b = "    if (bb_ex) {\n        bb_ex = lm3;\n    }\n    if (bb_ex) {\n        v2 = v1;\n    }\n";
        assert!(join_guards(b).is_none());
        let b = "    if (bb_ex) {\n        v1 = v0;\n    }\n    if (bb_ex) {\n        lm4 = bb_ex && v1 != 0u;\n    }\n    if (bb_ex) {\n        v3 = v2;\n    }\n";
        let (j, n) = join_guards(b).unwrap();
        assert_eq!(n, 1, "{j}");
        assert!(j.ends_with("    }\n    if (bb_ex) {\n        v3 = v2;\n    }\n"), "{j}");
    }

    #[test]
    fn anything_between_keeps_them_apart() {
        let b = "    if (bb_ex) {\n        v1 = v0;\n    }\n    s3 = s2;\n    if (bb_ex) {\n        v2 = v1;\n    }\n";
        assert!(join_guards(b).is_none());
    }

    #[test]
    fn a_guard_with_declarations_keeps_its_scope() {
        let b = "    if (bb_ex) {\n        float4 c8 = r1.Load(int3(0, 0, 0));\n        v1 = asuint(c8.x);\n    }\n    if (bb_ex) {\n        float4 c8 = r1.Load(int3(1, 0, 0));\n        v2 = asuint(c8.y);\n    }\n";
        let (j, _) = join_guards(b).unwrap();
        assert_eq!(j, "    if (bb_ex) {\n        {\n        float4 c8 = r1.Load(int3(0, 0, 0));\n        v1 = asuint(c8.x);\n        }\n        float4 c8 = r1.Load(int3(1, 0, 0));\n        v2 = asuint(c8.y);\n    }\n");
    }

    #[test]
    fn an_if_else_on_the_condition_is_not_a_guard() {
        let b = "    if (bb_ex) {\n        v1 = v0;\n    } else {\n        v1 = v2;\n    }\n    if (bb_ex) {\n        v2 = v1;\n    }\n";
        assert!(join_guards(b).is_none());
    }

    #[test]
    fn nested_guards_join_inside_their_block_only() {
        let b = "    if (scc != 0u) {\n    if (bb_ex) {\n        v1 = v0;\n    }\n    }\n    if (bb_ex) {\n        v2 = v1;\n    }\n    if (bb_ex) {\n        v3 = v1;\n    }\n";
        let (j, n) = join_guards(b).unwrap();
        assert_eq!(n, 1);
        assert_eq!(j, "    if (scc != 0u) {\n    if (bb_ex) {\n        v1 = v0;\n    }\n    }\n    if (bb_ex) {\n        v2 = v1;\n        v3 = v1;\n    }\n");
    }

    #[test]
    fn three_in_a_row_become_one() {
        let b = "    if (bb_ex) {\n        v1 = v0;\n    }\n    if (bb_ex) {\n        v2 = v1;\n    }\n    if (bb_ex) {\n        v3 = v2;\n    }\n";
        let (j, n) = join_guards(b).unwrap();
        assert_eq!(n, 2);
        assert_eq!(j.matches("if (bb_ex)").count(), 1);
    }

    #[test]
    fn unreadable_braces_leave_the_text_alone() {
        let b = "    if (bb_ex) { v1 = v0;\n    }\n    if (bb_ex) {\n        v2 = v1;\n    }\n";
        assert!(join_guards(b).is_none());
    }
}
