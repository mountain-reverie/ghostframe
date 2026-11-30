// SPDX-License-Identifier: MIT OR Apache-2.0
//! `wgpu::Device::poll` that reports a lost device instead of unwinding.
//!
//! wgpu returns an error from `poll` only for a timeout or a wrong submission
//! index; any other failure, a lost device included, is a panic inside wgpu
//! (`handle_error_fatal`). A session that polls the device (a fill, a readback,
//! a start-up self-test) must not die of that panic: [`poll_catching`] catches
//! it and returns [`GpuError::DeviceLost`], which the caller reports as the end
//! of the session. The panic hook has already printed wgpu's message by then;
//! that is the cost of not being able to ask wgpu whether a poll will fail.
//!
//! Native only in effect: on `wasm32` a panic aborts, so nothing is caught, but
//! a browser never blocks on a poll either.
//!
//! `ghostframe-client-gpu`'s `WgpuContext::poll` is this plus recording the loss
//! in the context's health. Code that has the context uses that; code that is
//! handed only a `wgpu::Device` (this crate, the CDF 5/3 start-up probe) uses
//! this.

use crate::GpuError;

/// What a poll that may have panicked says: a panic is a lost device, an error
/// wgpu returns (a timeout, a wrong submission index) is [`GpuError::Device`].
pub fn poll_outcome(
    polled: Result<Result<wgpu::PollStatus, wgpu::PollError>, Box<dyn std::any::Any + Send>>,
) -> Result<wgpu::PollStatus, GpuError> {
    match polled {
        Ok(Ok(status)) => Ok(status),
        Ok(Err(e)) => Err(GpuError::Device(format!("poll: {e}"))),
        Err(payload) => {
            let why = payload
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "poll panicked".into());
            Err(GpuError::DeviceLost(why))
        }
    }
}

/// [`wgpu::Device::poll`], with a lost device reported as
/// [`GpuError::DeviceLost`] rather than a panic.
pub fn poll_catching(
    device: &wgpu::Device,
    poll_type: wgpu::PollType,
) -> Result<wgpu::PollStatus, GpuError> {
    poll_outcome(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        || device.poll(poll_type),
    )))
}

#[cfg(test)]
mod tests {
    use super::poll_outcome;
    use crate::GpuError;

    #[test]
    fn a_poll_that_panics_is_a_lost_device_and_a_timeout_is_not() {
        // The poll that finishes.
        assert!(poll_outcome(Ok(Ok(wgpu::PollStatus::QueueEmpty))).is_ok());
        // What wgpu really does for a lost device: panic, with its message.
        let panicked = std::panic::catch_unwind(|| -> Result<wgpu::PollStatus, wgpu::PollError> {
            panic!("Error in Device::poll: device is lost")
        });
        match poll_outcome(panicked) {
            Err(GpuError::DeviceLost(why)) => assert!(why.contains("Device::poll"), "{why}"),
            other => panic!("expected DeviceLost, got {other:?}"),
        }
        // The errors wgpu does return are not a loss: the caller reports them
        // and the session goes on.
        for e in [
            wgpu::PollError::Timeout,
            wgpu::PollError::WrongSubmissionIndex(2, 1),
        ] {
            match poll_outcome(Ok(Err(e))) {
                Err(GpuError::Device(why)) => assert!(why.contains("poll"), "{why}"),
                other => panic!("expected Device, got {other:?}"),
            }
        }
    }

    /// The real device, no loss: the wrapper passes a finished poll through.
    #[test]
    fn a_healthy_device_polls_ok() {
        let (device, _queue) = crate::noop_device::device();
        let status = super::poll_catching(&device, wgpu::PollType::Poll).expect("healthy poll");
        let _ = status;
    }
}
