//! `[hotkeys] caps_lock_hold` on X11: keep Caps Lock's lock state a tap's,
//! whatever a hold did.
//!
//! The listener does not grab devices, so the X server sees every Caps Lock
//! press and release and runs the key's own action. Nothing in the keymap is
//! changed (no `setxkbmap -option caps:none`, nothing to restore on exit);
//! the lock is put right after each release instead, through XKB:
//!
//! - Caps Lock locks caps (keysym `Caps_Lock`): the key toggles the lock
//!   itself, so a hold has it toggled back. During the hold the lock and its
//!   LED show caps on.
//! - Caps Lock does nothing (keysym `VoidSymbol` or none, as `caps:none`
//!   leaves it): a tap toggles the lock here.
//! - Caps Lock does something else (an XKB option made it Escape, Control or
//!   a layout switch): the lock is left alone; the hold still dictates.
//!
//! The lock is set, not toggled: to the lock before the press after a
//! hold, to its opposite after a tap. So it ends right however the X server
//! ran the key's own action, and when the keymap changed between the press
//! and the release (desktops re-apply their XKB options, e.g. on a layout
//! switch). What Caps Lock does is read at the press and at the release;
//! if either says [`CapsKey::Other`], the lock is left alone.
//!
//! The lock before the press comes from the X server's own record: the
//! connection selects XKB state events for lock changes, and each names the
//! key and event that caused it. If a Caps Lock press changed the lock, the
//! lock before it is the one before that change; otherwise the press left
//! it as it was, and the lock seen when the press arrived is it. The X
//! server and whisrs read the key from evdev each on their own, so the
//! press may reach the server before or after whisrs: reading the lock at
//! the press alone would be a race.
//!
//! Each release waits until the X server has the key up too (`QueryKeymap`),
//! so every change the press and the release made is in by then.
//! Everything runs on one thread, in the order of the key events.
//!
//! Wayland has no client access to the lock state, and under Xwayland the
//! X server's lock is not the compositor's: [`start`] refuses both, and the
//! listener then leaves Caps Lock unbound. When the connection to the X
//! server is lost the thread logs it and ends; the listeners see their
//! sends fail and leave Caps Lock a plain key from then on. It does not
//! reconnect: a new X server is a new session, whose whisrsd starts anew.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::Context;
use tracing::{debug, error, warn};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::{ConnectionError, ReplyError};
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{ConnectionExt as _, ModMask, KEY_PRESS_EVENT};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

/// Caps Lock's X keycode: its evdev code (58) plus 8.
const CAPS_KEYCODE: u8 = 66;
/// `Caps_Lock`, `VoidSymbol` and `NoSymbol`.
const XK_CAPS_LOCK: u32 = 0xffe5;
const XK_VOID_SYMBOL: u32 = 0x00ff_ffff;
const NO_SYMBOL: u32 = 0;
/// How long the X server may lag behind the evdev release.
const RELEASE_WAIT: Duration = Duration::from_millis(500);

/// What Caps Lock does in the X server's current keymap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CapsKey {
    /// It locks caps.
    Locks,
    /// It does nothing.
    Inert,
    /// It is mapped to something else.
    Other,
}

impl CapsKey {
    fn from_keysym(keysym: u32) -> Self {
        match keysym {
            XK_CAPS_LOCK => Self::Locks,
            XK_VOID_SYMBOL | NO_SYMBOL => Self::Inert,
            _ => Self::Other,
        }
    }
}

/// What the listener tells the Caps Lock thread, in the order of the key
/// events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CapsEvent {
    /// The `caps_lock_hold` trigger went down.
    Pressed,
    /// It went up; `tap` if it was a tap.
    Released { tap: bool },
    /// Caps Lock went up from a press that was no trigger (Shift+Caps
    /// Lock): forget the changes so far.
    Ignored,
}

/// A change of the Lock modifier the X server reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LockChange {
    /// Whether caps is locked after it.
    locked: bool,
    /// Whether a Caps Lock press made it.
    caps_press: bool,
}

/// The lock before the press: before the last change a Caps Lock press
/// made, where `start` is the lock before `changes`; with no such change,
/// `at_press`, the lock seen when the press arrived.
fn lock_before_press(start: bool, changes: &[LockChange], at_press: bool) -> bool {
    let mut lock = start;
    let mut before = None;
    for change in changes {
        if change.caps_press {
            before = Some(lock);
        }
        lock = change.locked;
    }
    before.unwrap_or(at_press)
}

/// The lock a release leaves: as it was before the press after a hold,
/// the other way after a tap.
fn lock_after(before: bool, tap: bool) -> bool {
    before != tap
}

fn on_off(locked: bool) -> &'static str {
    if locked {
        "on"
    } else {
        "off"
    }
}

