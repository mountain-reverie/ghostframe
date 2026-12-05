// SPDX-License-Identifier: MIT OR Apache-2.0
//! The `--input-script` file of `connect --headless`: timed input and
//! display-mode events, one per line, parsed and validated up front.
//!
//! ```text
//! <ms> mode <width> <height>
//! <ms> move <x> <y>
//! <ms> button <x> <y> <button> down|up
//! <ms> wheel <dx> <dy>
//! <ms> key <keysym> down|up        # keysym decimal or 0x hex
//! ```
//!
//! `#` starts a comment; blank lines are ignored. Times are non-decreasing.

use std::time::Duration;

/// One scripted event. The argument types are those of the client's
/// `request_display_mode` and `push_*` calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptEvent {
    Mode {
        width: u16,
        height: u16,
    },
    Move {
        x: i16,
        y: i16,
    },
    Button {
        x: i16,
        y: i16,
        button: u8,
        down: bool,
    },
    Wheel {
        dx: i16,
        dy: i16,
    },
    Key {
        keysym: u32,
        down: bool,
    },
}

/// A bad script line, with its 1-based number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptError {
    pub line: usize,
    pub message: String,
}

impl std::fmt::Display for ScriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ScriptError {}

/// Parse a whole script into `(time after the first frame, event)` pairs.
/// Any bad line is an error; nothing is skipped.
pub fn parse(text: &str) -> Result<Vec<(Duration, ScriptEvent)>, ScriptError> {
    let mut events: Vec<(Duration, ScriptEvent)> = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = index + 1;
        let content = raw.split('#').next().unwrap_or("").trim();
        if content.is_empty() {
            continue;
        }
        let (at, event) = parse_line(content).map_err(|message| ScriptError { line, message })?;
        if let Some((previous, _)) = events.last()
            && at < *previous
        {
            return Err(ScriptError {
                line,
                message: format!(
                    "time {} ms is before the previous event's {} ms",
                    at.as_millis(),
                    previous.as_millis()
                ),
            });
        }
        events.push((at, event));
    }
    Ok(events)
}

fn parse_line(content: &str) -> Result<(Duration, ScriptEvent), String> {
    let mut words = content.split_whitespace();
    let ms = words.next().ok_or("empty line")?;
    let at = Duration::from_millis(number::<u64>("time", ms)?);
    let verb = words.next().ok_or("missing the event name")?;
    let args: Vec<&str> = words.collect();
    let want = |n: usize| -> Result<(), String> {
        if args.len() < n {
            Err(format!("`{verb}` needs {n} values, got {}", args.len()))
        } else if args.len() > n {
            Err(format!("`{verb}` takes {n} values, got {}", args.len()))
        } else {
            Ok(())
        }
    };
    let event = match verb {
        "mode" => {
            want(2)?;
            ScriptEvent::Mode {
                width: number("width", args[0])?,
                height: number("height", args[1])?,
            }
        }
        "move" => {
            want(2)?;
            ScriptEvent::Move {
                x: number("x", args[0])?,
                y: number("y", args[1])?,
            }
        }
        "button" => {
            want(4)?;
            ScriptEvent::Button {
                x: number("x", args[0])?,
                y: number("y", args[1])?,
                button: number("button", args[2])?,
                down: down_or_up(args[3])?,
            }
        }
        "wheel" => {
            want(2)?;
            ScriptEvent::Wheel {
                dx: number("dx", args[0])?,
                dy: number("dy", args[1])?,
            }
        }
        "key" => {
            want(2)?;
            ScriptEvent::Key {
                keysym: keysym(args[0])?,
                down: down_or_up(args[1])?,
            }
        }
        other => return Err(format!("unknown event `{other}`")),
    };
    Ok((at, event))
}

/// A decimal integer that fits `T`.
fn number<T: std::str::FromStr>(what: &str, word: &str) -> Result<T, String> {
    word.parse()
        .map_err(|_| format!("{what} `{word}` is not a number in range"))
}

/// A keysym in decimal or `0x` hex.
fn keysym(word: &str) -> Result<u32, String> {
    match word.strip_prefix("0x").or_else(|| word.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => word.parse(),
    }
    .map_err(|_| format!("keysym `{word}` is not a decimal or 0x hex number in range"))
}

