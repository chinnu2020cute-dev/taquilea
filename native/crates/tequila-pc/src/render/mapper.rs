//! The queue that puts memory behind the card's addresses ([`Mapper`]).
//!
//! `UpdateTileMappings` is work of a queue, done some 0.1 ms after it was asked for. Nobody waits for it here: the processor writes through a
//! heap's own address, and what the card does at the new place stands in lists that are submitted later. So whoever submits lists lets their
//! queue wait on the card for what was mapped until then ([`Mapper::before`]), which as a rule is done long before.
//!
//! To ask the queue takes 20 to 40 microseconds, for one tile or for a hundred, and to be told when it is done as long again. When a street comes into sight
//! a thousand buffers do, all at once. So what is asked for is only written down ([`Mapper::map`]), and goes to the queue in one go: a moment later, by a
//! thread that does nothing else ([`Mapper::work`]), or at the latest when lists are submitted.
//!
//! Where the processor cannot write the card's memory (`cvv.rs`), what it wrote lies in ordinary memory and is copied from there to the card's by the same
//! queue, behind the mappings and in front of the same signal ([`Mapper::copy`]): so it is there for whoever waits for those.
use std::cmp::Reverse;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering::Acquire, Ordering::Relaxed, Ordering::Release};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use crate::d3d::err;

/// Tiles in a row: where they lie in the buffer, which of the heap's they are, and how many.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Row {
    pub(super) to: u32,
    pub(super) from: u32,
    pub(super) tiles: u32,
}

/// So long others may come with the first, before the thread goes to the queue with them.
const GATHER: Duration = Duration::from_micros(200);

/// A row as it was asked for.
struct Asked {
    buffer: ID3D12Resource,
    heap: Option<ID3D12Heap>,
    row: Row,
}

/// Bytes that lie at the same place in two buffers, the processor's and the card's.
pub(super) struct Bytes {
    pub(super) from: ID3D12Resource,
    pub(super) to: ID3D12Resource,
    pub(super) at: u64,
    pub(super) len: u64,
}

/// What the queue's copies are recorded with.
struct Copier {
    list: Option<ID3D12GraphicsCommandList>,
    /// What the card may be at yet, with the fence's value behind it: the memory of the lists, and the buffers.
    under_way: VecDeque<(u64, ID3D12CommandAllocator, Vec<Bytes>)>,
}

/// What the queue has not been told yet.
struct Pending {
    rows: Vec<Asked>,
    copies: Vec<Bytes>,
    /// The fence is given this behind them.
    value: u64,
    /// The thread that goes to the queue sleeps until somebody wakes it.
    asleep: bool,
}

/// See the module.
pub(crate) struct Mapper {
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    pending: Mutex<Pending>,
    /// There is something for the thread.
    some: Condvar,
    /// (One batch after the other, and the fence's values go up.)
    telling: Mutex<Copier>,
    copied: AtomicU64,
    copied_bytes: AtomicU64,
    /// The last value the queue was asked for.
    told: AtomicU64,
    calls: AtomicU64,
    asked: AtomicU64,
    waits: AtomicU64,
}

// SAFETY: D3D12 queues and fences are free-threaded.
unsafe impl Send for Mapper {}
// SAFETY: as above.
unsafe impl Sync for Mapper {}