/// Start keeping Caps Lock's lock right: connect, check, and run the
/// thread [`CapsEvent`]s go to.
pub(crate) fn start() -> anyhow::Result<mpsc::Sender<CapsEvent>> {
    let fixer = CapsLock::connect()?;
    match fixer.key() {
        Ok(CapsKey::Other) => warn!(
            "caps_lock_hold: an XKB option maps Caps Lock to another key; holding it \
             dictates, its own action is left as it is"
        ),
        Ok(key) => debug!("caps_lock_hold: Caps Lock is {key:?}"),
        Err(e) => warn!("caps_lock_hold: cannot read the keymap: {e:#}"),
    }
    fixer.spawn()
}

/// Whether `e` says the X connection is gone (not one request refused).
fn connection_lost(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause.is::<ConnectionError>()
            || matches!(
                cause.downcast_ref::<ReplyError>(),
                Some(ReplyError::ConnectionError(_))
            )
    })
}

struct CapsLock {
    conn: RustConnection,
    /// The lock as of the last state event read.
    lock: bool,
    /// The lock before `changes`.
    start: bool,
    /// Lock changes since the last release.
    changes: Vec<LockChange>,
    /// The lock and the key's mode when the trigger's press arrived.
    at_press: Option<(bool, CapsKey)>,
}

impl CapsLock {
    /// Connect to `$DISPLAY`; refuse anything but a real X server with XKB.
    /// Selects the XKB state events of lock changes.
    fn connect() -> anyhow::Result<Self> {
        let (conn, _) = x11rb::connect(None)
            .context("no X server to connect to (caps_lock_hold works on X11 only)")?;
        if conn
            .extension_information("XWAYLAND")
            .context("failed to query the XWAYLAND extension")?
            .is_some()
        {
            anyhow::bail!(
                "this is a Wayland session (Xwayland): caps_lock_hold works on X11 only, \
                 since the compositor owns the Caps Lock state"
            );
        }
        let reply = conn
            .xkb_use_extension(1, 0)
            .context("failed to query XKB")?
            .reply()
            .context("failed to query XKB")?;
        if !reply.supported {
            anyhow::bail!("the X server has no usable XKB extension");
        }
        let details = xkb::SelectEventsAux {
            state_notify: Some(xkb::SelectEventsAuxStateNotify {
                affect_state: xkb::StatePart::MODIFIER_LOCK,
                state_details: xkb::StatePart::MODIFIER_LOCK,
            }),
            ..Default::default()
        };
        conn.xkb_select_events(
            xkb::ID::USE_CORE_KBD.into(),
            xkb::EventType::from(0u16),
            xkb::EventType::from(0u16),
            xkb::MapPart::from(0u16),
            xkb::MapPart::from(0u16),
            &details,
        )
        .context("failed to select XKB state events")?
        .check()
        .context("failed to select XKB state events")?;
        let mut caps = Self {
            conn,
            lock: false,
            start: false,
            changes: Vec::new(),
            at_press: None,
        };
        caps.lock = caps.read_lock()?;
        caps.forget();
        Ok(caps)
    }

    /// Handle `events` on a thread of their own, in order, until the X
    /// connection is lost.
    fn spawn(mut self) -> anyhow::Result<mpsc::Sender<CapsEvent>> {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("caps-lock".into())
            .spawn(move || {
                for event in rx {
                    let Err(e) = self.handle(event) else { continue };
                    if connection_lost(&e) {
                        error!(
                            "caps_lock_hold stopped, the X server connection is lost ({e:#}): \
                             Caps Lock is a plain key until whisrsd restarts"
                        );
                        return;
                    }
                    warn!("caps_lock_hold: {e:#}");
                    self.forget();
                }
            })
            .context("failed to start the Caps Lock thread")?;
        Ok(tx)
    }

    /// What Caps Lock does now.
    fn key(&self) -> anyhow::Result<CapsKey> {
        let mapping = self
            .conn
            .get_keyboard_mapping(CAPS_KEYCODE, 1)?
            .reply()
            .context("failed to read the keyboard mapping")?;
        Ok(CapsKey::from_keysym(
            mapping.keysyms.first().copied().unwrap_or(NO_SYMBOL),
        ))
    }

    fn handle(&mut self, event: CapsEvent) -> anyhow::Result<()> {
        match event {
            CapsEvent::Pressed => {
                self.read_changes()?;
                self.at_press = Some((self.lock, self.key()?));
            }
            CapsEvent::Released { tap } => self.released(tap)?,
            CapsEvent::Ignored => {
                self.wait_key_up()?;
                self.read_changes()?;
                self.forget();
            }
        }
        Ok(())
    }

    /// Caps Lock went up: wait until the X server has it up too, then set
    /// the lock to [`lock_after`] the lock before the press.
    fn released(&mut self, tap: bool) -> anyhow::Result<()> {
        self.wait_key_up()?;
        self.read_changes()?;
        let now = self.key()?;
        let (at_press, then) = self.at_press.take().unwrap_or((self.lock, now));
        let before = lock_before_press(self.start, &self.changes, at_press);
        let what = if tap { "tap" } else { "hold" };
        if then == CapsKey::Other || now == CapsKey::Other {
            debug!(
                "caps_lock_hold: {what}, Caps Lock {then:?} at the press and {now:?} at the \
                 release: lock left {}",
                on_off(self.lock)
            );
            self.forget();
            return Ok(());
        }
        let target = lock_after(before, tap);
        let server = self.lock;
        if server != target {
            self.set_lock(target)?;
            self.read_changes()?;
        }
        debug!(
            "caps_lock_hold: {what}, Caps Lock {then:?} at the press and {now:?} at the release: \
             lock {} before, {} after (the X server left it {})",
            on_off(before),
            on_off(target),
            on_off(server)
        );
        self.forget();
        Ok(())
    }

