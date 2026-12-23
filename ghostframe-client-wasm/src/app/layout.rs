// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pure viewport fitting, mode request and display-fact conversion math.

use ghostframe_client_core::ClientDisplay;

/// The browser viewport in CSS pixels and its device pixel ratio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub css_width: f64,
    pub css_height: f64,
    pub dpr: f64,
}

impl Viewport {
    /// Every value is finite and strictly positive.
    pub fn is_valid(self) -> bool {
        self.css_width.is_finite()
            && self.css_width > 0.0
            && self.css_height.is_finite()
            && self.css_height > 0.0
            && self.dpr.is_finite()
            && self.dpr > 0.0
    }
}

/// Where the remote framebuffer is drawn in the viewport, in CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayoutRect {
    pub left: f64,
    pub top: f64,
    pub width: f64,
    pub height: f64,
}

/// The device-pixel size requested from the server for the current viewport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestedMode {
    pub width: u16,
    pub height: u16,
}

/// Fit a `fb_width` x `fb_height` framebuffer into `viewport` without
/// upscaling, using device pixels for the scale, and centre it in CSS pixels.
pub fn fit_rect(fb_width: u32, fb_height: u32, viewport: Viewport) -> Option<LayoutRect> {
    if fb_width == 0 || fb_height == 0 || !viewport.is_valid() {
        return None;
    }
    let device_w = viewport.css_width * viewport.dpr;
    let device_h = viewport.css_height * viewport.dpr;
    let scale = (device_w / fb_width as f64)
        .min(device_h / fb_height as f64)
        .min(1.0);
    let width = fb_width as f64 * scale / viewport.dpr;
    let height = fb_height as f64 * scale / viewport.dpr;
    let left = ((viewport.css_width - width) / 2.0).max(0.0);
    let top = ((viewport.css_height - height) / 2.0).max(0.0);
    let rect = LayoutRect {
        left,
        top,
        width,
        height,
    };
    // Extremes of finite viewport/DPR (for example a tiny positive DPR with a
    // huge CSS viewport) can overflow an intermediate to infinity. Never hand
    // that to CSS.
    (rect.left.is_finite()
        && rect.top.is_finite()
        && rect.width.is_finite()
        && rect.height.is_finite())
    .then_some(rect)
}

/// The viewport size in device pixels, rounded, clamped to the `u16` range.
pub fn requested_mode(viewport: Viewport) -> Option<RequestedMode> {
    if !viewport.is_valid() {
        return None;
    }
    let width = (viewport.css_width * viewport.dpr).round();
    let height = (viewport.css_height * viewport.dpr).round();
    if !width.is_finite() || !height.is_finite() || width < 1.0 || height < 1.0 {
        return None;
    }
    let width = width.clamp(1.0, f64::from(u16::MAX)) as u16;
    let height = height.clamp(1.0, f64::from(u16::MAX)) as u16;
    Some(RequestedMode { width, height })
}

/// The display facts sent to the server. `screen_css` is the screen's CSS
/// size; it falls back to the viewport when it is missing or not positive.
pub fn client_display(viewport: Viewport, screen_css: (f64, f64)) -> Option<ClientDisplay> {
    if !viewport.is_valid() {
        return None;
    }
    let (screen_w, screen_h) = if screen_css.0.is_finite()
        && screen_css.0 > 0.0
        && screen_css.1.is_finite()
        && screen_css.1 > 0.0
    {
        screen_css
    } else {
        (viewport.css_width, viewport.css_height)
    };
    let max_width = (screen_w * viewport.dpr)
        .round()
        .clamp(1.0, f64::from(u16::MAX)) as u16;
    let max_height = (screen_h * viewport.dpr)
        .round()
        .clamp(1.0, f64::from(u16::MAX)) as u16;
    let scale_milli = (viewport.dpr * 1000.0)
        .round()
        .clamp(1.0, f64::from(u16::MAX)) as u16;
    let mm_width = (screen_w / 96.0 * 25.4)
        .round()
        .clamp(0.0, f64::from(u16::MAX)) as u16;
    let mm_height = (screen_h / 96.0 * 25.4)
        .round()
        .clamp(0.0, f64::from(u16::MAX)) as u16;
    Some(ClientDisplay {
        max_width,
        max_height,
        scale_milli,
        mm_width,
        mm_height,
    })
}

