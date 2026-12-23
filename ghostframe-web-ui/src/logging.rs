// SPDX-License-Identifier: MIT OR Apache-2.0
//! The browser-console debug log toggle, remembered in `localStorage`. Every
//! storage failure means "disabled" and is otherwise ignored.

use std::cell::Cell;
use std::rc::Rc;

use crate::storage;

const KEY: &str = "ghostframe.debugLog";

/// A shared, persisted on/off switch for console debug logging.
#[derive(Clone)]
pub struct Logging {
    enabled: Rc<Cell<bool>>,
}

impl Logging {
    /// Read the remembered state; disabled when storage is missing or fails.
    pub fn load() -> Self {
        Self {
            enabled: Rc::new(Cell::new(storage::load_flag(KEY))),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.get()
    }

    pub fn set(&self, on: bool) {
        self.enabled.set(on);
        storage::save_flag(KEY, on);
    }
}
