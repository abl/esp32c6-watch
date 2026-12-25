//! Placing a block at the high end of a heap.
//!
//! A first-fit heap fills from the bottom. A long-lived block at the bottom
//! therefore ends up below whatever the UI allocates next, and when it is freed
//! the pool is cut in two: no hole is left that a game's framebuffer fits in. At
//! the top it stays out of the way (measured on the watch, see section 5 of
//! `docs/superpowers/specs/2026-12-24-https-client-design.md`).

use core::ptr::NonNull;

use crate::UNIT;

/// Free memory that can be taken in multiples of [`UNIT`].
pub trait Pool {
    /// `len` bytes from the first hole that is large enough.
    fn take(&mut self, len: usize) -> Option<NonNull<u8>>;

    /// Gives memory back.
    ///
    /// # Safety
    /// The range must have been taken from this pool and not be used again. It
    /// may be **part** of what [`Pool::take`] returned, which not every
    /// allocator supports; a linked list of holes does.
    unsafe fn give(&mut self, ptr: NonNull<u8>, len: usize);
}

/// The largest single allocation of at most `limit` bytes that `pool` can serve.
/// Like [`place_at_top`], it must not be interrupted by other users of the pool.
pub fn largest(pool: &mut impl Pool, limit: usize) -> usize {
    // Whether an allocation fits depends on its size alone, and a smaller one
    // always fits where a larger one does, so the limit can be found by halving.
    let (mut fits, mut too_big) = (0, (limit / UNIT).saturating_add(1));
    while too_big.saturating_sub(fits) > 1 {
        let mid = fits.midpoint(too_big);
        let len = mid.saturating_mul(UNIT);
        match pool.take(len) {
            Some(p) => {
                // SAFETY: just taken, whole and unused.
                unsafe { pool.give(p, len) };
                fits = mid;
            }
            None => too_big = mid,
        }
    }
    fits.saturating_mul(UNIT)
}

/// Takes `len` bytes, a multiple of [`UNIT`], from the high end of the largest
/// hole in `pool`, which is at most `limit` bytes long.
///
/// Must not be interrupted by other users of the pool: for a moment the whole
/// hole is taken.
pub fn place_at_top(pool: &mut impl Pool, len: usize, limit: usize) -> Option<NonNull<u8>> {
    if len == 0 || !len.is_multiple_of(UNIT) {
        return None;
    }
    let hole = largest(pool, limit);
    let below = hole.checked_sub(len)?;
    let start = pool.take(hole)?;
    if below > 0 {
        // SAFETY: the first `below` bytes of what was just taken.
        unsafe { pool.give(start, below) };
    }
    // SAFETY: `below < hole`, so this is still inside the hole.
    Some(unsafe { start.add(below) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::alloc::Layout;
    use linked_list_allocator::Heap;

    const POOL: usize = 64 * 1024;

    /// The allocator the watch uses, over host memory.
    struct Llff {
        heap: Heap,
        base: usize,
        _mem: Vec<u128>,
    }
    impl Llff {
        fn new() -> Self {
            let mut mem = vec![0u128; POOL / 16];
            let base = mem.as_mut_ptr().cast::<u8>();
            Llff {
                heap: unsafe { Heap::new(base, POOL) },
                base: base.addr(),
                _mem: mem,
            }
        }
        fn offset(&self, p: NonNull<u8>) -> usize {
            p.addr().get() - self.base
        }
    }
    impl Pool for Llff {
        fn take(&mut self, len: usize) -> Option<NonNull<u8>> {
            let layout = Layout::from_size_align(len, UNIT).unwrap();
            self.heap.allocate_first_fit(layout).ok()
        }
        unsafe fn give(&mut self, ptr: NonNull<u8>, len: usize) {
            let layout = Layout::from_size_align(len, UNIT).unwrap();
            unsafe { self.heap.deallocate(ptr, layout) }
        }
    }

    #[test]
    fn goes_to_the_very_top_of_an_empty_pool() {
        let mut pool = Llff::new();
        let p = place_at_top(&mut pool, 34_000, POOL).unwrap();
        assert_eq!(pool.offset(p), POOL - 34_000);
        assert_eq!(pool.heap.used(), 34_000);
        // A second one goes right below it, and both leave the pool whole.
        let q = place_at_top(&mut pool, 4096, POOL).unwrap();
        assert_eq!(pool.offset(q), POOL - 34_000 - 4096);
        unsafe {
            pool.give(p, 34_000);
            pool.give(q, 4096);
        }
        assert_eq!(largest(&mut pool, POOL), POOL);
    }

    #[test]
    fn a_small_hole_further_down_does_not_attract_it() {
        let mut pool = Llff::new();
        let low = pool.take(20_000).unwrap();
        let _ui = pool.take(1_600).unwrap();
        unsafe { pool.give(low, 20_000) };
        // 43,936 B are free on top and 20,000 below: a filler of 9,936 B would
        // fit into the lower hole first.
        let p = place_at_top(&mut pool, 34_000, POOL).unwrap();
        assert_eq!(pool.offset(p), POOL - 34_000);
        // What the UI allocates next comes from below the block.
        assert_eq!(pool.take(64).map(|q| pool.offset(q)), Some(0));
    }

    #[test]
    fn refuses_what_does_not_fit_and_leaves_the_pool_alone() {
        let mut pool = Llff::new();
        let _ui = pool.take(40_000).unwrap();
        assert_eq!(place_at_top(&mut pool, 34_000, POOL), None);
        assert_eq!(pool.heap.used(), 40_000);
        assert_eq!(place_at_top(&mut pool, 0, POOL), None);
        assert_eq!(place_at_top(&mut pool, UNIT + 1, POOL), None);
        // Exactly the whole hole.
        assert!(place_at_top(&mut pool, POOL - 40_000, POOL).is_some());
        assert_eq!(pool.heap.free(), 0);
        assert_eq!(place_at_top(&mut pool, UNIT, POOL), None);
    }

    #[test]
    fn largest_is_exact() {
        let mut pool = Llff::new();
        assert_eq!(largest(&mut pool, POOL), POOL);
        assert_eq!(largest(&mut pool, 1000), 1000 / UNIT * UNIT);
        pool.take(POOL - 48).unwrap();
        assert_eq!(largest(&mut pool, POOL), 48);
        pool.take(48).unwrap();
        assert_eq!(largest(&mut pool, POOL), 0);
    }

    /// A connection's life: placed, trimmed, closed, with the UI allocating in
    /// between. Afterwards the pool must be one hole again.
    #[test]
    fn placed_trimmed_and_closed_the_pool_is_whole_again() {
        let mut pool = Llff::new();
        for _ in 0..50 {
            let base = place_at_top(&mut pool, 34_000, POOL).unwrap();
            let mut arena = unsafe { crate::Arena::new(base, 34_000) }.unwrap();
            let kept = arena.alloc(20_000).unwrap();
            let (cut, gone) = arena.trim().unwrap();
            unsafe { pool.give(cut, gone) };
            let ui = pool.take(30_000).unwrap();
            let end = pool.take(8_000).unwrap();
            assert!(pool.offset(ui) < pool.offset(base));
            unsafe {
                arena.free(kept);
                let (base, len) = arena.span();
                pool.give(base, len);
                pool.give(ui, 30_000);
                pool.give(end, 8_000);
            }
            assert_eq!(largest(&mut pool, POOL), POOL);
        }
    }
}