/// What changed since the last valid viewport: the display facts and/or the
/// requested mode, `None` when unchanged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Negotiation {
    pub display_info: Option<ClientDisplay>,
    pub mode: Option<RequestedMode>,
}

/// Remembers the last emitted display and mode so only changes reach the
/// server.
#[derive(Default)]
pub struct NegotiationState {
    last_display: Option<ClientDisplay>,
    last_mode: Option<RequestedMode>,
}

impl NegotiationState {
    pub fn on_viewport(&mut self, viewport: Viewport, screen_css: (f64, f64)) -> Negotiation {
        if !viewport.is_valid() {
            return Negotiation::default();
        }
        let display = client_display(viewport, screen_css);
        let mode = requested_mode(viewport);
        let display_info = if display != self.last_display {
            self.last_display = display;
            display
        } else {
            None
        };
        let requested = if mode != self.last_mode {
            self.last_mode = mode;
            mode
        } else {
            None
        };
        Negotiation {
            display_info,
            mode: requested,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() < 0.01, "got {a}, expected {b}");
    }

    #[test]
    fn exact_size_fills_the_viewport() {
        let r = fit_rect(
            1024,
            768,
            Viewport {
                css_width: 1024.0,
                css_height: 768.0,
                dpr: 1.0,
            },
        )
        .unwrap();
        approx(r.left, 0.0);
        approx(r.top, 0.0);
        approx(r.width, 1024.0);
        approx(r.height, 768.0);
    }

    #[test]
    fn larger_remote_scales_down_and_centres_with_letterbox() {
        let r = fit_rect(
            1024,
            768,
            Viewport {
                css_width: 800.0,
                css_height: 500.0,
                dpr: 1.0,
            },
        )
        .unwrap();
        approx(r.width, 666.6667);
        approx(r.height, 500.0);
        approx(r.left, 66.6667);
        approx(r.top, 0.0);
        assert!(r.left >= 0.0 && r.top >= 0.0);
        assert!(r.left + r.width <= 800.01 && r.top + r.height <= 500.01);
    }

    #[test]
    fn smaller_remote_stays_one_to_one_and_centred() {
        let r = fit_rect(
            640,
            480,
            Viewport {
                css_width: 800.0,
                css_height: 600.0,
                dpr: 1.0,
            },
        )
        .unwrap();
        approx(r.left, 80.0);
        approx(r.top, 60.0);
        approx(r.width, 640.0);
        approx(r.height, 480.0);
    }

    #[test]
    fn hidpi_viewport_uses_device_pixels_for_scale() {
        let exact = fit_rect(
            2560,
            1440,
            Viewport {
                css_width: 1280.0,
                css_height: 720.0,
                dpr: 2.0,
            },
        )
        .unwrap();
        approx(exact.width, 1280.0);
        approx(exact.height, 720.0);
        let capped = fit_rect(
            1280,
            720,
            Viewport {
                css_width: 1280.0,
                css_height: 720.0,
                dpr: 2.0,
            },
        )
        .unwrap();
        approx(capped.width, 640.0);
        approx(capped.height, 360.0);
        approx(capped.left, 320.0);
        approx(capped.top, 180.0);
    }

    #[test]
    fn invalid_or_zero_inputs_have_no_layout() {
        assert!(
            fit_rect(
                0,
                480,
                Viewport {
                    css_width: 800.0,
                    css_height: 600.0,
                    dpr: 1.0
                }
            )
            .is_none()
        );
        assert!(
            fit_rect(
                640,
                480,
                Viewport {
                    css_width: 0.0,
                    css_height: 600.0,
                    dpr: 1.0
                }
            )
            .is_none()
        );
        assert!(
            fit_rect(
                640,
                480,
                Viewport {
                    css_width: 800.0,
                    css_height: 600.0,
                    dpr: f64::NAN
                }
            )
            .is_none()
        );
        assert!(
            !Viewport {
                css_width: 800.0,
                css_height: 600.0,
                dpr: 0.0
            }
            .is_valid()
        );
    }