/// The calls that come to the same as `rows` one after the other, each a buffer (by some number), a heap (0: none) and the row: of each place in a buffer
/// only what it shows in the end, and all of one buffer and one heap in one call. With each call the number of one of its rows.
fn calls(rows: &[(usize, usize, Row)]) -> Vec<(usize, Vec<Row>)> {
    // Tile by tile: the buffer, the place in it, which row it is of (the later first), and which of the heap's it is.
    let tiles_of = |(n, &(buffer, _, r)): (usize, &(usize, usize, Row))| (0..r.tiles).map(move |i| (buffer, r.to + i, Reverse(n), r.from + i));
    let mut tiles: Vec<_> = rows.iter().enumerate().flat_map(tiles_of).collect();
    tiles.sort_unstable();
    tiles.dedup_by_key(|t| (t.0, t.1));
    let heap = |t: &(usize, u32, Reverse<usize>, u32)| rows[t.2.0].1;
    // (Places stay in their order.)
    tiles.sort_by_key(|t| (t.0, heap(t)));
    let of_a_call = tiles.chunk_by(|a, b| a.0 == b.0 && heap(a) == heap(b));
    let whole = |some: &[(usize, u32, Reverse<usize>, u32)]| {
        let nothing = heap(&some[0]) == 0;
        let in_a_row = some.chunk_by(|a, b| a.1 + 1 == b.1 && (nothing || a.3 + 1 == b.3));
        (some[0].2.0, in_a_row.map(|r| Row { to: r[0].1, from: if nothing { 0 } else { r[0].3 }, tiles: r.len() as u32 }).collect())
    };
    of_a_call.map(whole).collect()
}

