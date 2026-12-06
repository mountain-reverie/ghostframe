// SPDX-License-Identifier: MIT OR Apache-2.0
//! The `--input-script` file of `connect --headless`: timed input and
//! display-mode events, and waits on what the server does, one per line,
//! parsed and validated up front.
//!
//! ```text
//! <ms> mode <width> <height>
//! <ms> move <x> <y>
//! <ms> button <x> <y> <button> down|up
//! <ms> wheel <dx> <dy>
//! <ms> key <keysym> down|up        # keysym decimal or 0x hex
//! wait-frame <timeout_ms>
//! wait-still <quiet_ms> <timeout_ms>
//! snapshot <path>
//! quit
//! ```
//!
//! `#` starts a comment; blank lines are ignored. Lines run in order. Event
//! times count from the first frame, and never go back between two waits.
//!
//! `wait-frame`, `wait-still`, `snapshot` and `quit` lines carry no time and
//! run right after the line before them: a wait that follows an event begins
//! when that event is sent. A wait, `snapshot` or `quit` before any event
//! begins at the first frame.
//!
//! `wait-frame` continues when the client publishes a frame after the wait
//! began. That frame need not be an answer to the event just sent: it can be
//! one that was already on its way, or a later refinement of an earlier
//! picture. `wait-still` continues once no frame has arrived for `quiet_ms`,
//! counted from the later of the wait's start and the last frame since; it
//! needs `0 < quiet_ms <= timeout_ms`. A wait that is not satisfied within
//! its timeout fails the run.
//!
//! To act and then look at the settled result: `wait-still` (nothing is on
//! its way any more), the events, `wait-frame` (the answer has begun to
//! arrive), `wait-still` (it has finished). `quiet_ms` has to outlast the
//! longest gap between two frames of one change.
//!
//! When a wait completes, the event clock restarts there: later event times
//! count from that moment and may start again from 0.
//!
//! `snapshot <path>` writes the picture the client holds at that point, the
//! most recently published frame, to `<path>` as a binary PPM (P6, 8-bit RGB) of
//! the exported buffer, what a window would show. `<path>` is one word
//! without whitespace or `#`, relative to the current directory. It does not
//! wait for anything and does not restart the event clock: take it after a
//! `wait-still`, when the picture held is the settled one. The file is
//! written under a temporary name and renamed, so it is complete when the
//! line is done; a snapshot that cannot be taken fails the run. A script with
//! a `snapshot` makes the client allocate its export buffers in CPU-mappable
//! memory (`Config::debug_map_frames`), which production leaves off: it is
//! for tests.
//!
//! `quit` ends the session cleanly and must be the last line. A script that
//! has one must reach it: the run fails if it ends earlier, whatever ended
//! it. Input sent right before `quit` may not reach the server; put a wait
//! between them.
//!
//! [`parse`] turns the text into [`Step`]s; [`ScriptPlayer`] sequences them
//! against frame arrivals and a clock it is given, so it needs no session.

use std::path::PathBuf;
use std::time::{Duration, Instant};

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

