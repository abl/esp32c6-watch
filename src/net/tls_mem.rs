//! Where mbedTLS gets its memory: one block per connection, at the top of the
//! reclaimed pool, and nothing else (spec 2026-12-24 §5).
//!
//! Left to the global allocator, a handshake's thousands of small allocations
//! would spread through the UI's memory, and whatever the UI allocated meanwhile
//! would sit above them. Measured on the watch: after one such connection no game
//! started again until a reboot, because no 51 KB hole was left for its
//! framebuffer. In a block of its own, TLS can run out of memory but never take
//! the UI's, and closing gives back one piece.
//!
//! Saved sessions outlive a connection, so each host has a second, small block.
//!
//! The bookkeeping is the host-tested `tls-core` crate. This file ties it to
//! esp-alloc and to mbedTLS's C hooks.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::RefCell;
use core::ffi::c_void;
use core::mem::MaybeUninit;
use core::ptr::{null_mut, NonNull};

use embassy_sync::blocking_mutex::{raw::CriticalSectionRawMutex, Mutex};
use esp_alloc::{MemoryCapability, HEAP};
use esp_println::println;
use mbedtls_rs::sys;
use tls_core::{Arena, Pool, UNIT};

/// The reclaimed pool's size. See the note at its registration in `main.rs`.
const POOL_LEN: usize = 64 * 1024;

// Both `Block::open` and `Block::trim` give back part of an allocation.
// esp-alloc's default heap, a linked list of holes, takes any range that is not
// free; TLSF keeps a header per allocation and would be corrupted.
const _: () = assert!(
    match option_env!("ESP_ALLOC_CONFIG_HEAP_ALGORITHM") {
        None => true,
        Some(name) => matches!(name.as_bytes(), b"LLFF"),
    },
    "the `https` feature needs esp-alloc's LLFF heap: unset ESP_ALLOC_CONFIG_HEAP_ALGORITHM",
);

/// Registers the reclaimed RAM as the second heap region, exactly as
/// `heap_allocator!` would, but tagged `External` as well.
///
/// esp-alloc can only be asked for memory by capability, not by region. No other
/// region on this board is `External`, so the tag is a name that [`Reclaimed`]
/// can ask for. Requests without a capability (all of Rust) and with `Internal`
/// (the radio) see the region as before.
///
/// # Safety
/// Call once, after the main region was registered.
pub unsafe fn register_reclaimed_pool() {
    #[esp_hal::ram(reclaimed)]
    static mut POOL: MaybeUninit<[u8; POOL_LEN]> = MaybeUninit::uninit();

    // SAFETY: `POOL` is static and named nowhere else, and this runs only once,
    // so the heap is its only user.
    unsafe {
        HEAP.add_region(esp_alloc::HeapRegion::new(
            (&raw mut POOL).cast(),
            POOL_LEN,
            MemoryCapability::Internal | MemoryCapability::External,
        ));
    }
}

/// The reclaimed pool by itself.
struct Reclaimed;

impl Pool for Reclaimed {
    fn take(&mut self, len: usize) -> Option<NonNull<u8>> {
        let layout = Layout::from_size_align(len, UNIT).ok()?;
        if len == 0 {
            return None;
        }
        // SAFETY: the layout's size is not 0.
        NonNull::new(unsafe { HEAP.alloc_caps(MemoryCapability::External.into(), layout) })
    }

    unsafe fn give(&mut self, ptr: NonNull<u8>, len: usize) {
        if let Ok(layout) = Layout::from_size_align(len, UNIT) {
            // SAFETY: the caller owns this range of the pool. That it may be part
            // of an allocation is fine for the LLFF heap checked for above.
            unsafe { GlobalAlloc::dealloc(&HEAP, ptr.as_ptr(), layout) };
        }
    }
}

/// Free bytes in the pool, and the largest piece. A game needs one of 51 KB.
pub fn pool() -> (usize, usize) {
    // Held against the radio, as in `Block::open`.
    let largest = critical_section::with(|_| tls_core::largest(&mut Reclaimed, POOL_LEN));
    (HEAP.free_caps(MemoryCapability::External.into()), largest)
}

/// What a block is for. There is at most one of each.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Use {
    Connection,
    GatewaySession,
    DeepgramSession,
    WifiListSession,
}

struct State {
    arenas: [Option<Arena>; 4],
    /// Whose block mbedTLS allocates from now.
    current: Use,
}

static STATE: Mutex<CriticalSectionRawMutex, RefCell<State>> = Mutex::new(RefCell::new(State {
    arenas: [const { None }; 4],
    current: Use::Connection,
}));

/// A block of the pool, given back when dropped.
pub struct Block(Use);

impl Block {
    /// Takes `len` bytes, a multiple of 8, from the top of the pool. `None` if
    /// they are not free in one piece, or the last block for this use is still
    /// around.
    pub fn open(what: Use, len: usize) -> Option<Self> {
        // One critical section, because `place_at_top` briefly takes the pool's
        // whole largest hole and the radio allocates from other threads. It is
        // some 30 list operations long.
        STATE.lock(|s| {
            let slot = &mut s.borrow_mut().arenas[what as usize];
            if slot.is_some() {
                return None;
            }
            let base = tls_core::place_at_top(&mut Reclaimed, len, POOL_LEN)?;
            // SAFETY: the block was just taken, and goes back only in `drop`
            // and, for the part cut off, in `trim`.
            *slot = unsafe { Arena::new(base, len) };
            if slot.is_none() {
                // SAFETY: as above, and it was refused, so nothing uses it.
                unsafe { Reclaimed.give(base, len) };
                return None;
            }
            Some(Block(what))
        })
    }

