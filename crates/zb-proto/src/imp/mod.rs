pub mod fec;
#[cfg(feature = "alloc")]
pub mod slab;
pub mod spsc;
pub mod wire;

pub use fec::{FecError, XorFecGroup};
#[cfg(feature = "alloc")]
pub use slab::ArenaSlabPool;
#[cfg(feature = "alloc")]
pub use spsc::{OwnedSpscConsumer, OwnedSpscProducer};
pub use spsc::{SpscConsumer, SpscProducer, SpscRingBuffer};
pub use wire::*;
