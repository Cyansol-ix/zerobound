pub mod fec;
pub mod privacy;
#[cfg(feature = "alloc")]
pub mod slab;
pub mod spsc;
pub mod wire;

pub use fec::{FecError, XorFecGroup};
pub use privacy::{
    DEFAULT_PRIVACY_HEARTBEAT_TIMEOUT_MS, MAX_PRIVACY_SCREENSAVER_IMAGE_BYTES,
    PRIVACY_CTRL_FRAME_BYTES, PRIVACY_FLAG_BLOCK_LOCAL_INPUT, PRIVACY_FLAG_HEARTBEAT_KEEPALIVE,
    PRIVACY_FLAG_HOST_STATUS_REPORT, PRIVACY_FLAG_PREFER_IDD_BLACKOUT, PrivacyCtrlFrame,
    PrivacyMode, PrivacyRestoreCode, PrivacyScreensaverStyle, validate_privacy_image_magic,
};
#[cfg(feature = "alloc")]
pub use slab::ArenaSlabPool;
#[cfg(feature = "alloc")]
pub use spsc::{OwnedSpscConsumer, OwnedSpscProducer};
pub use spsc::{SpscConsumer, SpscProducer, SpscRingBuffer};
pub use wire::*;