/// One script line, with its 1-based source line for error messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub line: usize,
    pub kind: StepKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepKind {
    /// Play `event` at `at` on the event clock (see the module docs).
    Event {
        at: Duration,
        event: ScriptEvent,
    },
    WaitFrame {
        timeout: Duration,
    },
    WaitStill {
        quiet: Duration,
        timeout: Duration,
    },
    /// Write the latest frame to `path`.
    Snapshot {
        path: PathBuf,
    },
    Quit,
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

/// Parse a whole script into steps. Any bad line is an error; nothing is
/// skipped.
pub fn parse(text: &str) -> Result<Vec<Step>, ScriptError> {
    let mut steps: Vec<Step> = Vec::new();
    // Time of the previous event since the last wait; times restart there.
    let mut previous: Option<Duration> = None;
    let mut quit_line: Option<usize> = None;
    for (index, raw) in text.lines().enumerate() {
        let line = index + 1;
        let content = raw.split('#').next().unwrap_or("").trim();
        if content.is_empty() {
            continue;
        }
        if let Some(quit_line) = quit_line {
            return Err(ScriptError {
                line,
                message: format!("nothing can run after `quit` on line {quit_line}"),
            });
        }
        let kind = parse_line(content).map_err(|message| ScriptError { line, message })?;
        match kind {
            StepKind::Event { at, .. } => {
                if let Some(previous) = previous
                    && at < previous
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
                previous = Some(at);
            }
            StepKind::Quit => quit_line = Some(line),
            StepKind::Snapshot { .. } => {}
            StepKind::WaitFrame { .. } | StepKind::WaitStill { .. } => previous = None,
        }
        steps.push(Step { line, kind });
    }
    Ok(steps)
}

fn parse_line(content: &str) -> Result<StepKind, String> {
    let mut words = content.split_whitespace();
    let first = words.next().ok_or("empty line")?;
    if matches!(first, "wait-frame" | "wait-still" | "snapshot" | "quit") {
        let args: Vec<&str> = words.collect();
        return parse_untimed(first, &args);
    }
    let at = Duration::from_millis(number::<u64>("time", first)?);
    let verb = words.next().ok_or("missing the event name")?;
    let args: Vec<&str> = words.collect();
    let want = |n: usize| want_values(verb, args.len(), n);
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
    Ok(StepKind::Event { at, event })
}

/// The lines that start with their name instead of a time.
fn parse_untimed(verb: &str, args: &[&str]) -> Result<StepKind, String> {
    let millis = |what: &str, word: &str| number::<u64>(what, word).map(Duration::from_millis);
    match verb {
        "wait-frame" => {
            want_values(verb, args.len(), 1)?;
            Ok(StepKind::WaitFrame {
                timeout: millis("timeout", args[0])?,
            })
        }
        "wait-still" => {
            want_values(verb, args.len(), 2)?;
            let quiet = millis("quiet time", args[0])?;
            let timeout = millis("timeout", args[1])?;
            if quiet.is_zero() {
                return Err("the quiet time must be above 0 ms".to_string());
            }
            if quiet > timeout {
                return Err(format!(
                    "the quiet time {} ms is longer than the timeout {} ms",
                    quiet.as_millis(),
                    timeout.as_millis()
                ));
            }
            Ok(StepKind::WaitStill { quiet, timeout })
        }
        "snapshot" => {
            want_values(verb, args.len(), 1)?;
            Ok(StepKind::Snapshot {
                path: PathBuf::from(args[0]),
            })
        }
        _ => {
            want_values(verb, args.len(), 0)?;
            Ok(StepKind::Quit)
        }
    }
}

fn want_values(verb: &str, got: usize, n: usize) -> Result<(), String> {
    if got < n {
        Err(format!("`{verb}` needs {n} values, got {got}"))
    } else if got > n {
        Err(format!("`{verb}` takes {n} values, got {got}"))
    } else {
        Ok(())
    }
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

/// Whether a script has a `snapshot` line, and so needs CPU-mappable frames.
pub fn has_snapshot(steps: &[Step]) -> bool {
    steps
        .iter()
        .any(|step| matches!(step.kind, StepKind::Snapshot { .. }))
}

/// What the player asks its driver to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Play(ScriptEvent),
    /// Write the latest frame to `path`; `line` is the script line, for the
    /// error if that fails.
    Snapshot {
        line: usize,
        path: PathBuf,
    },
    /// End the session cleanly.
    Quit,
}

/// A wait that was not satisfied within its timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitFailed {
    pub line: usize,
    /// `None` for a `wait-frame`.
    pub quiet: Option<Duration>,
    pub timeout: Duration,
}

impl std::fmt::Display for WaitFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "input script line {}: ", self.line)?;
        match self.quiet {
            Some(quiet) => write!(
                f,
                "the picture did not stay still for {} ms within {} ms",
                quiet.as_millis(),
                self.timeout.as_millis()
            ),
            None => write!(f, "no frame within {} ms", self.timeout.as_millis()),
        }
    }
}

impl std::error::Error for WaitFailed {}

#[derive(Debug, Clone, Copy)]
struct Clock {
    /// What event times count from: the first frame, then each completed wait.
    origin: Instant,
    /// The time the script has reached: where the next wait or `quit` begins.
    position: Instant,
}