impl Mapper {
    pub(crate) fn new(device: &ID3D12Device) -> Result<Arc<Mapper>, String> {
        // SAFETY: plain creations.
        let (queue, fence) = unsafe {
            let desc = D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_COPY, ..Default::default() };
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&desc).map_err(err("the mapping queue"))?;
            (queue, device.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(err("the mapping fence"))?)
        };
        let made = Arc::new(Mapper {
            queue,
            fence,
            pending: Mutex::new(Pending { rows: Vec::new(), copies: Vec::new(), value: 1, asleep: false }),
            some: Condvar::new(),
            telling: Mutex::new(Copier { list: None, under_way: VecDeque::new() }),
            copied: AtomicU64::new(0),
            copied_bytes: AtomicU64::new(0),
            told: AtomicU64::new(0),
            calls: AtomicU64::new(0),
            asked: AtomicU64::new(0),
            waits: AtomicU64::new(0),
        });
        #[cfg(test)]
        tests::ALL.lock().unwrap_or_else(|e| e.into_inner()).push((Interface::as_raw(device) as usize, Arc::downgrade(&made)));
        Ok(made)
    }

    fn pending(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Shows tiles of a heap in a reserved buffer, for lists that are submitted from now on. Without a heap nothing is there: it reads as noughts, and what
    /// is written there is lost.
    pub(super) fn map(&self, buffer: &ID3D12Resource, heap: Option<&ID3D12Heap>, rows: &[Row]) {
        if rows.is_empty() {
            return;
        }
        let mut p = self.pending();
        p.rows.extend(rows.iter().map(|&row| Asked { buffer: buffer.clone(), heap: heap.cloned(), row }));
        let asleep = std::mem::take(&mut p.asleep);
        drop(p);
        self.asked.fetch_add(rows.len() as u64, Relaxed);
        if asleep {
            self.some.notify_one();
        }
    }

    /// Copies what the processor wrote to where the card reads it, for lists that are submitted from now on. The bytes are written already; if they are
    /// written again before the card has come to them, that is another copy, behind this one.
    pub(super) fn copy(&self, copies: impl IntoIterator<Item = Bytes>) {
        let mut p = self.pending();
        let before = p.copies.len();
        for c in copies {
            match p.copies.last_mut() {
                // (Nothing between two of them is copied along: the card may have written there.)
                Some(l) if l.to == c.to && l.at + l.len == c.at => l.len += c.len,
                _ => p.copies.push(c),
            }
        }
        let asleep = p.copies.len() != before && std::mem::take(&mut p.asleep);
        drop(p);
        if asleep {
            self.some.notify_one();
        }
    }

    /// Everything mapped so far is so once the fence has come to this value ([`Self::done`]).
    pub(super) fn sent(&self) -> u64 {
        let p = self.pending();
        p.value - u64::from(p.rows.is_empty() && p.copies.is_empty())
    }

    /// Tells the queue of what it does not know yet.
    pub(super) fn tell(&self) -> Result<(), String> {
        let mut copier = self.telling.lock().unwrap_or_else(|e| e.into_inner());
        let (asked, copies, value) = {
            let mut p = self.pending();
            if p.rows.is_empty() && p.copies.is_empty() {
                return Ok(());
            }
            p.value += 1;
            (std::mem::take(&mut p.rows), std::mem::take(&mut p.copies), p.value - 1)
        };
        let heap = |a: &Asked| a.heap.as_ref().map_or(0, |h| h.as_raw() as usize);
        let rows: Vec<_> = asked.iter().map(|a| (a.buffer.as_raw() as usize, heap(a), a.row)).collect();
        for (n, rows) in calls(&rows) {
            self.call(&asked[n].buffer, asked[n].heap.as_ref(), &rows);
        }
        let copied = if copies.is_empty() { Ok(()) } else { self.run(&mut copier, copies, value) };
        // SAFETY: our queue and fence.
        let done = unsafe { self.queue.Signal(&self.fence, value) }.map_err(err("the mapping's signal"));
        self.told.store(value, Release);
        copied.and(done)
    }

    /// Runs copies on the queue; the fence comes to `value` behind them.
    fn run(&self, c: &mut Copier, copies: Vec<Bytes>, value: u64) -> Result<(), String> {
        let done = self.done();
        let mut used = None;
        while c.under_way.front().is_some_and(|(n, ..)| *n <= done) {
            used = c.under_way.pop_front().map(|(_, memory, _)| memory);
        }
        // SAFETY: a list of ours, recorded by whoever holds the lock and with memory the card is through with; places inside both buffers, which are
        // kept until it is through with this one too.
        unsafe {
            let device = || {
                let mut device: Option<ID3D12Device> = None;
                self.queue.GetDevice(&mut device).map_err(err("the queue's device"))?;
                device.ok_or_else(|| String::from("no device"))
            };
            let memory: ID3D12CommandAllocator = match used {
                Some(memory) => memory,
                None => device()?.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY).map_err(err("memory for copies"))?,
            };
            memory.Reset().map_err(err("the copies' memory"))?;
            let list = match &c.list {
                Some(list) => {
                    list.Reset(&memory, None).map_err(err("the copies' list"))?;
                    list.clone()
                }
                None => device()?.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &memory, None).map_err(err("a list of copies"))?,
            };
            c.list = Some(list.clone());
            copies.iter().for_each(|b| list.CopyBufferRegion(&b.to, b.at, &b.from, b.at, b.len));
            let closed = list.Close().map_err(err("the copies"));
            if closed.is_ok() {
                self.queue.ExecuteCommandLists(&[Some(list.cast().map_err(err("the copies' list"))?)]);
            }
            self.copied.fetch_add(copies.len() as u64, Relaxed);
            self.copied_bytes.fetch_add(copies.iter().map(|b| b.len).sum(), Relaxed);
            c.under_way.push_back((value, memory, copies));
            closed
        }
    }

    fn call(&self, buffer: &ID3D12Resource, heap: Option<&ID3D12Heap>, rows: &[Row]) {
        let starts: Vec<_> = rows.iter().map(|r| D3D12_TILED_RESOURCE_COORDINATE { X: r.to, ..Default::default() }).collect();
        let sizes: Vec<_> = rows.iter().map(|r| D3D12_TILE_REGION_SIZE { NumTiles: r.tiles, ..Default::default() }).collect();
        let (from, tiles): (Vec<u32>, Vec<u32>) = rows.iter().map(|r| (r.from, r.tiles)).unzip();
        let (nothing, all) = (D3D12_TILE_RANGE_FLAG_NULL, tiles.iter().sum::<u32>());
        let (ranges, flags, from, tiles) = match heap {
            Some(_) => (rows.len() as u32, None, Some(from.as_ptr()), tiles.as_ptr()),
            None => (1, Some(&raw const nothing), None, &raw const all),
        };
        // SAFETY: tiles inside the caller's buffer and heap; the arrays live for the call and are as long as it is told.
        unsafe {
            self.queue.UpdateTileMappings(
                buffer,
                rows.len() as u32,
                Some(starts.as_ptr()),
                Some(sizes.as_ptr()),
                heap,
                ranges,
                flags,
                from,
                Some(tiles),
                D3D12_TILE_MAPPING_FLAG_NONE,
            );
        }
        self.calls.fetch_add(1, Relaxed);
    }

    /// Goes to the queue with what is asked for, a moment after the first, until the process ends. (Where nobody is in here that happens when lists are
    /// submitted.)
    pub(crate) fn work(&self) {
        loop {
            let mut p = self.pending();
            while p.rows.is_empty() && p.copies.is_empty() {
                p.asleep = true;
                p = self.some.wait(p).unwrap_or_else(|e| e.into_inner());
            }
            p.asleep = false;
            drop(p);
            std::thread::sleep(GATHER);
            if let Err(why) = self.tell() {
                // (The device is gone. Whoever submits lists says so.)
                tracing::warn!(why, "PC renderer: no memory is put behind the card's addresses");
                std::thread::sleep(Duration::from_secs(5));
            }
        }
    }

    /// How far the card is. (One that is gone says it is through with everything.)
    pub(super) fn done(&self) -> u64 {
        // SAFETY: a plain query.
        unsafe { self.fence.GetCompletedValue() }
    }

    /// Waits until everything asked for so far is done: before a buffer or a heap of it goes.
    pub(super) fn settle(&self) {
        let _ = self.tell();
        let n = self.told.load(Acquire);
        if self.done() < n {
            // SAFETY: our fence; without an event the call returns when it has come so far.
            let _ = unsafe { self.fence.SetEventOnCompletion(n, Default::default()) };
        }
    }

    /// Lists sent to `queue` from now on find all memory that was asked for before.
    pub(crate) fn before(&self, queue: &ID3D12CommandQueue) -> Result<(), String> {
        self.tell()?;
        let n = self.told.load(Acquire);
        if self.done() >= n {
            return Ok(());
        }
        self.waits.fetch_add(1, Relaxed);
        // SAFETY: a queue of the same device; the signal for the value is on ours already.
        unsafe { queue.Wait(&self.fence, n) }.map_err(err("a wait for mappings"))
    }

    pub(crate) fn line(&self) -> String {
        let n = |v: &AtomicU64| v.load(Relaxed);
        let copies = match n(&self.copied) {
            0 => String::new(),
            copies => format!("; {copies} copies to the card with {} MiB", n(&self.copied_bytes) >> 20),
        };
        format!("mappings: {} rows in {} calls behind {} signals; a queue waited for them {} times{copies}", n(&self.asked), n(&self.calls), n(&self.told), n(&self.waits))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::Weak;

    use super::super::space::buffer_desc;
    use super::super::testgpu::Gpu;
    use super::*;

    /// Every mapper there is, with its device.
    pub(super) static ALL: Mutex<Vec<(usize, Weak<Mapper>)>> = Mutex::new(Vec::new());

    /// The tests' lists run on queues of their own. Those wait for the mappers of their device, as the renderer's do for theirs.
    pub(in super::super) fn before(device: &ID3D12Device, queue: &ID3D12CommandQueue) {
        let mut all = ALL.lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|(_, m)| m.strong_count() > 0);
        for m in all.iter().filter(|(d, _)| *d == device.as_raw() as usize).filter_map(|(_, m)| m.upgrade()) {
            m.before(queue).expect("a wait");
        }
    }

    #[test]
    fn many_rows_become_few_calls() {
        let row = |to, from, tiles| Row { to, from, tiles };
        // Two buffers, three heaps. Neighbours become one row, however they were asked for.
        let asked = [(1, 7, row(5, 30, 1)), (1, 8, row(9, 0, 1)), (2, 7, row(5, 1, 1)), (1, 7, row(4, 29, 1)), (1, 7, row(6, 31, 2)), (1, 7, row(20, 3, 1))];
        assert_eq!(calls(&asked), [(3, vec![row(4, 29, 4), row(20, 3, 1)]), (1, vec![row(9, 0, 1)]), (2, vec![row(5, 1, 1)])]);
        // The last word on a place counts, also where it is in the middle of a row, and that nothing is there.
        let asked = [(1, 7, row(10, 0, 8)), (1, 0, row(12, 0, 3)), (1, 9, row(13, 5, 1)), (1, 0, row(17, 0, 1)), (1, 0, row(18, 0, 1))];
        let told = [(1, vec![row(12, 0, 1), row(14, 0, 1), row(17, 0, 2)]), (0, vec![row(10, 0, 2), row(15, 5, 2)]), (2, vec![row(13, 5, 1)])];
        assert_eq!(calls(&asked), told);
        assert!(calls(&[]).is_empty());
    }

    #[test]
    fn many_rows_at_once_lie_where_they_should_and_go_again() {
        const TILE: u64 = 65536;
        let Some(gpu) = Gpu::get() else { return };
        let m = Mapper::new(&gpu.device).expect("a mapper");
        // SAFETY: plain creations.
        let (buffer, heap) = unsafe {
            let mut buffer: Option<ID3D12Resource> = None;
            gpu.device.CreateReservedResource(&buffer_desc(64 * TILE, D3D12_RESOURCE_FLAG_NONE), D3D12_RESOURCE_STATE_COMMON, None, &mut buffer).unwrap();
            let desc = D3D12_HEAP_DESC {
                SizeInBytes: 16 * TILE,
                Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
                ..Default::default()
            };
            let mut heap: Option<ID3D12Heap> = None;
            gpu.device.CreateHeap(&desc, &mut heap).unwrap();
            (buffer.unwrap(), heap.unwrap())
        };
        assert_eq!((m.sent(), m.done()), (0, 0), "nothing was mapped so far");
        // Tiles 0..3 at 40, 8 and 9 at 2, and tile 1 a second time at 63.
        let row = |to, from, tiles| Row { to, from, tiles };
        m.map(&buffer, Some(&heap), &[row(40, 0, 3), row(2, 8, 2), row(63, 1, 1)]);
        let n = m.sent();
        assert_eq!((n, m.done(), m.told.load(Relaxed)), (1, 0, 0), "it is only written down");
        for (tile, byte) in [(40u64, 1u8), (41, 2), (42, 3), (2, 4), (3, 5)] {
            gpu.write_buffer(&buffer, tile * TILE + 100, &[byte; 4]);
        }
        assert!(m.done() >= n && m.sent() == n, "lists have run since");
        let seen = |tile: u64| gpu.read_buffer(&buffer, tile * TILE + 100, 4)[0];
        assert_eq!([40, 41, 42, 2, 3, 63, 0].map(seen), [1, 2, 3, 4, 5, 2, 0]);
        m.map(&buffer, None, &[row(41, 0, 2), row(2, 0, 1)]);
        assert!(m.sent() > n);
        assert_eq!([40, 41, 42, 2, 3, 63].map(seen), [1, 0, 0, 0, 5, 2]);
        // In one go what counts is what was asked for last: 41 shows the fourth tile and 40 nothing. And `settle` goes to the queue itself.
        m.map(&buffer, Some(&heap), &[row(41, 1, 1), row(40, 1, 1)]);
        m.map(&buffer, None, &[row(40, 0, 2)]);
        m.map(&buffer, Some(&heap), &[row(41, 9, 1)]);
        let (n, before) = (m.sent(), m.calls.load(Relaxed));
        m.settle();
        assert_eq!((m.done(), m.sent(), m.calls.load(Relaxed) - before), (n, n, 2));
        assert_eq!([40, 41, 3].map(seen), [0, 5, 5]);
        // A thread that does nothing else takes it there soon.
        let worker = m.clone();
        std::thread::spawn(move || worker.work());
        for tile in 0..20 {
            m.map(&buffer, Some(&heap), &[row(10, tile % 4, 1)]);
            let (n, since) = (m.sent(), std::time::Instant::now());
            while m.done() < n {
                assert!(since.elapsed() < Duration::from_secs(5), "nobody went");
                std::thread::yield_now();
            }
        }
        println!("{}", m.line());
        let said = gpu.complaints();
        assert!(said.is_empty(), "{said:?}");
    }
}
