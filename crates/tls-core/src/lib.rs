//! The parts of the on-watch TLS client that need no hardware, so that they can
//! be tested on the host. The firmware side is `src/net/tls_mem.rs`.
//!
//! - [`Arena`]: a fixed block of memory with its own small allocator. mbedTLS
//!   gets one per connection and cannot reach any other memory.
//! - [`place_at_top`]: takes such a block from the high end of a heap's largest
//!   hole, where it does the least harm.

#![cfg_attr(not(test), no_std)]
#![deny(unsafe_op_in_unsafe_fn)]
#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::undocumented_unsafe_blocks,
        clippy::unwrap_used
    )
)]

mod arena;
mod place;

pub use arena::{Arena, MIN_TRIM, UNIT};
pub use place::{Pool, place_at_top};
