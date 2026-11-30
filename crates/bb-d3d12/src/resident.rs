
#[derive(Clone, Copy, Debug)]
pub struct CopyState {
    pub last_bound: Option<u64>,
    pub current: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    Bind(usize),
    Write(usize),
    New,
}

pub fn pick(copies: &[CopyState], frame: u64, max: usize) -> Option<Pick> {
    if let Some((i, _)) = copies.iter().enumerate().filter(|(_, c)| c.current).max_by_key(|(_, c)| c.last_bound) {
        return Some(Pick::Bind(i));
    }
    let free = |c: &CopyState| c.last_bound.is_none_or(|b| b + max as u64 <= frame);
    if let Some((i, _)) = copies.iter().enumerate().filter(|(_, c)| free(c)).max_by_key(|(_, c)| c.last_bound.map_or(0, |b| b + 1)) {
        return Some(Pick::Write(i));
    }
    (copies.len() < max).then_some(Pick::New)
}

pub const IDLE_FRAMES: u64 = 300;
pub const SAFE_FRAMES: u64 = 8;
pub const SWEEP_EVERY: u64 = 30;

pub fn victims(views: &[(usize, u64, u64)], frame: u64, need: u64) -> Vec<usize> {
    let mut out = Vec::new();
    let mut freed = 0u64;
    let mut rest: Vec<&(usize, u64, u64)> = Vec::new();
    for v in views {
        if v.1 + IDLE_FRAMES <= frame {
            out.push(v.0);
            freed += v.2;
        } else if v.1 + SAFE_FRAMES <= frame {
            rest.push(v);
        }
    }
    rest.sort_by_key(|v| v.1);
    for v in rest {
        if freed >= need {
            break;
        }
        out.push(v.0);
        freed += v.2;
    }
    out
}

pub struct CardFill {
    queue: windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue,
    fence: windows::Win32::Graphics::Direct3D12::ID3D12Fence,
    dev: windows::Win32::Graphics::Direct3D12::ID3D12Device,
    st: std::sync::Mutex<FillState>,
}

struct Batch {
    alloc: windows::Win32::Graphics::Direct3D12::ID3D12CommandAllocator,
    list: windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList,
    keep: Vec<windows::Win32::Graphics::Direct3D12::ID3D12Resource>,
}

struct FillState {
    open: Option<(Batch, u64)>,
    signalled: u64,
    flight: std::collections::VecDeque<(u64, Batch)>,
    spare: Vec<Batch>,
}

unsafe impl Send for CardFill {}
unsafe impl Sync for CardFill {}

pub fn fill_key(value: u64) -> usize {
    ((value as usize) << 4) | 1
}

