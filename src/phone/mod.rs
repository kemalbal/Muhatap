//! Everything that talks to the phone.
//!
//! The phone side (`phone/CallWatcher.java`, `phone/CallRecorder.java`) is compiled into one dex, embedded in the
//! binary and pushed to `/data/local/tmp/muhatap.dex`. It runs as the adb shell user via `app_process`.

pub mod adb;
pub mod device;
pub mod discovery;
pub mod error;
pub mod number;
pub mod protocol;

pub use adb::Adb;
pub use device::Device;
pub use error::PhoneError;
pub use protocol::PhoneEvent;
