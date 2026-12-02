//! Push-to-talk: the hold state machine behind `[hotkeys] hold` and
//! `caps_lock_hold`.
//!
//! One hold at a time. A trigger pressed with exactly its modifiers held
//! begins one; it starts dictation at once (`hold`) or once it has been held
//! for `hold_min_ms` (`caps_lock_hold`, so a tap stays a Caps Lock tap). The
//! release stops and transcribes, or cancels when it came sooner than
//! `hold_min_ms`. Any other key pressed while the trigger is down, another
//! trigger included, makes the hold a shortcut: what it started is
//! cancelled, and nothing more happens until the trigger is released. Key
//! repeats never reach the machine. Mouse buttons that are not triggers
//! (a click while holding) do not count as other keys.
//!
//! The machine only decides; [`super::start_hotkey_listener`] feeds it
//! presses, releases and deadline ticks with their instants, and turns its
//! [`HoldEvent`]s into `hold` commands, so every timing is unit-tested here.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use evdev::Key;

use super::{modifiers_held, HotkeyBinding};

/// A key that starts a hold.
#[derive(Debug, Clone)]
pub(crate) struct HoldTrigger {
    pub(crate) binding: HotkeyBinding,
    /// Caps Lock of `caps_lock_hold`: dictation starts only once the key has
    /// been held for the threshold, and each release reports whether it was
    /// a tap ([`HoldEvent::CapsLockReleased`]).
    pub(crate) caps_lock: bool,
}

impl HoldTrigger {
    /// `[hotkeys] hold`: starts at the press.
    pub(crate) fn hold(binding: HotkeyBinding) -> Self {
        Self {
            binding,
            caps_lock: false,
        }
    }

    /// `[hotkeys] caps_lock_hold`: bare Caps Lock, started at the threshold.
    pub(crate) fn caps_lock() -> Self {
        Self {
            binding: HotkeyBinding {
                modifiers: Vec::new(),
                trigger: Key::KEY_CAPSLOCK,
            },
            caps_lock: true,
        }
    }
}

/// What the machine asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HoldEvent {
    /// Start dictating.
    Start,
    /// Stop and transcribe.
    Stop,
    /// Discard what `Start` began.
    Cancel,
    /// Caps Lock of `caps_lock_hold` went down.
    CapsLockPressed,
    /// Caps Lock of `caps_lock_hold` went up; `tap` when it was down for
    /// less than the threshold (a Caps Lock tap, not a hold).
    CapsLockReleased { tap: bool },
}

/// The hold in progress.
#[derive(Debug)]
struct Active {
    trigger: usize,
    pressed_at: Instant,
    /// `Start` was sent.
    started: bool,
    /// Another key was pressed meanwhile: a shortcut, not a hold.
    shortcut: bool,
}

#[derive(Debug)]
pub(crate) struct HoldMachine {
    triggers: Vec<HoldTrigger>,
    min: Duration,
    active: Option<Active>,
}

impl HoldMachine {
    pub(crate) fn new(triggers: Vec<HoldTrigger>, min: Duration) -> Self {
        Self {
            triggers,
            min,
            active: None,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.triggers.is_empty()
    }

    pub(crate) fn triggers(&self) -> &[HoldTrigger] {
        &self.triggers
    }

    /// Drop the Caps Lock trigger (refused at startup).
    pub(crate) fn remove_caps_lock(&mut self) {
        self.triggers.retain(|t| !t.caps_lock);
    }

    /// `key` went down; `held` is every key down now, `key` included.
    pub(crate) fn press(&mut self, key: Key, held: &HashSet<Key>, now: Instant) -> Vec<HoldEvent> {
        let other = self.counts_as_other(key);
        if let Some(active) = &mut self.active {
            let own = self.triggers[active.trigger].binding.trigger == key;
            if own || active.shortcut || !other {
                return Vec::new();
            }
            active.shortcut = true;
            return if active.started {
                vec![HoldEvent::Cancel]
            } else {
                Vec::new()
            };
        }
        let Some(trigger) = self
            .triggers
            .iter()
            .position(|t| t.binding.trigger == key && modifiers_held(held, &t.binding.modifiers))
        else {
            return Vec::new();
        };
        let started = !self.triggers[trigger].caps_lock;
        self.active = Some(Active {
            trigger,
            pressed_at: now,
            started,
            shortcut: false,
        });
        if started {
            vec![HoldEvent::Start]
        } else {
            vec![HoldEvent::CapsLockPressed]
        }
    }

    /// `key` went up.
    pub(crate) fn release(&mut self, key: Key, now: Instant) -> Vec<HoldEvent> {
        let Some(active) = &self.active else {
            return Vec::new();
        };
        let trigger = &self.triggers[active.trigger];
        if trigger.binding.trigger != key {
            return Vec::new();
        }
        let long = now.saturating_duration_since(active.pressed_at) >= self.min;
        let mut events = Vec::new();
        if active.started && !active.shortcut {
            events.push(if long {
                HoldEvent::Stop
            } else {
                HoldEvent::Cancel
            });
        }
        if trigger.caps_lock {
            events.push(HoldEvent::CapsLockReleased { tap: !long });
        }
        self.active = None;
        events
    }

    /// When [`tick`](Self::tick) has something to do: the threshold of a
    /// hold that starts there.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        let active = self.active.as_ref()?;
        (!active.started && !active.shortcut).then(|| active.pressed_at + self.min)
    }

