// SPDX-License-Identifier: MIT OR Apache-2.0
//! Browser viewport/display metrics and the window resize listener.

use std::cell::RefCell;
use std::rc::Rc;

use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use crate::app::client::App;
use crate::app::layout::Viewport;

/// Current layout viewport in CSS pixels and device pixel ratio, or `None`
/// when the browser reports a zero/invalid size (minimized or pre-layout).
pub fn read_viewport(window: &web_sys::Window) -> Option<Viewport> {
    let read =
        |v: Result<wasm_bindgen::JsValue, wasm_bindgen::JsValue>| v.ok().and_then(|v| v.as_f64());
    let viewport = Viewport {
        css_width: read(window.inner_width())?,
        css_height: read(window.inner_height())?,
        dpr: window.device_pixel_ratio(),
    };
    viewport.is_valid().then_some(viewport)
}

/// Screen size in CSS pixels; `client_display` falls back to the viewport if
/// this is zero/invalid.
pub fn read_screen_css(window: &web_sys::Window) -> (f64, f64) {
    window.screen().ok().map_or((0.0, 0.0), |screen| {
        let width = screen.width().ok().map_or(0.0, f64::from);
        let height = screen.height().ok().map_or(0.0, f64::from);
        (width, height)
    })
}

/// Call `App::update_viewport` whenever the browser window resizes. The
/// closure lives for the page (`forget`).
pub fn install_resize_listener(window: &web_sys::Window, app: Rc<RefCell<App>>) {
    let listener_window = window.clone();
    let callback = Closure::<dyn FnMut()>::new(move || {
        let Some(viewport) = read_viewport(&listener_window) else {
            return;
        };
        let screen = read_screen_css(&listener_window);
        if let Ok(mut app) = app.try_borrow_mut() {
            app.update_viewport(Some(viewport), screen);
        }
    });
    if let Err(e) =
        window.add_event_listener_with_callback("resize", callback.as_ref().unchecked_ref())
    {
        web_sys::console::warn_2(&"failed to install resize listener".into(), &e);
        return;
    }
    callback.forget();
}
