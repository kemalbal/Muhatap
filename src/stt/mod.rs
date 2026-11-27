//! Speech-to-text.
//!
//! The engine is whisper.cpp's `whisper-server`, downloaded at first run (see [`crate::setup`]) and kept running
//! with the model loaded, so a 3–10 s utterance is transcribed in a fraction of a second on a GPU. Keeping the
//! engine out of the binary means Muhatap builds with a plain Rust toolchain and can use NVIDIA (CUDA) builds.

pub mod engine;
pub mod live;
pub mod postcall;
pub mod segmenter;
pub mod server;

pub use engine::{Segment, TranscribeError, TranscribeOptions, Transcriber};

pub const SAMPLE_RATE: u32 = 16_000;

/// Who is speaking. The recorder writes the user's voice (uplink) and the other side (downlink) to separate
/// channels, so speakers are known without diarisation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Speaker {
    Me,
    Them,
}
