//! A fixed block of memory with its own allocator.
//!
//! mbedTLS allocates through C's `calloc`/`free`, so two things differ from a
//! Rust allocator: `free` is not told the size, and every result must suit any
//! C type. Each allocation therefore carries its size in the word before it.

use core::alloc::Layout;
use core::ptr::NonNull;

use linked_list_allocator::Heap;

use crate::place::{Pool, largest};

/// Bytes in front of every allocation: its chunk size.
const HEADER: usize = size_of::<usize>();

/// Chunk granularity, and the alignment of what [`Arena::alloc`] returns: 8 on
/// the watch, which suits every type mbedTLS has. It is also the smallest hole
/// the allocator can track, so no free byte is ever lost between chunks.
pub const UNIT: usize = 2 * HEADER;

/// [`Arena::trim`] leaves a free end smaller than this in the block: such a
/// sliver would only fragment the heap it goes back to.
pub const MIN_TRIM: usize = 512;

/// A block of memory that hands out parts of itself, and nothing else.
///
/// Dropping it does not free the block: the owner does, after [`Arena::span`].
pub struct Arena {
    base: NonNull<u8>,
    len: usize,
    /// Covers the block less half a [`UNIT`] at each end. That puts every chunk
    /// `HEADER` past a multiple of `UNIT`, hence what follows its header on one.
    heap: Heap,
    live: usize,
    failed: u32,
    least_free: usize,
}

// SAFETY: an `Arena` is the only user of its block, so its pointers are as good on
// one thread as on another.
unsafe impl Send for Arena {}

/// Bytes a request of `bytes` takes up, header included.
const fn chunk_len(bytes: usize) -> Option<usize> {
    match bytes.checked_add(HEADER) {
        Some(n) => n.checked_next_multiple_of(UNIT),
        None => None,
    }
}

/// The free list inside the block. Lengths are whole chunks, header included,
/// and what it hands out is aligned to `HEADER` only.
struct Chunks<'a>(&'a mut Heap);

impl Pool for Chunks<'_> {
    fn take(&mut self, len: usize) -> Option<NonNull<u8>> {
        let layout = Layout::from_size_align(len, HEADER).ok()?;
        self.0.allocate_first_fit(layout).ok()
    }

    unsafe fn give(&mut self, chunk: NonNull<u8>, len: usize) {
        // `take` accepted this length, so it cannot be refused now. If it is, a
        // header was overwritten: losing the chunk beats freeing a wrong one.
        if let Ok(layout) = Layout::from_size_align(len, HEADER) {
            // SAFETY: by contract allocated with this layout, and not in use.
            unsafe { self.0.deallocate(chunk, layout) };
        }
    }
}

/// A hole that [`Arena::trim`] has taken out of the way for a moment.
struct Held {
    next: Option<NonNull<Held>>,
    len: usize,
}

impl Arena {
    /// Takes over the block of `len` bytes at `base`. `None` if `base` or `len`
    /// is not a multiple of [`UNIT`], or there is no room for one chunk.
    ///
    /// # Safety
    /// The block must be valid for reads and writes, and used by nothing else,
    /// until the `Arena` is dropped or, for the part it returns, [`Arena::trim`].
    pub unsafe fn new(base: NonNull<u8>, len: usize) -> Option<Self> {
        if !base.addr().get().is_multiple_of(UNIT) || !len.is_multiple_of(UNIT) {
            return None;
        }
        let usable = len.checked_sub(UNIT).filter(|&n| n >= UNIT)?;
        // SAFETY: `HEADER + usable < len`, so the range lies in the block, which
        // the caller has handed over.
        let heap = unsafe { Heap::new(base.as_ptr().add(HEADER), usable) };
        Some(Self {
            base,
            len,
            least_free: heap.free(),
            heap,
            live: 0,
            failed: 0,
        })
    }

    /// `bytes` bytes of uninitialised memory aligned to [`UNIT`], or `None`,
    /// which [`Arena::failed`] counts. Asking for 0 bytes is allowed.
    pub fn alloc(&mut self, bytes: usize) -> Option<NonNull<u8>> {
        let chunk = chunk_len(bytes).and_then(|len| Some((Chunks(&mut self.heap).take(len)?, len)));
        let Some((chunk, len)) = chunk else {
            self.failed = self.failed.saturating_add(1);
            return None;
        };
        self.live = self.live.saturating_add(1);
        self.least_free = self.least_free.min(self.heap.free());
        // SAFETY: the chunk is ours alone, aligned to `HEADER` and at least
        // `UNIT` long, so both the header and the byte after it are inside.
        unsafe {
            chunk.cast::<usize>().write(len);
            Some(chunk.add(HEADER))
        }
    }