    #[test]
    fn overflow_from_an_adversarial_tiny_positive_dpr_has_no_layout() {
        // All inputs are finite and positive, but the fitted width overflows
        // to infinity: 1920 * (f64::MAX * min_subnormal / 1920) / min_subnormal.
        let viewport = Viewport {
            css_width: f64::MAX,
            css_height: f64::MAX,
            dpr: f64::from_bits(1),
        };
        assert!(viewport.is_valid());
        assert!(fit_rect(1920, 1080, viewport).is_none());
    }

    #[test]
    fn requested_mode_is_the_viewport_in_device_pixels() {
        assert_eq!(
            requested_mode(Viewport {
                css_width: 1280.0,
                css_height: 720.0,
                dpr: 2.0
            }),
            Some(RequestedMode {
                width: 2560,
                height: 1440
            })
        );
        assert_eq!(
            requested_mode(Viewport {
                css_width: 801.2,
                css_height: 497.7,
                dpr: 1.5
            }),
            Some(RequestedMode {
                width: 1202,
                height: 747
            })
        );
        assert_eq!(
            requested_mode(Viewport {
                css_width: 1e9,
                css_height: 1e9,
                dpr: 1.0
            }),
            Some(RequestedMode {
                width: u16::MAX,
                height: u16::MAX
            })
        );
        assert_eq!(
            requested_mode(Viewport {
                css_width: 0.0,
                css_height: 1.0,
                dpr: 1.0
            }),
            None
        );
    }

    #[test]
    fn client_display_uses_screen_and_dpr_with_fallbacks() {
        let d = client_display(
            Viewport {
                css_width: 1280.0,
                css_height: 720.0,
                dpr: 2.0,
            },
            (1920.0, 1080.0),
        )
        .unwrap();
        assert_eq!(
            (d.max_width, d.max_height, d.scale_milli),
            (3840, 2160, 2000)
        );
        assert_eq!((d.mm_width, d.mm_height), (508, 286));

        let fallback = client_display(
            Viewport {
                css_width: 1280.0,
                css_height: 720.0,
                dpr: 1.0,
            },
            (0.0, 0.0),
        )
        .unwrap();
        assert_eq!((fallback.max_width, fallback.max_height), (1280, 720));
        assert_eq!(fallback.scale_milli, 1000);
        assert!(
            client_display(
                Viewport {
                    css_width: 0.0,
                    css_height: 1.0,
                    dpr: 1.0
                },
                (1920.0, 1080.0)
            )
            .is_none()
        );
    }

    #[test]
    fn negotiation_emits_only_changes() {
        let mut state = NegotiationState::default();
        let vp = Viewport {
            css_width: 800.0,
            css_height: 600.0,
            dpr: 1.0,
        };
        let first = state.on_viewport(vp, (1920.0, 1080.0));
        assert!(first.display_info.is_some());
        assert_eq!(
            first.mode,
            Some(RequestedMode {
                width: 800,
                height: 600
            })
        );

        let same = state.on_viewport(vp, (1920.0, 1080.0));
        assert_eq!(same, Negotiation::default());

        let resized = state.on_viewport(
            Viewport {
                css_width: 640.0,
                css_height: 480.0,
                dpr: 1.0,
            },
            (1920.0, 1080.0),
        );
        assert!(resized.display_info.is_none());
        assert_eq!(
            resized.mode,
            Some(RequestedMode {
                width: 640,
                height: 480
            })
        );

        let invalid = state.on_viewport(
            Viewport {
                css_width: 0.0,
                css_height: 0.0,
                dpr: 1.0,
            },
            (1920.0, 1080.0),
        );
        assert_eq!(invalid, Negotiation::default());
        let back = state.on_viewport(vp, (1920.0, 1080.0));
        assert!(back.display_info.is_none());
        assert_eq!(
            back.mode,
            Some(RequestedMode {
                width: 800,
                height: 600
            })
        );
    }
}