fn down_or_up(word: &str) -> Result<bool, String> {
    match word {
        "down" => Ok(true),
        "up" => Ok(false),
        other => Err(format!("expected `down` or `up`, got `{other}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn err(text: &str) -> ScriptError {
        parse(text).expect_err("must be rejected")
    }

    #[test]
    fn every_event_kind_parses() {
        let script = "0 mode 1280 720\n\
                      10 move -5 300\n\
                      20 button 1 2 3 down\n\
                      30 button 1 2 3 up\n\
                      40 wheel -1 2\n\
                      50 key 65 down\n\
                      60 key 0xff0d up\n";
        assert_eq!(
            parse(script).unwrap(),
            [
                (
                    ms(0),
                    ScriptEvent::Mode {
                        width: 1280,
                        height: 720
                    }
                ),
                (ms(10), ScriptEvent::Move { x: -5, y: 300 }),
                (
                    ms(20),
                    ScriptEvent::Button {
                        x: 1,
                        y: 2,
                        button: 3,
                        down: true
                    }
                ),
                (
                    ms(30),
                    ScriptEvent::Button {
                        x: 1,
                        y: 2,
                        button: 3,
                        down: false
                    }
                ),
                (ms(40), ScriptEvent::Wheel { dx: -1, dy: 2 }),
                (
                    ms(50),
                    ScriptEvent::Key {
                        keysym: 65,
                        down: true
                    }
                ),
                (
                    ms(60),
                    ScriptEvent::Key {
                        keysym: 0xff0d,
                        down: false
                    }
                ),
            ]
        );
    }

    #[test]
    fn hex_keysym_accepts_either_prefix_case() {
        let e = parse("0 key 0XFF0D down").unwrap();
        assert_eq!(
            e[0].1,
            ScriptEvent::Key {
                keysym: 0xff0d,
                down: true
            }
        );
    }

    #[test]
    fn comments_and_blank_lines_are_ignored_and_equal_times_are_allowed() {
        let script = "# a script\n\n  \n5 move 1 1   # trailing\n   # indented\n5 move 2 2\n";
        let events = parse(script).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(parse("").unwrap(), []);
    }

    #[test]
    fn the_error_names_the_line_after_comments_and_blanks() {
        let e = err("# c\n\n0 move 1 1\n1 jump 1 1\n");
        assert_eq!(e.line, 4);
        assert!(e.message.contains("jump"), "{e}");
        assert!(e.to_string().starts_with("line 4: "), "{e}");
    }

    #[test]
    fn missing_and_extra_fields_are_rejected() {
        assert_eq!(err("0 move 1").line, 1);
        assert!(err("0 move 1").message.contains("needs 2"));
        assert!(err("0 move 1 2 3").message.contains("takes 2"));
        assert!(err("0 button 1 2 3").message.contains("needs 4"));
        assert!(err("0").message.contains("event name"));
        assert!(err("0 key 65").message.contains("needs 2"));
    }

    #[test]
    fn out_of_range_and_non_numeric_values_are_rejected() {
        assert!(err("0 mode 65536 1").message.contains("width"));
        assert!(err("0 mode 1 -1").message.contains("height"));
        assert!(err("0 move 32768 0").message.contains("x"));
        assert!(err("0 move 0 -32769").message.contains("y"));
        assert!(err("0 button 0 0 256 down").message.contains("button"));
        assert!(err("0 wheel 0 x").message.contains("dy"));
        assert!(err("0 key 0x100000000 down").message.contains("keysym"));
        assert!(err("0 key 0xZZ down").message.contains("keysym"));
        assert!(err("-1 move 0 0").message.contains("time"));
        assert!(err("soon move 0 0").message.contains("time"));
    }

    #[test]
    fn a_bad_direction_is_rejected() {
        assert!(err("0 key 65 press").message.contains("down"));
        assert!(err("0 button 0 0 1 sideways").message.contains("sideways"));
    }

    #[test]
    fn unknown_verbs_are_rejected() {
        assert!(err("0 click 1 1").message.contains("unknown event `click`"));
    }

    #[test]
    fn time_going_back_is_rejected_with_the_line() {
        let e = err("100 move 0 0\n50 move 1 1\n");
        assert_eq!(e.line, 2);
        assert!(
            e.message.contains("50 ms") && e.message.contains("100 ms"),
            "{e}"
        );
    }
}