    /// Takes back an allocation.
    ///
    /// # Safety
    /// `ptr` must come from [`Arena::alloc`] of this `Arena`, not have been
    /// freed since, and not be used again.
    pub unsafe fn free(&mut self, ptr: NonNull<u8>) {
        // SAFETY: by contract `ptr` follows a header that `alloc` wrote.
        let (chunk, len) = unsafe {
            let chunk = ptr.sub(HEADER);
            (chunk, chunk.cast::<usize>().read())
        };
        // SAFETY: that is the chunk `alloc` took, and the caller is done with it.
        unsafe { Chunks(&mut self.heap).give(chunk, len) };
        self.live = self.live.saturating_sub(1);
    }

    /// Cuts the free end off the block and returns it. From then on it belongs
    /// to the caller, and the `Arena` ends where it begins.
    ///
    /// `None` if less than [`MIN_TRIM`] bytes are free there. Start and length
    /// are multiples of [`UNIT`].
    pub fn trim(&mut self) -> Option<(NonNull<u8>, usize)> {
        // The allocator does not say where its holes are, but the largest can be
        // found and taken whole. Set holes aside until the one at the end shows
        // up, or only slivers are left.
        let end = self.heap.top().addr();
        let mut holes = Chunks(&mut self.heap);
        let mut held: Option<NonNull<Held>> = None;
        let mut tail = None;
        loop {
            let len = largest(&mut holes, self.len);
            if len < MIN_TRIM {
                break;
            }
            let Some(p) = holes.take(len) else { break };
            if p.addr().get().checked_add(len) == Some(end) {
                tail = Some(p);
                break;
            }
            let p = p.cast::<Held>();
            // SAFETY: a chunk of at least `MIN_TRIM` bytes that is ours alone,
            // and aligned to a word like `Held`.
            unsafe { p.write(Held { next: held, len }) };
            held = Some(p);
        }
        while let Some(p) = held {
            // SAFETY: the loop above wrote it, and nothing has touched it since.
            let hole = unsafe { p.read() };
            // SAFETY: taken above, whole.
            unsafe { holes.give(p.cast(), hole.len) };
            held = hole.next;
        }
        // The hole starts `HEADER` past a multiple of `UNIT`; keep those bytes,
        // so that what goes back is aligned. `heap` counts all of it as in use
        // from now on and will never hand it out.
        // SAFETY: the hole is at least `MIN_TRIM` long.
        let cut = unsafe { tail?.add(HEADER) };
        let kept = cut.addr().get().checked_sub(self.base.addr().get())?;
        let gone = self.len.checked_sub(kept)?;
        self.len = kept;
        Some((cut, gone))
    }

    /// Whether `ptr` points into the block.
    pub fn contains(&self, ptr: NonNull<u8>) -> bool {
        ptr.addr()
            .get()
            .checked_sub(self.base.addr().get())
            .is_some_and(|offset| offset < self.len)
    }

    /// Start and length of the block, without what [`Arena::trim`] returned.
    pub fn span(&self) -> (NonNull<u8>, usize) {
        (self.base, self.len)
    }

    /// Allocations not freed yet. The block may only be given up at 0.
    pub fn live(&self) -> usize {
        self.live
    }

    /// Requests refused so far.
    pub fn failed(&self) -> u32 {
        self.failed
    }

