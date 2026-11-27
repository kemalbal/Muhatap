//! First-run downloads with progress: adb (platform-tools), the whisper.cpp engine and speech models.
//!
//! OWNER: setup agent.

pub mod catalog;
pub mod download;
pub mod install;
#[cfg(test)]
pub(crate) mod testutil;

pub use download::{DownloadState, Progress, Task};