    /// Time passed: a hold that starts at the threshold starts once it is
    /// reached.
    pub(crate) fn tick(&mut self, now: Instant) -> Vec<HoldEvent> {
        match self.deadline() {
            Some(deadline) if now >= deadline => {
                if let Some(active) = &mut self.active {
                    active.started = true;
                }
                vec![HoldEvent::Start]
            }
            _ => Vec::new(),
        }
    }

    /// Whether a press of `key` during a hold makes it a shortcut: a
    /// keyboard key, or another trigger. Mouse clicks are not.
    fn counts_as_other(&self, key: Key) -> bool {
        key.code() < Key::BTN_0.code() || self.triggers.iter().any(|t| t.binding.trigger == key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkey::parse_hotkey;

    const MIN: Duration = Duration::from_millis(300);

    enum Step {
        Press(Key, u64),
        Release(Key, u64),
        Tick(u64),
    }
    use Step::{Press, Release, Tick};

    /// Run `steps` (each at its ms from the start) and collect every event.
    fn run(triggers: Vec<HoldTrigger>, steps: &[Step]) -> Vec<HoldEvent> {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut machine = HoldMachine::new(triggers, MIN);
        let mut held = HashSet::new();
        let mut events = Vec::new();
        for step in steps {
            match *step {
                Press(key, ms) => {
                    held.insert(key);
                    events.extend(machine.press(key, &held, at(ms)));
                }
                Release(key, ms) => {
                    held.remove(&key);
                    events.extend(machine.release(key, at(ms)));
                }
                Tick(ms) => events.extend(machine.tick(at(ms))),
            }
        }
        events
    }

    fn hold(spec: &str) -> HoldTrigger {
        HoldTrigger::hold(parse_hotkey(spec).unwrap())
    }

    const SCROLL: Key = Key::KEY_SCROLLLOCK;
    const SIDE: Key = Key::BTN_SIDE;
    const CAPS: Key = Key::KEY_CAPSLOCK;

    /// What one trigger does, by timing and by what else is pressed.
    #[test]
    fn a_hold_starts_stops_or_cancels_by_its_timing() {
        use HoldEvent::{Cancel, CapsLockPressed, CapsLockReleased, Start, Stop};
        type Row = (&'static str, Vec<HoldTrigger>, Vec<Step>, Vec<HoldEvent>);
        let rows: Vec<Row> = vec![
            (
                "held past the threshold: start, then stop",
                vec![hold("ScrollLock")],
                vec![Press(SCROLL, 0), Release(SCROLL, 1200)],
                vec![Start, Stop],
            ),
            (
                "released exactly at the threshold counts as a hold",
                vec![hold("ScrollLock")],
                vec![Press(SCROLL, 0), Release(SCROLL, 300)],
                vec![Start, Stop],
            ),
            (
                "a quick click cancels",
                vec![hold("MouseSide")],
                vec![Press(SIDE, 0), Release(SIDE, 120)],
                vec![Start, Cancel],
            ),
            (
                "a second press of the held trigger (another device) is ignored",
                vec![hold("ScrollLock")],
                vec![Press(SCROLL, 0), Press(SCROLL, 50), Release(SCROLL, 900)],
                vec![Start, Stop],
            ),
            (
                "another key while held is a shortcut: cancelled once, release silent",
                vec![hold("ScrollLock")],
                vec![
                    Press(SCROLL, 0),
                    Press(Key::KEY_A, 500),
                    Press(Key::KEY_B, 600),
                    Release(SCROLL, 900),
                ],
                vec![Start, Cancel],
            ),
            (
                "a modifier pressed while held is a shortcut too",
                vec![hold("ScrollLock")],
                vec![
                    Press(SCROLL, 0),
                    Press(Key::KEY_LEFTCTRL, 500),
                    Release(SCROLL, 900),
                ],
                vec![Start, Cancel],
            ),
            (
                "a left click while held is not",
                vec![hold("ScrollLock")],
                vec![
                    Press(SCROLL, 0),
                    Press(Key::BTN_LEFT, 400),
                    Release(Key::BTN_LEFT, 450),
                    Release(SCROLL, 900),
                ],
                vec![Start, Stop],
            ),
            (
                "keys released while held change nothing",
                vec![hold("ScrollLock")],
                vec![
                    Press(SCROLL, 0),
                    Release(Key::KEY_A, 100),
                    Release(SCROLL, 900),
                ],
                vec![Start, Stop],
            ),
            (
                "the binding's modifiers must be held, exactly",
                vec![hold("Super+MouseSide")],
                vec![
                    Press(SIDE, 0),
                    Release(SIDE, 900),
                    Press(Key::KEY_LEFTMETA, 1000),
                    Press(Key::KEY_LEFTSHIFT, 1010),
                    Press(SIDE, 1020),
                    Release(SIDE, 1900),
                    Release(Key::KEY_LEFTSHIFT, 2000),
                    Press(SIDE, 2100),
                    Release(SIDE, 2900),
                ],
                vec![Start, Stop],
            ),
            (
                "two triggers at once: the second makes the first a shortcut",
                vec![hold("ScrollLock"), hold("MouseSide")],
                vec![
                    Press(SCROLL, 0),
                    Press(SIDE, 400),
                    Release(SIDE, 900),
                    Release(SCROLL, 1000),
                ],
                vec![Start, Cancel],
            ),
            (
                "the other trigger works on its own afterwards",
                vec![hold("ScrollLock"), hold("MouseSide")],
                vec![
                    Press(SCROLL, 0),
                    Release(SCROLL, 500),
                    Press(SIDE, 600),
                    Release(SIDE, 1000),
                ],
                vec![Start, Stop, Start, Stop],
            ),
            (
                "caps: a tap starts nothing and reports a tap",
                vec![HoldTrigger::caps_lock()],
                vec![Press(CAPS, 0), Tick(100), Release(CAPS, 150), Tick(400)],
                vec![CapsLockPressed, CapsLockReleased { tap: true }],
            ),
            (
                "caps: held, it starts at the threshold and stops on release",
                vec![HoldTrigger::caps_lock()],
                vec![
                    Press(CAPS, 0),
                    Tick(299),
                    Tick(300),
                    Tick(500),
                    Release(CAPS, 2000),
                ],
                vec![
                    CapsLockPressed,
                    Start,
                    Stop,
                    CapsLockReleased { tap: false },
                ],
            ),
            (
                "caps: a shortcut before the threshold never starts",
                vec![HoldTrigger::caps_lock()],
                vec![
                    Press(CAPS, 0),
                    Press(Key::KEY_A, 100),
                    Tick(300),
                    Release(CAPS, 700),
                ],
                vec![CapsLockPressed, CapsLockReleased { tap: false }],
            ),
            (
                "caps: a shortcut after the start cancels",
                vec![HoldTrigger::caps_lock()],
                vec![
                    Press(CAPS, 0),
                    Tick(300),
                    Press(Key::KEY_A, 500),
                    Release(CAPS, 700),
                ],
                vec![
                    CapsLockPressed,
                    Start,
                    Cancel,
                    CapsLockReleased { tap: false },
                ],
            ),
            (
                "caps with a modifier held is plain Caps Lock",
                vec![HoldTrigger::caps_lock()],
                vec![
                    Press(Key::KEY_LEFTSHIFT, 0),
                    Press(CAPS, 10),
                    Tick(400),
                    Release(CAPS, 900),
                ],
                vec![],
            ),
        ];
        for (what, triggers, steps, expected) in rows {
            assert_eq!(run(triggers, &steps), expected, "{what}");
        }
    }

    /// The listener sleeps until the deadline only while a delayed start is
    /// pending.
    #[test]
    fn a_deadline_is_set_only_while_a_start_waits() {
        let t0 = Instant::now();
        let mut machine = HoldMachine::new(vec![HoldTrigger::caps_lock(), hold("Pause")], MIN);
        assert_eq!(machine.deadline(), None);
        machine.press(CAPS, &HashSet::from([CAPS]), t0);
        assert_eq!(machine.deadline(), Some(t0 + MIN));
        machine.tick(t0 + MIN);
        assert_eq!(machine.deadline(), None, "started");
        machine.release(CAPS, t0 + MIN * 2);
        machine.press(Key::KEY_PAUSE, &HashSet::from([Key::KEY_PAUSE]), t0);
        assert_eq!(machine.deadline(), None, "starts at the press");
    }
}
