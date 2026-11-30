
use crate::object::Header;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, OnceLock};

pub type PcUse = (u32, u32, Vec<u32>);

struct List {
    listed: HashMap<u64, Vec<PcUse>>,
    lines: Mutex<HashSet<String>>,
    file: Mutex<Option<std::fs::File>>,
}

fn path() -> Option<std::path::PathBuf> {
    if let Some(p) = std::env::var_os("BLACKBEBE_PREWARM_FILE") {
        return Some(p.into());
    }
    let dir = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Blackbebe");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("used-pipelines.txt"))
}

fn parse(line: &str) -> Option<(u64, Option<PcUse>)> {
    let mut w = line.split_ascii_whitespace();
    let tag = w.next()?;
    let key = w.next().filter(|k| k.len() == 16).and_then(|k| u64::from_str_radix(k, 16).ok())?;
    match tag {
        "u" => w.next().is_none().then_some((key, None)),
        "p" => {
            let topology = w.next()?.parse().ok()?;
            let dsv = w.next()?.parse().ok()?;
            let t = w.next()?;
            let targets = if t == "-" { Vec::new() } else { t.split(',').map(|f| f.parse().ok()).collect::<Option<Vec<u32>>>()? };
            (w.next().is_none() && targets.len() <= 8).then_some((key, Some((topology, dsv, targets))))
        }
        _ => None,
    }
}

fn read(text: &str) -> (HashMap<u64, Vec<PcUse>>, HashSet<String>) {
    let mut listed: HashMap<u64, Vec<PcUse>> = HashMap::new();
    let mut lines = HashSet::new();
    for line in text.lines() {
        let line = line.trim();
        let Some((key, pc)) = parse(line) else { continue };
        let e = listed.entry(key).or_default();
        if let Some(pc) = pc {
            if !e.contains(&pc) {
                e.push(pc);
            }
        }
        lines.insert(line.to_owned());
    }
    (listed, lines)
}

fn list() -> &'static List {
    static L: OnceLock<List> = OnceLock::new();
    L.get_or_init(|| {
        let p = path();
        let text = p.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
        let (listed, lines) = read(&text);
        let file = p.as_ref().and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok());
        let file = file.map(|mut f| {
            if !text.is_empty() && !text.ends_with('\n') {
                let _ = f.write_all(b"\n");
            }
            f
        });
        crate::warn(format_args!(
            "pipelines used in earlier runs: {} listed ({} PC graphics pipelines) in {}; {}",
            listed.len(),
            listed.values().map(Vec::len).sum::<usize>(),
            p.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "no file".into()),
            if on() { "each is built when the title creates its object" } else { "BLACKBEBE_PREWARM=0: none is built ahead" }
        ));
        List { listed, lines: Mutex::new(lines), file: Mutex::new(file) }
    })
}

fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !std::env::var_os("BLACKBEBE_PREWARM").is_some_and(|v| v == "0"))
}

fn record(line: String) {
    let l = list();
    if !l.lines.lock().unwrap().insert(line.clone()) {
        return;
    }
    if let Some(f) = l.file.lock().unwrap().as_mut() {
        let _ = f.write_all(format!("{line}\n").as_bytes());
    }
}

pub unsafe fn used(pso: *const Header) {
    let key = unsafe { crate::pso::state(pso) }.identity();
    record(format!("u {key:016x}"));
}

pub unsafe fn used_pc(pso: *const Header, topology: u32, dsv_format: u32, targets: &[u32]) {
    let key = unsafe { crate::pso::state(pso) }.identity();
    let t = if targets.is_empty() { "-".to_owned() } else { targets.iter().map(|f| f.to_string()).collect::<Vec<_>>().join(",") };
    record(format!("p {key:016x} {topology} {dsv_format} {t}"));
}

struct Job {
    pso: usize,
    compute: bool,
    pcs: Vec<PcUse>,
}

static QUEUE: (Mutex<VecDeque<Job>>, Condvar) = (Mutex::new(VecDeque::new()), Condvar::new());
pub static QUEUED: AtomicU64 = AtomicU64::new(0);
pub static DONE: AtomicU64 = AtomicU64::new(0);
pub static BUILT: AtomicU64 = AtomicU64::new(0);
pub static REFUSED: AtomicU64 = AtomicU64::new(0);
pub static NOT_NEEDED: AtomicU64 = AtomicU64::new(0);
pub static PCS_MADE: AtomicU64 = AtomicU64::new(0);
static DRAINED_MS: AtomicU64 = AtomicU64::new(0);