/// Sequences parsed steps against frame arrivals. It reads no clock and
/// touches no session: the driver reports frames with [`on_frame`], and
/// calls [`advance`] with the current time to get what to do next.
///
/// Call order within one pass of a driver loop: [`on_frame`] for every frame
/// seen, then [`advance`], then poll no longer than [`next_deadline`]. A frame
/// only counts for a wait that began before it.
///
/// [`on_frame`]: ScriptPlayer::on_frame
/// [`advance`]: ScriptPlayer::advance
/// [`next_deadline`]: ScriptPlayer::next_deadline
#[derive(Debug)]
pub struct ScriptPlayer {
    steps: Vec<Step>,
    next: usize,
    /// `None` until the first frame starts the script.
    clock: Option<Clock>,
    /// Frames reported since the last `advance`.
    frames: Vec<Instant>,
    /// The latest frame seen by the running `wait-still`.
    last_frame: Option<Instant>,
}

impl ScriptPlayer {
    pub fn new(steps: Vec<Step>) -> Self {
        Self {
            steps,
            next: 0,
            clock: None,
            frames: Vec::new(),
            last_frame: None,
        }
    }

    /// Steps not yet completed.
    pub fn remaining(&self) -> usize {
        self.steps.len() - self.next
    }

    /// The line the script stopped at, when it has a `quit` it did not
    /// reach. `None` for a script without `quit`, which may end anywhere.
    pub fn stopped_before_quit(&self) -> Option<usize> {
        let ends_in_quit = matches!(self.steps.last()?.kind, StepKind::Quit);
        let at = self.steps.get(self.next)?;
        ends_in_quit.then_some(at.line)
    }

    /// A frame arrived at `now`. The first one starts the script.
    pub fn on_frame(&mut self, now: Instant) {
        if self.clock.is_none() {
            self.clock = Some(Clock {
                origin: now,
                position: now,
            });
        }
        self.frames.push(now);
    }

    /// Run everything due at `now`: events whose time has come, waits that
    /// are satisfied. Frames reported since the last call are taken into
    /// account here. Fails if a wait ran out of time.
    pub fn advance(&mut self, now: Instant) -> Result<Vec<Action>, WaitFailed> {
        let mut actions = Vec::new();
        let result = self.advance_into(now, &mut actions);
        self.frames.clear();
        result.map(|()| actions)
    }

    fn advance_into(&mut self, now: Instant, actions: &mut Vec<Action>) -> Result<(), WaitFailed> {
        let Some(mut clock) = self.clock else {
            return Ok(());
        };
        while let Some(step) = self.steps.get(self.next).cloned() {
            let begin = clock.position;
            let finished_at = match step.kind {
                StepKind::Event { at, event } => {
                    let due = clock.origin + at;
                    if due > now {
                        break;
                    }
                    actions.push(Action::Play(event));
                    // Not `due`: a wait that follows must not count a frame
                    // that arrived before the event was sent.
                    clock.position = now;
                    self.next += 1;
                    continue;
                }
                StepKind::Snapshot { path } => {
                    actions.push(Action::Snapshot {
                        line: step.line,
                        path,
                    });
                    self.next += 1;
                    continue;
                }
                StepKind::Quit => {
                    actions.push(Action::Quit);
                    self.next = self.steps.len();
                    break;
                }
                StepKind::WaitFrame { timeout } => {
                    let deadline = begin + timeout;
                    match self.frames.iter().copied().find(|f| *f > begin) {
                        Some(frame) if frame <= deadline => frame,
                        _ if now >= deadline => {
                            self.clock = Some(clock);
                            return Err(WaitFailed {
                                line: step.line,
                                quiet: None,
                                timeout,
                            });
                        }
                        _ => break,
                    }
                }
                StepKind::WaitStill { quiet, timeout } => {
                    let deadline = begin + timeout;
                    let mut quiet_from = self.last_frame.unwrap_or(begin);
                    for frame in self.frames.iter().copied().filter(|f| *f > begin) {
                        if quiet_from + quiet <= frame {
                            break;
                        }
                        quiet_from = frame;
                    }
                    let quiet_end = quiet_from + quiet;
                    if quiet_end <= now && quiet_end <= deadline {
                        quiet_end
                    } else if now >= deadline {
                        self.clock = Some(clock);
                        return Err(WaitFailed {
                            line: step.line,
                            quiet: Some(quiet),
                            timeout,
                        });
                    } else {
                        self.last_frame = Some(quiet_from);
                        break;
                    }
                }
            };
            clock = Clock {
                origin: finished_at,
                position: finished_at,
            };
            self.last_frame = None;
            self.next += 1;
        }
        self.clock = Some(clock);
        Ok(())
    }

