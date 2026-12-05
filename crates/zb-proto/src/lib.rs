#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(feature = "alloc")]
extern crate alloc;

pub mod contract;
pub use contract::*;

pub mod imp;
#[allow(unused_imports)]
pub use imp::*;
