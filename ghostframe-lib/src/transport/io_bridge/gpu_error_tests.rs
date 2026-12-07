// SPDX-License-Identifier: AGPL-3.0-or-later
//! `GpuError` -> `AnalyseError`: the seam that used to be a `downcast_ref` on a
//! boxed error. An unchanged tick the GPU processor refuses is the producer's
//! claim, not a GPU fault; every other error is a failed stage.
//!

use super::frame_backend::AnalyseError;
use crate::capture::gpu_pipeline::GpuError;
use ash::vk;

/// What the frame worker's `analyse` does with a processor result: `?`.
fn through_the_seam(e: GpuError) -> AnalyseError {
    let run = || -> Result<(), AnalyseError> { Err(e)? };
    run().expect_err("an error went in")
}

#[test]
fn a_refused_unchanged_tick_is_refused_not_failed() {
    assert_eq!(
        through_the_seam(GpuError::UnchangedRefused("no baseline".into())),
        AnalyseError::Refused("no baseline".into())
    );
}

/// The other half of the seam: nothing but `UnchangedRefused` is ever a
/// refusal (a mapping that sends everything to `Refused` fails here), and the
/// failure text is the error's own.
#[test]
fn every_other_gpu_error_is_a_failure_with_its_own_text() {
    let others = [
        GpuError::Vk(vk::Result::ERROR_DEVICE_LOST),
        GpuError::NoDevice("no Vulkan physical devices found".into()),
        GpuError::NoMemoryType {
            label: "sad".into(),
        },
        GpuError::NoMemory("no suitable memory type for owned snapshot image"),
        GpuError::TooManyTiles { count: 9, max: 4 },
        GpuError::Io(std::io::Error::other("short read")),
        GpuError::Geometry("from-pixels frame has a zero dimension: 0x0".into()),
        GpuError::Import("dma-buf import: stride 3 is not a multiple of 4".into()),
        GpuError::Cdf53Encode("failed its start-up self-test".into()),
        GpuError::Injected("setup.sad"),
    ];
    for e in others {
        let text = e.to_string();
        assert_eq!(
            through_the_seam(e),
            AnalyseError::Failed(text.clone()),
            "{text}"
        );
    }
}