    /// The next time `advance` has something to do without another frame:
    /// an event coming due, or a wait that is satisfied or timed out. `None`
    /// before the first frame and once every step has run. Only meaningful
    /// right after `advance`.
    pub fn next_deadline(&self) -> Option<Instant> {
        let clock = self.clock?;
        let begin = clock.position;
        Some(match self.steps.get(self.next)?.kind {
            StepKind::Event { at, .. } => clock.origin + at,
            StepKind::Snapshot { .. } | StepKind::Quit => begin,
            StepKind::WaitFrame { timeout } => begin + timeout,
            StepKind::WaitStill { quiet, timeout } => {
                let quiet_from = self.last_frame.unwrap_or(begin);
                (quiet_from + quiet).min(begin + timeout)
            }
        })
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

    /// The timed events of a script made only of them.
    fn events(text: &str) -> Vec<(Duration, ScriptEvent)> {
        parse(text)
            .unwrap()
            .into_iter()
            .map(|step| match step.kind {
                StepKind::Event { at, event } => (at, event),
                other => panic!("not an event: {other:?}"),
            })
            .collect()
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
            events(script),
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
        let e = events("0 key 0XFF0D down");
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
        assert_eq!(parse(script).unwrap().len(), 2);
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

    #[test]
    fn steps_keep_their_source_line() {
        let steps = parse("# c\n\n0 move 1 1\nwait-frame 50\nquit\n").unwrap();
        let lines: Vec<usize> = steps.iter().map(|step| step.line).collect();
        assert_eq!(lines, [3, 4, 5]);
    }

    #[test]
    fn wait_lines_and_quit_parse() {
        let steps = parse("wait-frame 5000\nwait-still 1500 20000\nquit # done\n").unwrap();
        let kinds: Vec<StepKind> = steps.into_iter().map(|step| step.kind).collect();
        assert_eq!(
            kinds,
            [
                StepKind::WaitFrame { timeout: ms(5000) },
                StepKind::WaitStill {
                    quiet: ms(1500),
                    timeout: ms(20000)
                },
                StepKind::Quit,
            ]
        );
    }

    #[test]
    fn snapshot_parses_with_its_path_and_line() {
        let steps =
            parse("# c\nsnapshot out/before.ppm # now\n0 move 1 1\nsnapshot b.ppm\n").unwrap();
        assert_eq!(
            steps[0],
            Step {
                line: 2,
                kind: StepKind::Snapshot {
                    path: PathBuf::from("out/before.ppm")
                }
            }
        );
        assert_eq!(steps[2].line, 4);
        assert!(has_snapshot(&steps));
        assert!(!has_snapshot(&parse("0 move 1 1\nquit\n").unwrap()));
    }

    #[test]
    fn snapshot_argument_errors() {
        let e = err("0 move 1 1\nsnapshot");
        assert_eq!(e.line, 2);
        assert!(e.message.contains("needs 1"), "{e}");
        assert!(err("snapshot a b").message.contains("takes 1"));
        assert!(err("snapshot # only a comment").message.contains("needs 1"));
        assert!(
            err("0 snapshot a.ppm")
                .message
                .contains("unknown event `snapshot`")
        );
    }

    #[test]
    fn snapshot_does_not_restart_the_time_check() {
        assert!(parse("100 move 0 0\nsnapshot a.ppm\n100 move 1 1\n").is_ok());
        let e = err("100 move 0 0\nsnapshot a.ppm\n50 move 1 1\n");
        assert_eq!(e.line, 3);
    }

    #[test]
    fn nothing_may_follow_quit_not_even_a_snapshot() {
        assert_eq!(err("quit\nsnapshot a.ppm").line, 2);
        assert!(parse("snapshot a.ppm\nquit\n").is_ok());
    }

    #[test]
    fn wait_and_quit_argument_errors() {
        assert!(err("wait-frame").message.contains("needs 1"));
        assert!(err("wait-frame 1 2").message.contains("takes 1"));
        assert!(err("wait-frame soon").message.contains("timeout"));
        assert!(err("wait-still 10").message.contains("needs 2"));
        assert!(err("wait-still x 10").message.contains("quiet"));
        assert!(err("quit now").message.contains("takes 0"));
        assert!(err("0 quit").message.contains("unknown event `quit`"));
    }

    #[test]
    fn wait_still_needs_a_positive_quiet_time_within_the_timeout() {
        assert!(err("wait-still 0 100").message.contains("above 0"));
        let e = err("0 move 0 0\nwait-still 101 100");
        assert_eq!(e.line, 2);
        assert!(e.message.contains("longer than the timeout"), "{e}");
        assert!(parse("wait-still 100 100").is_ok());
    }

    #[test]
    fn nothing_may_follow_quit() {
        let e = err("0 move 0 0\nquit\n# fine\n\n5 move 1 1\n");
        assert_eq!(e.line, 5);
        assert!(e.message.contains("line 2"), "{e}");
        assert_eq!(err("quit\nquit").line, 2);
        assert_eq!(err("quit\nbogus").line, 2);
    }

    #[test]
    fn the_time_check_restarts_after_a_wait() {
        assert!(parse("100 move 0 0\nwait-frame 10\n0 move 1 1\n").is_ok());
        assert!(parse("100 move 0 0\nwait-still 5 10\n0 move 1 1\n50 move 2 2\n").is_ok());
        let e = err("100 move 0 0\nwait-frame 10\n50 move 1 1\n20 move 2 2\n");
        assert_eq!(e.line, 4);
    }

    fn player(text: &str) -> ScriptPlayer {
        ScriptPlayer::new(parse(text).unwrap())
    }

    fn mv(x: i16) -> Action {
        Action::Play(ScriptEvent::Move { x, y: 0 })
    }

    #[test]
    fn events_wait_for_the_first_frame_and_keep_their_times() {
        let t0 = Instant::now();
        let mut p = player("0 move 1 0\n100 move 2 0\n");
        assert_eq!(p.advance(t0 + ms(500)).unwrap(), []);
        assert_eq!(p.next_deadline(), None);
        p.on_frame(t0 + ms(1000));
        assert_eq!(p.advance(t0 + ms(1000)).unwrap(), [mv(1)]);
        assert_eq!(p.next_deadline(), Some(t0 + ms(1100)));
        assert_eq!(p.advance(t0 + ms(1099)).unwrap(), []);
        assert_eq!(p.advance(t0 + ms(1100)).unwrap(), [mv(2)]);
        assert_eq!(p.remaining(), 0);
        assert_eq!(p.next_deadline(), None);
    }

    #[test]
    fn wait_frame_is_not_satisfied_by_an_earlier_frame() {
        let t0 = Instant::now();
        let mut p = player("50 move 1 0\nwait-frame 100\n0 move 2 0\n");
        p.on_frame(t0);
        assert_eq!(p.advance(t0).unwrap(), []);
        // A frame between the first and the wait's start does not count.
        p.on_frame(t0 + ms(20));
        assert_eq!(p.advance(t0 + ms(50)).unwrap(), [mv(1)]);
        assert_eq!(p.next_deadline(), Some(t0 + ms(150)));
        p.on_frame(t0 + ms(80));
        assert_eq!(p.advance(t0 + ms(80)).unwrap(), [mv(2)]);
    }

    #[test]
    fn wait_frame_ignores_a_frame_that_arrived_before_a_late_event_was_sent() {
        let t0 = Instant::now();
        let mut p = player("50 move 1 0\nwait-frame 100\nquit\n");
        p.on_frame(t0);
        p.on_frame(t0 + ms(40));
        // Due at 50, sent at 70: the frame at 60 cannot be an answer to it.
        p.on_frame(t0 + ms(60));
        assert_eq!(p.advance(t0 + ms(70)).unwrap(), [mv(1)]);
        p.on_frame(t0 + ms(90));
        assert_eq!(p.advance(t0 + ms(90)).unwrap(), [Action::Quit]);
    }

    #[test]
    fn wait_frame_times_out_and_names_the_line() {
        let t0 = Instant::now();
        let mut p = player("wait-frame 100\nquit\n");
        p.on_frame(t0);
        assert_eq!(p.advance(t0).unwrap(), []);
        assert_eq!(p.next_deadline(), Some(t0 + ms(100)));
        assert_eq!(p.advance(t0 + ms(99)).unwrap(), []);
        let failure = p.advance(t0 + ms(100)).unwrap_err();
        assert_eq!(failure.line, 1);
        assert_eq!(
            failure.to_string(),
            "input script line 1: no frame within 100 ms"
        );
    }

    #[test]
    fn a_frame_after_the_wait_frame_deadline_does_not_satisfy_it() {
        let t0 = Instant::now();
        let mut p = player("wait-frame 100\n");
        p.on_frame(t0);
        p.advance(t0).unwrap();
        p.on_frame(t0 + ms(150));
        assert!(p.advance(t0 + ms(150)).is_err());
    }

    #[test]
    fn wait_still_is_quiet_from_the_start_when_no_frame_follows() {
        let t0 = Instant::now();
        let mut p = player("wait-still 30 200\n0 move 1 0\n");
        p.on_frame(t0);
        assert_eq!(p.advance(t0).unwrap(), []);
        assert_eq!(p.next_deadline(), Some(t0 + ms(30)));
        assert_eq!(p.advance(t0 + ms(29)).unwrap(), []);
        assert_eq!(p.advance(t0 + ms(30)).unwrap(), [mv(1)]);
    }

    #[test]
    fn wait_still_restarts_its_quiet_period_on_each_frame() {
        let t0 = Instant::now();
        let mut p = player("wait-still 30 200\n0 move 1 0\n");
        p.on_frame(t0);
        p.advance(t0).unwrap();
        p.on_frame(t0 + ms(20));
        assert_eq!(p.advance(t0 + ms(20)).unwrap(), []);
        assert_eq!(p.next_deadline(), Some(t0 + ms(50)));
        p.on_frame(t0 + ms(45));
        assert_eq!(p.advance(t0 + ms(45)).unwrap(), []);
        assert_eq!(p.next_deadline(), Some(t0 + ms(75)));
        assert_eq!(p.advance(t0 + ms(74)).unwrap(), []);
        assert_eq!(p.advance(t0 + ms(75)).unwrap(), [mv(1)]);
    }

    #[test]
    fn wait_still_sees_a_quiet_gap_inside_one_pass() {
        let t0 = Instant::now();
        let mut p = player("wait-still 30 200\nquit\n");
        p.on_frame(t0);
        p.advance(t0).unwrap();
        p.on_frame(t0 + ms(10));
        p.on_frame(t0 + ms(100));
        assert_eq!(p.advance(t0 + ms(110)).unwrap(), [Action::Quit]);
    }

    #[test]
    fn wait_still_does_not_count_frames_from_before_it_began() {
        let t0 = Instant::now();
        let mut p = player("100 move 1 0\nwait-still 30 200\nquit\n");
        p.on_frame(t0);
        p.on_frame(t0 + ms(90));
        assert_eq!(p.advance(t0 + ms(100)).unwrap(), [mv(1)]);
        assert_eq!(p.next_deadline(), Some(t0 + ms(130)));
        assert_eq!(p.advance(t0 + ms(130)).unwrap(), [Action::Quit]);
    }

    #[test]
    fn wait_still_times_out_when_frames_keep_coming() {
        let t0 = Instant::now();
        let mut p = player("wait-still 30 100\nquit\n");
        p.on_frame(t0);
        p.advance(t0).unwrap();
        for at in [20, 40, 60, 80] {
            p.on_frame(t0 + ms(at));
            assert_eq!(p.advance(t0 + ms(at)).unwrap(), []);
        }
        assert_eq!(p.next_deadline(), Some(t0 + ms(100)));
        p.on_frame(t0 + ms(99));
        assert_eq!(p.advance(t0 + ms(99)).unwrap(), []);
        let failure = p.advance(t0 + ms(100)).unwrap_err();
        assert_eq!(
            failure.to_string(),
            "input script line 1: the picture did not stay still for 30 ms within 100 ms"
        );
    }

    #[test]
    fn wait_still_with_quiet_equal_to_timeout_succeeds_when_silent() {
        let t0 = Instant::now();
        let mut p = player("wait-still 100 100\nquit\n");
        p.on_frame(t0);
        assert_eq!(p.advance(t0 + ms(100)).unwrap(), [Action::Quit]);
    }

    #[test]
    fn event_times_restart_after_a_wait() {
        let t0 = Instant::now();
        let mut p = player("0 move 1 0\nwait-frame 100\n0 move 2 0\n30 move 3 0\n");
        p.on_frame(t0);
        assert_eq!(p.advance(t0).unwrap(), [mv(1)]);
        p.on_frame(t0 + ms(70));
        assert_eq!(p.advance(t0 + ms(70)).unwrap(), [mv(2)]);
        assert_eq!(p.next_deadline(), Some(t0 + ms(100)));
        assert_eq!(p.advance(t0 + ms(99)).unwrap(), []);
        assert_eq!(p.advance(t0 + ms(100)).unwrap(), [mv(3)]);
    }

    #[test]
    fn a_wait_starts_when_the_last_event_was_sent() {
        let t0 = Instant::now();
        let mut p = player("40 move 1 0\nwait-frame 100\n");
        p.on_frame(t0);
        p.advance(t0).unwrap();
        assert_eq!(p.advance(t0 + ms(41)).unwrap(), [mv(1)]);
        assert_eq!(p.next_deadline(), Some(t0 + ms(141)));
        assert_eq!(p.advance(t0 + ms(140)).unwrap(), []);
        assert!(p.advance(t0 + ms(141)).is_err());
    }

    #[test]
    fn a_script_may_start_with_a_wait() {
        let t0 = Instant::now();
        let mut p = player("wait-frame 100\n0 move 1 0\n");
        assert_eq!(p.next_deadline(), None);
        p.on_frame(t0 + ms(500));
        assert_eq!(p.advance(t0 + ms(500)).unwrap(), []);
        assert_eq!(p.next_deadline(), Some(t0 + ms(600)));
        p.on_frame(t0 + ms(520));
        assert_eq!(p.advance(t0 + ms(520)).unwrap(), [mv(1)]);
    }

    #[test]
    fn quit_runs_after_the_earlier_events_and_ends_the_script() {
        let t0 = Instant::now();
        let mut p = player("10 move 1 0\nquit\n");
        p.on_frame(t0);
        assert_eq!(p.advance(t0).unwrap(), []);
        assert_eq!(p.next_deadline(), Some(t0 + ms(10)));
        assert_eq!(p.advance(t0 + ms(10)).unwrap(), [mv(1), Action::Quit]);
        assert_eq!(p.remaining(), 0);
        assert_eq!(p.next_deadline(), None);
    }

    fn shot(line: usize, path: &str) -> Action {
        Action::Snapshot {
            line,
            path: PathBuf::from(path),
        }
    }

    #[test]
    fn snapshot_comes_out_in_order_between_events_and_waits() {
        let t0 = Instant::now();
        let mut p = player(
            "10 move 1 0\nsnapshot a.ppm\n20 move 2 0\nwait-frame 100\nsnapshot b.ppm\nquit\n",
        );
        p.on_frame(t0);
        assert_eq!(p.advance(t0).unwrap(), []);
        assert_eq!(
            p.advance(t0 + ms(20)).unwrap(),
            [mv(1), shot(2, "a.ppm"), mv(2)]
        );
        p.on_frame(t0 + ms(50));
        // The wait completing and the snapshot behind it come out together.
        assert_eq!(
            p.advance(t0 + ms(50)).unwrap(),
            [shot(5, "b.ppm"), Action::Quit]
        );
    }

    #[test]
    fn snapshot_waits_for_the_first_frame_and_for_nothing_else() {
        let t0 = Instant::now();
        let mut p = player("snapshot a.ppm\nquit\n");
        assert_eq!(p.advance(t0).unwrap(), []);
        assert_eq!(p.next_deadline(), None);
        p.on_frame(t0 + ms(7));
        assert_eq!(
            p.advance(t0 + ms(7)).unwrap(),
            [shot(1, "a.ppm"), Action::Quit]
        );
    }

    #[test]
    fn snapshot_does_not_restart_the_event_clock_or_move_a_wait() {
        let t0 = Instant::now();
        let mut p =
            player("wait-frame 100\n30 move 1 0\nsnapshot a.ppm\n60 move 2 0\nwait-frame 100\n");
        p.on_frame(t0);
        p.advance(t0).unwrap();
        p.on_frame(t0 + ms(10));
        // The wait ended at 10, so the first event is due at 40.
        assert_eq!(p.advance(t0 + ms(10)).unwrap(), []);
        assert_eq!(p.next_deadline(), Some(t0 + ms(40)));
        assert_eq!(p.advance(t0 + ms(40)).unwrap(), [mv(1), shot(3, "a.ppm")]);
        // Still counting from 10: the next event is due at 70, not at 100.
        assert_eq!(p.next_deadline(), Some(t0 + ms(70)));
        assert_eq!(p.advance(t0 + ms(70)).unwrap(), [mv(2)]);
        // The wait began when that event was sent.
        assert_eq!(p.next_deadline(), Some(t0 + ms(170)));
    }

    #[test]
    fn snapshot_never_blocks_quit() {
        let t0 = Instant::now();
        let mut p = player("snapshot a.ppm\nsnapshot b.ppm\nquit\n");
        p.on_frame(t0);
        assert_eq!(
            p.advance(t0).unwrap(),
            [shot(1, "a.ppm"), shot(2, "b.ppm"), Action::Quit]
        );
        assert_eq!(p.stopped_before_quit(), None);
    }

    #[test]
    fn a_script_with_a_snapshot_still_reports_where_it_stopped() {
        let t0 = Instant::now();
        let mut p = player("snapshot a.ppm\nwait-frame 100\nquit\n");
        p.on_frame(t0);
        p.advance(t0).unwrap();
        assert_eq!(p.stopped_before_quit(), Some(2));
    }

    #[test]
    fn remaining_counts_the_steps_not_yet_done() {
        let t0 = Instant::now();
        let mut p = player("0 move 1 0\nwait-frame 100\n0 move 2 0\n");
        assert_eq!(p.remaining(), 3);
        p.on_frame(t0);
        p.advance(t0).unwrap();
        assert_eq!(p.remaining(), 2);
    }

    #[test]
    fn wait_still_fails_when_the_quiet_gap_ends_after_the_deadline() {
        let t0 = Instant::now();
        let mut p = player("wait-still 30 100\nquit\n");
        p.on_frame(t0);
        for at in [20, 40, 60, 80, 115] {
            p.on_frame(t0 + ms(at));
        }
        assert!(p.advance(t0 + ms(120)).is_err());
    }

    #[test]
    fn two_waits_complete_in_one_pass() {
        let t0 = Instant::now();
        let mut p = player("wait-frame 100\nwait-frame 100\nquit\n");
        p.on_frame(t0);
        p.on_frame(t0 + ms(10));
        p.on_frame(t0 + ms(20));
        assert_eq!(p.advance(t0 + ms(25)).unwrap(), [Action::Quit]);
    }

    #[test]
    fn event_times_after_wait_still_count_from_the_end_of_the_quiet_period() {
        let t0 = Instant::now();
        let mut p = player("wait-still 50 1000\n20 move 1 0\n");
        p.on_frame(t0);
        // Noticed late: the quiet period ended at 50, so the event is due at 70.
        assert_eq!(p.advance(t0 + ms(60)).unwrap(), []);
        assert_eq!(p.next_deadline(), Some(t0 + ms(70)));
        assert_eq!(p.advance(t0 + ms(70)).unwrap(), [mv(1)]);
    }

    #[test]
    fn the_largest_timeout_does_not_overflow() {
        let t0 = Instant::now();
        let mut p = player("wait-frame 18446744073709551615\nquit\n");
        p.on_frame(t0);
        assert_eq!(p.advance(t0 + ms(10)).unwrap(), []);
        assert!(p.next_deadline().is_some());
    }

    #[test]
    fn a_script_with_quit_reports_where_it_stopped() {
        let t0 = Instant::now();
        let mut p = player("0 move 1 0\nwait-frame 100\nquit\n");
        assert_eq!(p.stopped_before_quit(), Some(1));
        p.on_frame(t0);
        p.advance(t0).unwrap();
        assert_eq!(p.stopped_before_quit(), Some(2));
        p.on_frame(t0 + ms(10));
        assert_eq!(p.advance(t0 + ms(10)).unwrap(), [Action::Quit]);
        assert_eq!(p.stopped_before_quit(), None);
    }

    #[test]
    fn a_script_without_quit_may_stop_anywhere() {
        assert_eq!(
            player("0 move 1 0\nwait-frame 100\n").stopped_before_quit(),
            None
        );
        assert_eq!(player("").stopped_before_quit(), None);
    }
}