    /// The least that was ever free: how close the block came to being too small.
    pub fn least_free(&self) -> usize {
        self.least_free
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// Memory for one arena, aligned to `UNIT`.
    struct Block(Vec<u128>);
    impl Block {
        fn new(len: usize) -> Self {
            Block(vec![0; len.div_ceil(16)])
        }
        fn arena(&mut self, len: usize) -> Arena {
            let base = NonNull::new(self.0.as_mut_ptr().cast::<u8>()).unwrap();
            unsafe { Arena::new(base, len) }.unwrap()
        }
    }

    /// Small, seeded and good enough to pick sizes with (xorshift).
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    #[test]
    fn chunks_have_a_header_and_round_up() {
        assert_eq!(chunk_len(0), Some(UNIT));
        assert_eq!(chunk_len(1), Some(UNIT));
        assert_eq!(chunk_len(HEADER), Some(UNIT));
        assert_eq!(chunk_len(HEADER + 1), Some(2 * UNIT));
        assert_eq!(
            chunk_len(8241),
            Some((8241 + HEADER).next_multiple_of(UNIT))
        );
        assert_eq!(chunk_len(usize::MAX), None);
        assert_eq!(chunk_len(usize::MAX - HEADER), None);
    }

    #[test]
    fn refuses_a_misaligned_or_tiny_block() {
        let mut block = Block::new(1024);
        let base = NonNull::new(block.0.as_mut_ptr().cast::<u8>()).unwrap();
        for (offset, len) in [(HEADER, 512), (0, 512 + HEADER), (0, 0), (0, UNIT)] {
            assert!(unsafe { Arena::new(base.add(offset), len) }.is_none());
        }
        assert!(unsafe { Arena::new(base, 2 * UNIT) }.is_some());
    }

    #[test]
    fn a_full_block_fails_and_counts_but_recovers() {
        let mut block = Block::new(4096);
        let mut a = block.arena(4096);
        let p = a.alloc(3000).unwrap();
        assert_eq!(a.alloc(2000), None);
        assert_eq!(a.alloc(usize::MAX), None);
        assert_eq!((a.failed(), a.live()), (2, 1));
        unsafe { a.free(p) };
        let p = a.alloc(4096 - UNIT - HEADER).unwrap();
        assert_eq!((a.live(), a.least_free()), (1, 0));
        unsafe { a.free(p) };
        assert_eq!(a.live(), 0);
    }

    #[test]
    fn trim_gives_back_the_end_and_never_uses_it_again() {
        let mut block = Block::new(8192);
        let mut a = block.arena(8192);
        let p = a.alloc(1000).unwrap();
        let (cut, gone) = a.trim().unwrap();
        let (base, kept) = a.span();
        assert_eq!(kept + gone, 8192);
        assert_eq!(cut, unsafe { base.add(kept) });
        assert!(kept <= 1000 + 3 * UNIT, "kept {kept}");
        assert!(kept.is_multiple_of(UNIT) && cut.addr().get().is_multiple_of(UNIT));
        assert!(!a.contains(cut));
        // The new owner overwrites it; the arena must not notice.
        unsafe { cut.write_bytes(0xEE, gone) };
        assert_eq!(a.alloc(1000), None);
        unsafe { a.free(p) };
        let p = a.alloc(1000).unwrap();
        assert!(a.contains(p));
        assert_eq!(a.trim(), None);
    }

    #[test]
    fn trim_looks_past_larger_holes_and_keeps_them() {
        let mut block = Block::new(16384);
        let mut a = block.arena(16384);
        // hole, used, equal hole, used, and an end smaller than both holes
        let holes = [
            a.alloc(4000).unwrap(),
            a.alloc(8).unwrap(),
            a.alloc(4000).unwrap(),
        ];
        let _last = a.alloc(6000).unwrap();
        unsafe {
            a.free(holes[0]);
            a.free(holes[2]);
        }
        let (_, gone) = a.trim().unwrap();
        assert!((2000..4000).contains(&gone), "gave back {gone}");
        assert!(a.alloc(4000).is_some());
        assert!(a.alloc(4000).is_some());
        assert_eq!(a.alloc(MIN_TRIM), None);
    }

    #[test]
    fn trim_leaves_a_sliver_and_a_full_block() {
        let mut block = Block::new(4096);
        let mut a = block.arena(4096);
        let p = a.alloc(4096 - MIN_TRIM).unwrap();
        assert_eq!(a.trim(), None);
        assert_eq!(a.span().1, 4096);
        unsafe { a.free(p) };
        a.alloc(4096 - UNIT - HEADER).unwrap();
        assert_eq!(a.trim(), None);
    }

    #[test]
    fn an_empty_arena_can_be_trimmed_to_almost_nothing() {
        let mut block = Block::new(4096);
        let mut a = block.arena(4096);
        let (_, gone) = a.trim().unwrap();
        assert_eq!(gone, 4096 - UNIT);
        assert_eq!(a.alloc(0), None);
    }

    /// Random use, with every byte checked: nothing overlaps, leaves the block
    /// or is misaligned, trimming in between included.
    #[test]
    fn random_use_keeps_every_allocation_intact() {
        const LEN: usize = 34_000;
        for seed in 1..=if cfg!(miri) { 3 } else { 300 } {
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ seed);
            let mut block = Block::new(LEN);
            let mut a = block.arena(LEN);
            let mut live: BTreeMap<usize, (NonNull<u8>, usize, u8)> = BTreeMap::new();
            for step in 0..if cfg!(miri) { 200 } else { 2_000 } {
                if live.is_empty() || rng.below(5) < 3 {
                    let max = if rng.below(10) == 0 { 9_000 } else { 200 };
                    let len = rng.below(max);
                    if let Some(p) = a.alloc(len) {
                        assert!(p.addr().get().is_multiple_of(UNIT));
                        assert!(a.contains(p));
                        assert!(len == 0 || a.contains(unsafe { p.add(len - 1) }));
                        let tag = step as u8;
                        unsafe { p.write_bytes(tag, len) };
                        live.insert(step, (p, len, tag));
                    }
                } else {
                    let key = *live.keys().nth(rng.below(live.len())).unwrap();
                    let (p, len, tag) = live.remove(&key).unwrap();
                    let bytes = unsafe { core::slice::from_raw_parts(p.as_ptr(), len) };
                    assert!(bytes.iter().all(|&b| b == tag), "overwritten, seed {seed}");
                    unsafe { a.free(p) };
                }
                if step % 500 == 499
                    && let Some((cut, gone)) = a.trim()
                {
                    unsafe { cut.write_bytes(0xEE, gone) };
                }
                assert_eq!(a.live(), live.len());
            }
            for (p, len, tag) in live.into_values() {
                let bytes = unsafe { core::slice::from_raw_parts(p.as_ptr(), len) };
                assert!(bytes.iter().all(|&b| b == tag));
                unsafe { a.free(p) };
            }
            assert_eq!(a.live(), 0);
        }
    }
}
