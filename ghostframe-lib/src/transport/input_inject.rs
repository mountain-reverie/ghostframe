// SPDX-License-Identifier: AGPL-3.0-or-later
//! Browser → server input forwarding: the server's side.
//!
//! The wire message ([`InputMsg`] and [`InputEvent`], its sub-kinds, `decode_body`
//! and `encode`) lives in `ghostframe_protocol::feedback_stream`, shared with
//! the client. This module keeps what only a
//! server does with it: the [`InputInjector`] seam, the wheel clamp in
//! [`apply_input`], and the held-key bookkeeping.

pub(crate) use ghostframe_protocol::feedback_stream::InputEvent;

/// Abstract handle the I/O layer uses to inject events into a windowing
/// system. Production impl lives in `ghostframe-server` (X11 via
/// `x11rb`'s `xtest`); test bridges pass `None` and skip injection.
pub trait InputInjector: Send + Sync {
    fn pointer_move(&self, x: i16, y: i16);
    fn pointer_button(&self, x: i16, y: i16, button: u8, down: bool);
    fn wheel(&self, dx: i16, dy: i16);
    fn key(&self, keysym: u32, down: bool);

    /// Whether this backend receives each event's stamp and names the frame
    /// that shows it (spec 8.5). The library then does not guess an echo for
    /// the inputs it delivers.
    fn names_inputs(&self) -> bool {
        false
    }

    /// The stamped forms: the same event with the INPUT message's
    /// `client_time_us`, which an embedder may name back to echo the frame
    /// that shows the event's effect (spec 8.5). A backend with no use for
    /// the stamp keeps these defaults, which drop it.
    fn pointer_move_stamped(&self, x: i16, y: i16, _stamp: u32) {
        self.pointer_move(x, y);
    }
    fn pointer_button_stamped(&self, x: i16, y: i16, button: u8, down: bool, _stamp: u32) {
        self.pointer_button(x, y, button, down);
    }
    fn wheel_stamped(&self, dx: i16, dy: i16, _stamp: u32) {
        self.wheel(dx, dy);
    }
    fn key_stamped(&self, keysym: u32, down: bool, _stamp: u32) {
        self.key(keysym, down);
    }

    /// Release every key and button this injector pressed and has not yet
    /// released, and return once the windowing system has processed that (or
    /// a bounded wait has passed). The daemon calls it when it is asked to
    /// stop (SIGTERM, SIGINT): a process that is killed runs no destructors,
    /// and XTest presses are not undone when the connection closes. May
    /// block; never called from the event loop. A backend with no such state
    /// keeps this default.
    fn release_held(&self) {}
}

/// Largest wheel magnitude, in notches, that one INPUT message may ask a
/// backend for, per axis. A wire value is a client's claim: `i16::MIN` is
/// 32768 clicks, and each click is a request pair on the operator's X server.
/// `pub(crate)` on purpose: a wire-facing limit is not part of the public API.
pub(crate) const MAX_WHEEL_NOTCHES_PER_EVENT: i16 = 16;

/// Routes an `InputEvent` to the matching `InputInjector` trait method.
/// Kept separate from `InputEvent::decode` so the parser and the
/// dispatcher can be tested independently.
///
/// A wheel event is clamped to `MAX_WHEEL_NOTCHES_PER_EVENT` per axis here,
/// at the library boundary, so every backend (the XTest worker, a C-API
/// embedder's callback) is protected without each re-implementing it.
pub(crate) fn apply_input(injector: &dyn InputInjector, msg: &InputEvent, stamp: u32) {
    match *msg {
        InputEvent::PointerMove { x, y } => injector.pointer_move_stamped(x, y, stamp),
        InputEvent::PointerButton { x, y, button, down } => {
            injector.pointer_button_stamped(x, y, button, down, stamp)
        }
        InputEvent::Wheel { dx, dy } => injector.wheel_stamped(
            dx.clamp(-MAX_WHEEL_NOTCHES_PER_EVENT, MAX_WHEEL_NOTCHES_PER_EVENT),
            dy.clamp(-MAX_WHEEL_NOTCHES_PER_EVENT, MAX_WHEEL_NOTCHES_PER_EVENT),
            stamp,
        ),
        InputEvent::KeyDown { keysym } => injector.key_stamped(keysym, true, stamp),
        InputEvent::KeyUp { keysym } => injector.key_stamped(keysym, false, stamp),
    }
}