pub static FILL_BATCHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static FILL_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl CardFill {
    pub fn new(dev: &windows::Win32::Graphics::Direct3D12::ID3D12Device) -> Result<CardFill, String> {
        use windows::Win32::Graphics::Direct3D12::*;
        unsafe {
            let queue: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_COPY, ..Default::default() }).map_err(|e| format!("a copy queue for resident copies: {e}"))?;
            let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(|e| format!("a fence for resident copies: {e}"))?;
            let _ = queue.SetName(&windows::core::HSTRING::from("bb-resident-fill"));
            Ok(CardFill { queue, fence, dev: dev.clone(), st: std::sync::Mutex::new(FillState { open: None, signalled: 0, flight: Default::default(), spare: Vec::new() }) })
        }
    }

    pub fn fence(&self) -> &windows::Win32::Graphics::Direct3D12::ID3D12Fence {
        &self.fence
    }

    pub fn completed(&self) -> u64 {
        unsafe { self.fence.GetCompletedValue() }
    }

    pub fn record<R>(&self, dst: &windows::Win32::Graphics::Direct3D12::ID3D12Resource, f: impl FnOnce(&windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList) -> R) -> Result<(R, u64), String> {
        use windows::Win32::Graphics::Direct3D12::*;
        let mut st = self.st.lock().unwrap();
        if st.open.is_none() {
            let done = self.completed();
            while st.flight.front().is_some_and(|(v, _)| *v <= done) {
                let (_, mut b) = st.flight.pop_front().unwrap();
                b.keep.clear();
                st.spare.push(b);
            }
            let b = match st.spare.pop() {
                Some(b) => unsafe {
                    b.alloc.Reset().map_err(|e| format!("resetting a fill allocator: {e}"))?;
                    b.list.Reset(&b.alloc, None).map_err(|e| format!("resetting a fill list: {e}"))?;
                    b
                },
                None => unsafe {
                    let alloc: ID3D12CommandAllocator = self.dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY).map_err(|e| format!("a fill allocator: {e}"))?;
                    let list: ID3D12GraphicsCommandList = self.dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &alloc, None).map_err(|e| format!("a fill list: {e}"))?;
                    Batch { alloc, list, keep: Vec::new() }
                },
            };
            let v = st.signalled + 1;
            st.open = Some((b, v));
        }
        let (b, v) = st.open.as_mut().unwrap();
        let v = *v;
        let _ring = crate::ring::recording(fill_key(v));
        unsafe {
            b.list.ResourceBarrier(&[crate::present::barrier(dst, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
        }
        let r = f(&b.list);
        unsafe {
            b.list.ResourceBarrier(&[crate::present::barrier(dst, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON)]);
        }
        b.keep.push(dst.clone());
        Ok((r, v))
    }

    pub fn flush(&self, need: u64, ring: &crate::ring::Ring) {
        let mut st = self.st.lock().unwrap();
        let Some((_, v)) = st.open.as_ref() else { return };
        if *v > need {
            return;
        }
        let (b, v) = st.open.take().unwrap();
        unsafe {
            match b.list.Close() {
                Ok(()) => self.queue.ExecuteCommandLists(&[Some(windows::core::Interface::cast(&b.list).unwrap())]),
                Err(e) => crate::warn(format_args!("a resident fill list could not be closed (its copies are not made): {e}")),
            }
            let _ = self.queue.Signal(&self.fence, v);
        }
        st.signalled = v;
        if let Some(t) = ring.submit(&[fill_key(v)]) {
            t.set(&self.fence, v);
        }
        ring.release_list(fill_key(v));
        FILL_BATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        st.flight.push_back((v, b));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn simulate(frames: u64, max: usize, changes: impl Fn(u64) -> bool) -> usize {
        let mut held: Vec<(Option<u64>, u64)> = Vec::new();
        let mut version = 0u64;
        for f in 1..=frames {
            if changes(f) {
                version += 1;
            }
            let states: Vec<CopyState> = held.iter().map(|c| CopyState { last_bound: c.0, current: c.1 == version }).collect();
            let i = match pick(&states, f, max).expect("a copy for every frame") {
                Pick::Bind(i) => {
                    assert_eq!(held[i].1, version);
                    i
                }
                Pick::Write(i) => {
                    assert!(held[i].0.is_none_or(|b| b + max as u64 <= f), "copy {i} written at frame {f}, bound at {:?}", held[i].0);
                    held[i].1 = version;
                    i
                }
                Pick::New => {
                    held.push((None, version));
                    held.len() - 1
                }
            };
            held[i].0 = Some(f);
        }
        held.len()
    }

    #[test]
    fn copies_made_by_how_often_a_view_changes() {
        assert_eq!(simulate(1000, 4, |f| f == 1), 1);
        assert_eq!(simulate(1000, 4, |_| true), 4);
        assert!((2..=4).contains(&simulate(1000, 4, |f| f % 2 == 0)));
        assert!(simulate(1000, 4, |f| f % 10 == 0) <= 2);
        assert!(simulate(1000, 4, |f| f % 100 == 0) <= 2);
        assert_eq!(simulate(1000, 3, |_| true), 3);
    }

    #[test]
    fn never_writes_a_copy_bound_within_the_window() {
        let max = 4usize;
        let mut held: Vec<(Option<u64>, u64)> = Vec::new();
        let mut version = 0;
        let mut f = 0u64;
        for step in 0..5000u64 {
            f += 1 + (step * 7919 % 3);
            if step % 3 != 1 {
                version += 1;
            }
            let states: Vec<CopyState> = held.iter().map(|c| CopyState { last_bound: c.0, current: c.1 == version }).collect();
            let i = match pick(&states, f, max).unwrap() {
                Pick::Bind(i) => i,
                Pick::Write(i) => {
                    assert!(held[i].0.is_none_or(|b| b + max as u64 <= f));
                    held[i].1 = version;
                    i
                }
                Pick::New => {
                    held.push((None, version));
                    held.len() - 1
                }
            };
            held[i].0 = Some(f);
        }
        assert!(held.len() <= max);
    }

    #[test]
    fn victims_idle_first_then_oldest_safe() {
        let views = [(0, 10, 100), (1, 950, 100), (2, 990, 100), (3, 800, 100), (4, 750, 100)];
        assert_eq!(victims(&views, 1000, 0), vec![0]);
        assert_eq!(victims(&views, 1000, 250), vec![0, 4, 3]);
        assert_eq!(victims(&[(7, 997, 50)], 1000, 1 << 40), Vec::<usize>::new());
        assert_eq!(victims(&[(7, 990, 50)], 1000, 1), vec![7]);
    }
}
