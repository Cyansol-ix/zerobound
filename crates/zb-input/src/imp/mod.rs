//! `zb-input` implementation module (M1-T8 core input normalization, redundancy,
//! anti-stuck-key watchdog, and precision multi-monitor coordinate mapping).

pub mod coord_map;
pub mod redundancy;
pub mod scancode;
pub mod watchdog;

pub use coord_map::*;
pub use redundancy::*;
pub use scancode::*;
pub use watchdog::*;