    /// Start a new record of changes from the lock as it is.
    fn forget(&mut self) {
        self.start = self.lock;
        self.changes.clear();
        self.at_press = None;
    }

    /// Block until the X server has Caps Lock up (at most
    /// [`RELEASE_WAIT`]).
    fn wait_key_up(&self) -> anyhow::Result<()> {
        let deadline = Instant::now() + RELEASE_WAIT;
        loop {
            let keymap = self.conn.query_keymap()?.reply()?;
            let down = keymap.keys[usize::from(CAPS_KEYCODE / 8)] & (1 << (CAPS_KEYCODE % 8)) != 0;
            if !down {
                return Ok(());
            }
            if Instant::now() >= deadline {
                anyhow::bail!("the X server still has Caps Lock down; its lock is left alone");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Read every state event the server sent so far: a round trip, so all
    /// it sent before is in.
    fn read_changes(&mut self) -> anyhow::Result<()> {
        self.conn
            .get_input_focus()?
            .reply()
            .context("X server round-trip failed")?;
        while let Some(event) = self.conn.poll_for_event()? {
            if let Event::XkbStateNotify(state) = event {
                if !state.changed.contains(xkb::StatePart::MODIFIER_LOCK) {
                    continue;
                }
                let change = LockChange {
                    locked: state.locked_mods.contains(ModMask::LOCK),
                    caps_press: state.keycode == CAPS_KEYCODE
                        && state.event_type == KEY_PRESS_EVENT,
                };
                debug!("caps_lock_hold: {change:?}");
                self.lock = change.locked;
                self.changes.push(change);
            }
        }
        Ok(())
    }

    fn read_lock(&self) -> anyhow::Result<bool> {
        let state = self
            .conn
            .xkb_get_state(xkb::ID::USE_CORE_KBD.into())?
            .reply()
            .context("failed to read the XKB state")?;
        Ok(state.locked_mods.contains(ModMask::LOCK))
    }

    fn set_lock(&self, locked: bool) -> anyhow::Result<()> {
        self.conn
            .xkb_latch_lock_state(
                xkb::ID::USE_CORE_KBD.into(),
                ModMask::LOCK,
                if locked {
                    ModMask::LOCK
                } else {
                    ModMask::from(0u16)
                },
                false,
                xkb::Group::M1,
                ModMask::from(0u16),
                false,
                0,
            )?
            .check()
            .context("failed to set the Caps Lock state")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lock before the press is the one before the last change a Caps
    /// Lock press made, else the lock seen at the press; a release leaves
    /// it after a hold and turns it after a tap.
    #[test]
    fn a_release_sets_the_lock_from_the_one_before_the_press() {
        const PRESS_ON: LockChange = LockChange {
            locked: true,
            caps_press: true,
        };
        const PRESS_OFF: LockChange = LockChange {
            locked: false,
            caps_press: true,
        };
        const RELEASE_OFF: LockChange = LockChange {
            locked: false,
            caps_press: false,
        };
        const OTHER_ON: LockChange = LockChange {
            locked: true,
            caps_press: false,
        };
        // (what, start, changes, lock at the press, tap, lock after)
        type Row = (&'static str, bool, &'static [LockChange], bool, bool, bool);
        let rows: [Row; 9] = [
            (
                "Caps_Lock, off, hold",
                false,
                &[PRESS_ON],
                true,
                false,
                false,
            ),
            ("Caps_Lock, off, tap", false, &[PRESS_ON], true, true, true),
            (
                "Caps_Lock, on, hold",
                true,
                &[RELEASE_OFF],
                true,
                false,
                true,
            ),
            (
                "Caps_Lock, on, tap",
                true,
                &[RELEASE_OFF],
                true,
                true,
                false,
            ),
            ("VoidSymbol, off, tap", false, &[], false, true, true),
            ("VoidSymbol, on, hold", true, &[], true, false, true),
            (
                "an earlier change by someone else before a Caps Lock press",
                false,
                &[OTHER_ON, PRESS_OFF],
                false,
                false,
                true,
            ),
            (
                "an earlier change by someone else with no Caps Lock press change",
                false,
                &[OTHER_ON, RELEASE_OFF],
                true,
                false,
                true,
            ),
            (
                "two Caps Lock press changes: uses the last one",
                true,
                &[PRESS_OFF, PRESS_ON],
                true,
                false,
                false,
            ),
        ];
        for (what, start, changes, at_press, tap, after) in rows {
            let before = lock_before_press(start, changes, at_press);
            assert_eq!(lock_after(before, tap), after, "{what}");
        }
    }
}