/// The most keysyms [`HeldInput`] remembers as down. A client can send any
/// number of distinct KeyDowns; past this they are applied but not tracked,
/// which only means a session ending then leaves those keys unreleased.
const MAX_HELD_KEYS: usize = 256;

/// What the live session currently holds down: the keysyms and pointer
/// buttons it pressed and has not released. A session that ends (a closed tab,
/// a lost connection, a takeover) with Ctrl or a mouse button down would
/// otherwise leave it held on the operator's real X session, and XTest presses
/// are not released when the injecting client goes away.
///
/// Lives in the library, not in a backend, so that any `InputInjector` (the
/// XTest worker, a C-API embedder's callback) gets the release.
#[derive(Debug)]
pub(crate) struct HeldInput {
    keys: std::collections::BTreeSet<u32>,
    buttons: [bool; 256],
    /// Where the pointer last was, for the button releases.
    last_xy: (i16, i16),
}

impl Default for HeldInput {
    fn default() -> Self {
        Self {
            keys: std::collections::BTreeSet::new(),
            buttons: [false; 256],
            last_xy: (0, 0),
        }
    }
}

impl HeldInput {
    /// Record what `msg` did to the held state. Call it for each event that
    /// was applied to an injector.
    pub(crate) fn note(&mut self, msg: &InputEvent) {
        match *msg {
            InputEvent::PointerMove { x, y } => self.last_xy = (x, y),
            InputEvent::PointerButton { x, y, button, down } => {
                self.last_xy = (x, y);
                self.buttons[usize::from(button)] = down;
            }
            InputEvent::KeyDown { keysym } => {
                // One entry per physical key: a repeat after Shift was let
                // go arrives as the other-case twin of the first press.
                if let Some(other) = other_case(keysym) {
                    self.keys.remove(&other);
                }
                if self.keys.len() < MAX_HELD_KEYS {
                    self.keys.insert(keysym);
                }
            }
            InputEvent::KeyUp { keysym } => {
                self.keys.remove(&keysym);
                // The browser derives keysyms from the typed character, so
                // Shift+a goes down as `A` and, with Shift let go first, comes
                // up as `a`. They are one key: forget both, or the release
                // would send an up for a key that is not down.
                if let Some(other) = other_case(keysym) {
                    self.keys.remove(&other);
                }
            }
            InputEvent::Wheel { .. } => {}
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.keys.is_empty() && !self.buttons.iter().any(|&b| b)
    }

    /// Release everything held through `injector` and forget it. Keys first:
    /// a modifier released before the button-up avoids turning the end of a
    /// drag into a Ctrl-click. Returns how many keys and buttons were released.
    pub(crate) fn release_all(&mut self, injector: &dyn InputInjector) -> usize {
        let mut released = 0;
        for keysym in std::mem::take(&mut self.keys) {
            injector.key(keysym, false);
            released += 1;
        }
        let (x, y) = self.last_xy;
        for (button, held) in self.buttons.iter_mut().enumerate() {
            if std::mem::take(held) {
                injector.pointer_button(x, y, button as u8, false);
                released += 1;
            }
        }
        released
    }
}

/// The keysym the same physical key of a US keyboard produces with Shift
/// toggled, for the printable ASCII keys (`A` <-> `a`, `!` <-> `1`, `?` <->
/// `/`). Other layouts and non-ASCII letters have no entry: the worst that
/// leaves is a stale entry, which the backend ignores because it never
/// pressed that key.
fn other_case(keysym: u32) -> Option<u32> {
    const SHIFTED: &[u8] = b"~!@#$%^&*()_+{}|:\"<>?";
    const BASE: &[u8] = b"`1234567890-=[]\\;',./";
    match keysym {
        0x41..=0x5a => Some(keysym + 0x20),
        0x61..=0x7a => Some(keysym - 0x20),
        0x20..=0x7e => {
            let b = keysym as u8;
            SHIFTED
                .iter()
                .position(|&c| c == b)
                .map(|i| u32::from(BASE[i]))
                .or_else(|| {
                    BASE.iter()
                        .position(|&c| c == b)
                        .map(|i| u32::from(SHIFTED[i]))
                })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records every trait call as a typed event. Used to verify that
    /// `apply_input` routes each `InputEvent` variant to the right method
    /// with the right arguments.
    struct MockInjector {
        calls: std::sync::Mutex<Vec<MockCall>>,
    }
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum MockCall {
        PointerMove(i16, i16),
        PointerButton(i16, i16, u8, bool),
        Wheel(i16, i16),
        Key(u32, bool),
    }
    impl MockInjector {
        fn new() -> Self {
            Self {
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }
        fn calls(&self) -> Vec<MockCall> {
            self.calls.lock().unwrap().clone()
        }
    }
    impl InputInjector for MockInjector {
        fn pointer_move(&self, x: i16, y: i16) {
            self.calls.lock().unwrap().push(MockCall::PointerMove(x, y));
        }
        fn pointer_button(&self, x: i16, y: i16, button: u8, down: bool) {
            self.calls
                .lock()
                .unwrap()
                .push(MockCall::PointerButton(x, y, button, down));
        }
        fn wheel(&self, dx: i16, dy: i16) {
            self.calls.lock().unwrap().push(MockCall::Wheel(dx, dy));
        }
        fn key(&self, keysym: u32, down: bool) {
            self.calls.lock().unwrap().push(MockCall::Key(keysym, down));
        }
    }

    /// Every event is dispatched through the stamped method with its INPUT
    /// message's stamp; a backend that implements only the unstamped ones
    /// gets the event through the default.
    #[test]
    fn apply_input_passes_the_stamp_to_the_stamped_methods() {
        #[derive(Default)]
        struct Stamped(std::sync::Mutex<Vec<(&'static str, u32)>>);
        impl InputInjector for Stamped {
            fn pointer_move(&self, _: i16, _: i16) {}
            fn pointer_button(&self, _: i16, _: i16, _: u8, _: bool) {}
            fn wheel(&self, _: i16, _: i16) {}
            fn key(&self, _: u32, _: bool) {}
            fn pointer_move_stamped(&self, _: i16, _: i16, s: u32) {
                self.0.lock().unwrap().push(("move", s));
            }
            fn pointer_button_stamped(&self, _: i16, _: i16, _: u8, _: bool, s: u32) {
                self.0.lock().unwrap().push(("button", s));
            }
            fn wheel_stamped(&self, _: i16, _: i16, s: u32) {
                self.0.lock().unwrap().push(("wheel", s));
            }
            fn key_stamped(&self, _: u32, _: bool, s: u32) {
                self.0.lock().unwrap().push(("key", s));
            }
        }
        let st = Stamped::default();
        apply_input(&st, &InputEvent::PointerMove { x: 1, y: 2 }, 11);
        apply_input(
            &st,
            &InputEvent::PointerButton {
                x: 1,
                y: 2,
                button: 1,
                down: true,
            },
            22,
        );
        apply_input(&st, &InputEvent::Wheel { dx: 1, dy: 1 }, 33);
        apply_input(&st, &InputEvent::KeyDown { keysym: 1 }, 44);
        apply_input(&st, &InputEvent::KeyUp { keysym: 1 }, 55);
        assert_eq!(
            *st.0.lock().unwrap(),
            [
                ("move", 11),
                ("button", 22),
                ("wheel", 33),
                ("key", 44),
                ("key", 55)
            ]
        );
        // The default drops the stamp and calls the unstamped method.
        let m = MockInjector::new();
        apply_input(&m, &InputEvent::KeyDown { keysym: 7 }, 99);
        assert_eq!(m.calls(), vec![MockCall::Key(7, true)]);
    }

    #[test]
    fn apply_pointer_move_calls_pointer_move() {
        let m = MockInjector::new();
        apply_input(&m, &InputEvent::PointerMove { x: 17, y: 42 }, 0);
        assert_eq!(m.calls(), vec![MockCall::PointerMove(17, 42)]);
    }

    #[test]
    fn apply_pointer_button_calls_pointer_button() {
        let m = MockInjector::new();
        apply_input(
            &m,
            &InputEvent::PointerButton {
                x: 1,
                y: 2,
                button: 3,
                down: true,
            },
            0,
        );
        assert_eq!(m.calls(), vec![MockCall::PointerButton(1, 2, 3, true)]);
    }

    #[test]
    fn apply_wheel_calls_wheel() {
        let m = MockInjector::new();
        apply_input(&m, &InputEvent::Wheel { dx: 0, dy: -3 }, 0);
        assert_eq!(m.calls(), vec![MockCall::Wheel(0, -3)]);
    }

    #[test]
    fn wheel_is_clamped_to_the_notch_cap() {
        let m = MockInjector::new();
        apply_input(
            &m,
            &InputEvent::Wheel {
                dx: i16::MIN,
                dy: i16::MAX,
            },
            0,
        );
        assert_eq!(
            m.calls(),
            vec![MockCall::Wheel(
                -MAX_WHEEL_NOTCHES_PER_EVENT,
                MAX_WHEEL_NOTCHES_PER_EVENT
            )]
        );

        // The property, over every wire value on both axes: bounded, and the
        // direction survives (a clamp that flipped or zeroed a small scroll
        // would pass the extremes above).
        let mut checked = 0u32;
        for v in i16::MIN..=i16::MAX {
            let m = MockInjector::new();
            apply_input(&m, &InputEvent::Wheel { dx: v, dy: v }, 0);
            let calls = m.calls();
            let [MockCall::Wheel(dx, dy)] = calls.as_slice() else {
                panic!("one wheel call for {v}, got {calls:?}");
            };
            for got in [*dx, *dy] {
                assert!(got.abs() <= MAX_WHEEL_NOTCHES_PER_EVENT, "{v} became {got}");
                assert_eq!(got.signum(), v.signum(), "{v} became {got}");
                if v.unsigned_abs() <= MAX_WHEEL_NOTCHES_PER_EVENT.unsigned_abs() {
                    assert_eq!(got, v, "an in-range scroll passes through unchanged");
                }
            }
            checked += 1;
        }
        assert_eq!(checked, 65536, "every i16 was swept");
    }

    #[test]
    fn apply_key_down_calls_key_with_down_true() {
        let m = MockInjector::new();
        apply_input(&m, &InputEvent::KeyDown { keysym: 0xff0d }, 0);
        assert_eq!(m.calls(), vec![MockCall::Key(0xff0d, true)]);
    }

    #[test]
    fn apply_key_up_calls_key_with_down_false() {
        let m = MockInjector::new();
        apply_input(&m, &InputEvent::KeyUp { keysym: 0xff0d }, 0);
        assert_eq!(m.calls(), vec![MockCall::Key(0xff0d, false)]);
    }

    // ---- HeldInput ----

    /// The physical key a keysym of the test alphabet is on, written out
    /// independently of `other_case`: a US keyboard's `a`/`A` and `1`/`!`.
    fn physical(keysym: u32) -> u32 {
        match keysym {
            0x41..=0x5a => keysym + 0x20,
            0x21 => 0x31,
            other => other,
        }
    }

    /// The physical keys and buttons that are down after replaying `calls`.
    fn net_down(calls: &[MockCall]) -> (std::collections::BTreeSet<u32>, Vec<u8>) {
        let mut keys = std::collections::BTreeSet::new();
        let mut buttons = std::collections::BTreeSet::new();
        for c in calls {
            match *c {
                MockCall::Key(k, true) => {
                    keys.insert(physical(k));
                }
                MockCall::Key(k, false) => {
                    keys.remove(&physical(k));
                }
                MockCall::PointerButton(_, _, b, true) => {
                    buttons.insert(b);
                }
                MockCall::PointerButton(_, _, b, false) => {
                    buttons.remove(&b);
                }
                _ => {}
            }
        }
        (keys, buttons.into_iter().collect())
    }

    /// Over a scripted random sequence, `release_all` leaves nothing down and
    /// sends an up only for what is down.
    #[test]
    fn held_input_release_leaves_nothing_down() {
        // Non-ASCII-letter keys, plus letters and the digit row, each of which
        // can come up under its shifted twin (see `physical`).
        const KEYS: [u32; 10] = [
            0xffe3, 0xffe1, 0xff0d, 0xffbe, 0x20, 0x61, 0x41, 0x31, 0x21, 0x7a,
        ];
        // Fixed-seed LCGs: the sequences are the same on every run. Many
        // short scripts, so that the end states vary (one long one ends with
        // nearly everything down and cannot tell a stale entry from a held
        // key).
        let mut with_something_held = 0;
        for seed in 0..400u64 {
            if held_input_script(seed, &KEYS) {
                with_something_held += 1;
            }
        }
        assert!(
            with_something_held > 200,
            "probe: most scripts end with something held ({with_something_held}/400)"
        );
    }

    /// Run one scripted random sequence; `true` if it ended with something
    /// physically down (and so released something).
    fn held_input_script(seed: u64, keys: &[u32]) -> bool {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ seed.wrapping_mul(0x2545_f491_4f6c_dd1d);
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u32
        };
        let m = MockInjector::new();
        let mut held = HeldInput::default();
        for _ in 0..40 {
            let r = next();
            let msg = match r % 5 {
                0 | 1 => InputEvent::KeyDown {
                    keysym: keys[(r / 5) as usize % keys.len()],
                },
                2 => InputEvent::KeyUp {
                    keysym: keys[(r / 5) as usize % keys.len()],
                },
                _ => InputEvent::PointerButton {
                    x: (next() % 1000) as i16,
                    y: (next() % 1000) as i16,
                    button: 1 + (r / 5 % 3) as u8,
                    down: r / 15 % 2 == 0,
                },
            };
            apply_input(&m, &msg, 0);
            held.note(&msg);
        }

        let before = m.calls();
        let (keys_down, buttons_down) = net_down(&before);
        if keys_down.is_empty() && buttons_down.is_empty() {
            // Nothing is physically down: nothing may be released.
            assert!(held.is_empty(), "seed {seed}: stale entries {held:?}");
            return false;
        }

        let released = held.release_all(&m);

        let after = m.calls();
        let release_calls = &after[before.len()..];
        assert_eq!(released, release_calls.len());
        assert_eq!(released, keys_down.len() + buttons_down.len());
        // Every release is for something that was down, once: no spurious ups.
        let mut seen = std::collections::BTreeSet::new();
        for c in release_calls {
            match *c {
                MockCall::Key(k, false) => {
                    assert!(keys_down.contains(&physical(k)), "spurious up for {k:#x}");
                    assert!(seen.insert(physical(k)), "{k:#x} released twice");
                }
                MockCall::PointerButton(_, _, b, false) => {
                    assert!(buttons_down.contains(&b), "spurious up for button {b}")
                }
                ref other => panic!("release_all sent {other:?}"),
            }
        }
        let (keys_after, buttons_after) = net_down(&after);
        assert!(keys_after.is_empty(), "keys left down: {keys_after:?}");
        assert!(
            buttons_after.is_empty(),
            "buttons left down: {buttons_after:?}"
        );
        assert!(held.is_empty());
        // Nothing left to release a second time.
        assert_eq!(held.release_all(&m), 0);
        assert_eq!(m.calls().len(), after.len());
        true
    }

    #[test]
    fn held_input_releases_keys_before_buttons_at_the_last_pointer_position() {
        let m = MockInjector::new();
        let mut held = HeldInput::default();
        for msg in [
            InputEvent::PointerButton {
                x: 5,
                y: 6,
                button: 1,
                down: true,
            },
            InputEvent::KeyDown { keysym: 0xffe3 },
            InputEvent::PointerMove { x: 70, y: 80 },
        ] {
            held.note(&msg);
        }
        assert_eq!(held.release_all(&m), 2);
        assert_eq!(
            m.calls(),
            vec![
                MockCall::Key(0xffe3, false),
                MockCall::PointerButton(70, 80, 1, false),
            ]
        );
    }

    #[test]
    fn a_shifted_letter_released_in_the_other_case_is_not_left_held() {
        // Shift+a down as `A`, up as `a`: one key.
        let m = MockInjector::new();
        let mut held = HeldInput::default();
        held.note(&InputEvent::KeyDown { keysym: 0x41 });
        held.note(&InputEvent::KeyUp { keysym: 0x61 });
        assert!(held.is_empty());
        assert_eq!(held.release_all(&m), 0);
        assert!(m.calls().is_empty(), "no up for a key that is not down");
        // The same on the digit row: Shift+1 is `!`, released as `1`.
        held.note(&InputEvent::KeyDown { keysym: 0x21 });
        held.note(&InputEvent::KeyUp { keysym: 0x31 });
        assert!(held.is_empty());
        // A symbol with no other case is exact.
        held.note(&InputEvent::KeyDown { keysym: 0x31 });
        held.note(&InputEvent::KeyUp { keysym: 0x32 });
        assert!(!held.is_empty());
    }

    #[test]
    fn held_input_tracking_is_bounded() {
        let mut held = HeldInput::default();
        for k in 0..(MAX_HELD_KEYS as u32 * 4) {
            held.note(&InputEvent::KeyDown { keysym: 0x1000 + k });
        }
        let m = MockInjector::new();
        assert_eq!(held.release_all(&m), MAX_HELD_KEYS);
    }
}
