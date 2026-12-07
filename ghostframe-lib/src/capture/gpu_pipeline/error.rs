// SPDX-License-Identifier: AGPL-3.0-or-later
//! The GPU pipeline's error type.
//!
//! Every fallible entry point of [`GpuFrameProcessor`](super::GpuFrameProcessor)
//! and of `pipeline_builder` returns [`GpuError`]. It is `Send + Sync`, so the
//! bridge can carry it across the frame worker boundary without turning it
//! into text first, and a caller can match on it: "no GPU" is
//! [`GpuError::NoDevice`], an unchanged tick the processor cannot honour is
//! [`GpuError::UnchangedRefused`], and neither needs a `downcast_ref`.
//!
//! The `Display` text of every variant is fixed, because journal lines and
//! the e2e's asserted substrings match it.

use ash::vk;

/// Why a GPU pipeline call failed.
#[derive(Debug, thiserror::Error)]
pub enum GpuError {
    /// A Vulkan call returned an error code.
    #[error(transparent)]
    Vk(#[from] vk::Result),
    /// The Vulkan loader could not be found or opened.
    #[error(transparent)]
    Loader(#[from] ash::LoadingError),
    /// No usable Vulkan device: none found, only a software one, none that can
    /// import DMA-BUFs, or one that lacks a feature the pipeline needs.
    #[error("{0}")]
    NoDevice(String),
    /// No host-visible memory type fits a buffer; names the buffer.
    #[error("no host-visible memory type for {label}")]
    NoMemoryType { label: String },
    /// The frame has more tiles than the processor was built for.
    #[error("tile_count {count} exceeds max_tiles {max}")]
    TooManyTiles { count: u32, max: u32 },
    /// A buffer or image has no memory type to live in; the text names it.
    #[error("{0}")]
    NoMemory(&'static str),
    /// Reading a SPIR-V module, or an fd the pipeline owns, failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The frame's dimensions, stride or pixel buffer cannot be processed.
    #[error("{0}")]
    Geometry(String),
    /// Importing or mapping a DMA-BUF failed.
    #[error("{0}")]
    Import(String),
    /// An unchanged tick the processor cannot honour; not a GPU fault.
    #[error("{0}")]
    UnchangedRefused(String),
    /// The CDF 5/3 GPU encode failed its start-up self-test, or the GPU wrote a
    /// record that failed its checks.
    #[error("CDF 5/3 GPU encode: {0}")]
    Cdf53Encode(String),
    /// A test forced a failure at a named fail point.
    #[cfg(test)]
    #[error("injected failure at {0}")]
    Injected(&'static str),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bridge moves the error between threads; a `Box<dyn Error>` without
    /// `Send` could not be.
    #[test]
    fn gpu_error_is_send_sync_and_a_std_error() {
        fn check<T: Send + Sync + 'static + std::error::Error>() {}
        check::<GpuError>();
    }

    #[test]
    fn display_keeps_the_text_the_boxed_errors_had() {
        assert_eq!(
            GpuError::TooManyTiles { count: 9, max: 4 }.to_string(),
            "tile_count 9 exceeds max_tiles 4"
        );
        assert_eq!(
            GpuError::NoMemoryType {
                label: "sad".into()
            }
            .to_string(),
            "no host-visible memory type for sad"
        );
        assert_eq!(
            GpuError::from(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY).to_string(),
            vk::Result::ERROR_OUT_OF_DEVICE_MEMORY.to_string()
        );
        assert_eq!(GpuError::NoDevice("x".into()).to_string(), "x");
        assert_eq!(
            GpuError::Cdf53Encode("tile 3 differs".into()).to_string(),
            "CDF 5/3 GPU encode: tile 3 differs"
        );
    }
}
