//! `zb-input` implementation module (M1-T8 core input normalization, redundancy,
//! anti-stuck-key watchdog, precision multi-monitor coordinate mapping;
//! M2-T3 hardware cursor shape cache, FPS relative mouse heuristic, 4-slot gamepad &
//! rumble router, Android dual-mode touch arbitrator, and programmable game HUD engine).

pub mod coord_map;
pub mod cursor_cache;
pub mod gamepad;
pub mod migration_freeze;
pub mod redundancy;
pub mod relative_mouse;
pub mod scancode;
pub mod touch_hud;
pub mod watchdog;

pub use coord_map::*;
pub use cursor_cache::*;
pub use gamepad::*;
pub use migration_freeze::*;
pub use redundancy::*;
pub use relative_mouse::*;
pub use scancode::*;
pub use touch_hud::*;
pub use watchdog::*;