fn started() -> std::time::Instant {
    static T: OnceLock<std::time::Instant> = OnceLock::new();
    *T.get_or_init(std::time::Instant::now)
}

fn workers() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let n = std::env::var("BLACKBEBE_PREWARM_THREADS").ok().and_then(|v| v.parse::<usize>().ok()).filter(|n| (1..=32).contains(n)).unwrap_or(8);
        for _ in 0..n {
            let spawned = std::thread::Builder::new().name("blackbebe prewarm".into()).spawn(|| {
                crate::dxc::WAIT_FULLY.with(|w| w.set(true));
                loop {
                    let job = {
                        let mut q = QUEUE.1.wait_while(QUEUE.0.lock().unwrap(), |q| q.is_empty()).unwrap();
                        q.pop_front().unwrap()
                    };
                    let (built, pcs) = crate::draw::prewarm_build(job.pso, job.compute, &job.pcs);
                    match built {
                        Some(true) => BUILT.fetch_add(1, Relaxed),
                        Some(false) => REFUSED.fetch_add(1, Relaxed),
                        None => NOT_NEEDED.fetch_add(1, Relaxed),
                    };
                    PCS_MADE.fetch_add(pcs as u64, Relaxed);
                    unsafe { crate::object::unkeep(job.pso as *mut Header) };
                    let done = DONE.fetch_add(1, Relaxed) + 1;
                    if done == QUEUED.load(Relaxed) {
                        let ms = started().elapsed().as_millis() as u64;
                        DRAINED_MS.store(ms, Relaxed);
                        crate::warn(format_args!("pipelines built ahead: all {done} queued so far are done, {:.1} s after the first was queued ({})", ms as f64 / 1000.0, counts()));
                    }
                }
            });
            if let Err(e) = spawned {
                crate::warn(format_args!("no thread for building pipelines ahead: {e}"));
            }
        }
    });
}

fn counts() -> String {
    format!(
        "{} built, {} refused by the translator or compiler, {} already built by a draw; {} PC pipelines made",
        BUILT.load(Relaxed),
        REFUSED.load(Relaxed),
        NOT_NEEDED.load(Relaxed),
        PCS_MADE.load(Relaxed)
    )
}

pub unsafe fn created(pso: *mut Header) {
    let l = list();
    if !on() || l.listed.is_empty() {
        return;
    }
    let s = unsafe { crate::pso::state(pso) };
    let Some(pcs) = l.listed.get(&s.identity()) else { return };
    started();
    unsafe { crate::object::keep(pso) };
    QUEUED.fetch_add(1, Relaxed);
    QUEUE.0.lock().unwrap().push_back(Job { pso: pso as usize, compute: s.compute, pcs: pcs.clone() });
    QUEUE.1.notify_one();
    workers();
}

pub fn status() -> Option<String> {
    let queued = QUEUED.load(Relaxed);
    if queued == 0 {
        return None;
    }
    let done = DONE.load(Relaxed);
    Some(format!(
        "pipelines built ahead (used in earlier runs): {queued} queued, {done} done ({}), {} waiting; the queue last ran empty {:.1} s after its first pipeline",
        counts(),
        queued - done,
        DRAINED_MS.load(Relaxed) as f64 / 1000.0
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_read_back_as_written() {
        let text = "u 00000000000000aa\np 00000000000000bb 4 40 28,10\np 00000000000000bb 4 40 28,10\np 00000000000000bb 1000 0 -\nu 00000000000000bb\n";
        let (listed, lines) = read(text);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[&0xaa], Vec::<PcUse>::new());
        assert_eq!(listed[&0xbb], vec![(4, 40, vec![28, 10]), (1000, 0, vec![])]);
        assert_eq!(lines.len(), 4, "the repeated line is one line");
    }

    #[test]
    fn cut_or_foreign_lines_are_not_lines_of_the_list() {
        for bad in ["", "u", "u 12", "u 00000000000000zz", "p 00000000000000bb 4", "p 00000000000000bb 4 40", "p 00000000000000bb 4 40 28,x", "p 00000000000000bb 4 40 28 9", "x 00000000000000bb", "u 00000000000000bb extra", "p 00000000000000bb 4 40 1,2,3,4,5,6,7,8,9"] {
            assert!(parse(bad).is_none(), "{bad:?}");
        }
        let (listed, lines) = read("u 00000000000000aa\np 00000000000000aa 4 4");
        assert_eq!((listed.len(), lines.len()), (1, 1), "a last line cut short by a closed process is dropped");
    }
}