    fn with<R>(&self, f: impl FnOnce(&mut Arena) -> R) -> Option<R> {
        STATE.lock(|s| s.borrow_mut().arenas[self.0 as usize].as_mut().map(f))
    }

    /// Gives the unused end of the block back to the heap.
    pub fn trim(&self) {
        if let Some((cut, len)) = self.with(Arena::trim).flatten() {
            // SAFETY: `trim` cut this range off the block for us to keep.
            unsafe { Reclaimed.give(cut, len) };
        }
    }

    /// How many allocations this block had to refuse.
    pub fn failed(&self) -> u32 {
        self.with(|a| a.failed()).unwrap_or(0)
    }

    /// The least that was ever free in this block.
    pub fn least_free(&self) -> usize {
        self.with(|a| a.least_free()).unwrap_or(0)
    }

    /// Runs `f` with mbedTLS allocating from this block. `f` cannot wait, so no
    /// other task's allocations can end up here.
    pub fn during<R>(&self, f: impl FnOnce() -> R) -> R {
        let switch = |to| STATE.lock(|s| core::mem::replace(&mut s.borrow_mut().current, to));
        let before = switch(self.0);
        let result = f();
        switch(before);
        result
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        let arena = STATE.lock(|s| {
            let slot = &mut s.borrow_mut().arenas[self.0 as usize];
            slot.take_if(|a| a.live() == 0)
        });
        match arena {
            Some(arena) => {
                let (base, len) = arena.span();
                // SAFETY: nothing in the block is in use, and its arena is gone.
                unsafe { Reclaimed.give(base, len) };
            }
            // A bug, but a harmless one this way: the memory stays allocated and
            // the next `open` fails, instead of the UI getting memory that
            // mbedTLS still points to.
            None => println!("[TLS] {:?} block still in use - not freed", self.0),
        }
    }
}

/// A socket buffer, from the ordinary heap and not from the [`Block`]: once the UI had
/// drawn a long answer, the pool had no room for both (2.5 KB short, 2026-12-25). It is one
/// piece and gone with the connection, so it splits nothing.
pub struct Buffer {
    ptr: NonNull<u8>,
    len: usize,
}

impl Buffer {
    /// `len` zeroed bytes. Call it after `Block::open`, so that the block gets its place.
    pub fn new(len: usize) -> Option<Self> {
        let layout = Layout::array::<u8>(len).ok().filter(|_| len > 0)?;
        // SAFETY: the layout's size is not 0.
        let ptr = NonNull::new(unsafe { alloc::alloc::alloc_zeroed(layout) })?;
        Some(Buffer { ptr, len })
    }

    /// The bytes, for a socket that must be `'static`.
    ///
    /// # Safety
    /// Call it once, and drop whatever got the slice before the `Buffer`.
    pub unsafe fn as_static(&mut self) -> &'static mut [u8] {
        // SAFETY: initialised by `new`, and by contract not aliased and
        // not used once `drop` has freed it.
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        if let Ok(layout) = Layout::array::<u8>(self.len) {
            // SAFETY: allocated in `new` with this layout; freed only here.
            unsafe { alloc::alloc::dealloc(self.ptr.as_ptr(), layout) };
        }
    }
}

/// Frees an allocation in whichever block it is in.
///
/// # Safety
/// As for `Arena::free`.
unsafe fn free(ptr: NonNull<u8>) {
    let found = STATE.lock(|s| {
        let mut state = s.borrow_mut();
        let arena = state.arenas.iter_mut().flatten().find(|a| a.contains(ptr));
        // SAFETY: this arena owns the address, and the caller vouches for the rest.
        arena.map(|a| unsafe { a.free(ptr) }).is_some()
    });
    if !found {
        println!("[TLS] freed memory that is in no block - ignored");
    }
}

/// Makes mbedTLS allocate from the current [`Block`], and only from there.
///
/// # Safety
/// Call before anything else in mbedTLS, so that it never frees memory that came
/// from another allocator.
pub unsafe fn install_hooks() {
    // SAFETY: both functions keep the contract of C's `calloc` and `free`.
    unsafe { sys::mbedtls_platform_set_calloc_free(Some(c_calloc), Some(c_free)) };
}

unsafe extern "C" fn c_calloc(count: usize, size: usize) -> *mut c_void {
    // An overflowing product becomes a request that no block can serve, so that
    // it is counted like any other failure.
    let len = count.checked_mul(size).unwrap_or(usize::MAX);
    let ptr = STATE.lock(|s| {
        let state = &mut *s.borrow_mut();
        state.arenas[state.current as usize].as_mut()?.alloc(len)
    });
    let Some(ptr) = ptr else {
        return null_mut();
    };
    // Outside the lock: clearing an 8 KB record buffer takes a while.
    // SAFETY: `alloc` returned `len` bytes that are ours alone.
    unsafe { ptr.write_bytes(0, len) };
    ptr.as_ptr().cast()
}

unsafe extern "C" fn c_free(ptr: *mut c_void) {
    if let Some(ptr) = NonNull::new(ptr.cast()) {
        // SAFETY: mbedTLS frees only what it got from `c_calloc`, and once.
        unsafe { free(ptr) };
    }
}
