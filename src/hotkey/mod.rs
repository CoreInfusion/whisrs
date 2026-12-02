//! Global hotkey listener via evdev input devices.
//!
//! Passively monitors keyboards, and mice when a binding names a mouse
//! button, for configured combos and sends commands to the daemon when they
//! match. Devices are never grabbed: every key and button still reaches the
//! focused window. Each device's task forwards its key events to one task
//! that tracks the keys held across all devices, matches the bindings and
//! drives push-to-talk ([`hold`]).

mod caps_lock;
mod hold;
mod parse;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use evdev::{AttributeSetRef, Device, EventType, InputEventKind, Key};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use crate::agent::{Agent, AgentAction};
use crate::llm::LlmCommandConfig;
#[cfg(feature = "recording")]
use crate::recording::{RecordingAction, RecordingOptions};
use crate::{Command, HoldAction, HotkeyConfig};
use hold::{HoldEvent, HoldMachine, HoldTrigger};
pub use parse::{
    hotkey_parts, is_mouse_button, parse_hotkey, HotkeyBinding, KEY_NAMES, MODIFIER_NAMES,
};

/// How often to discover newly connected or disconnected keyboards.
const HOTKEY_SCAN_INTERVAL: Duration = Duration::from_secs(2);

/// Scans in a row with no keyboard listener before the one warning (~10 s).
/// Boot needs the grace period: keyboards, and udev's `input` group on their
/// nodes, can arrive after the daemon starts.
const HOTKEY_WARN_SCANS: u32 = 5;

/// Names of whisrs's own uinput devices: the typing keyboard and the selection copy's keyboard.
#[doc(hidden)]
pub const OWN_DEVICE_NAMES: [&str; 2] = ["whisrs virtual keyboard", "whisrs command"];

/// A configured hotkey action.
struct HotkeyAction {
    binding: HotkeyBinding,
    command: Command,
}

/// What a device's task, or the device scan, tells [`dispatch`].
enum Input {
    /// A key press (`down`) or release on device `device`, with the
    /// kernel's timestamp of it.
    Key {
        device: u64,
        key: Key,
        down: bool,
        time: SystemTime,
    },
    /// Device `device` is gone (unplugged, or its task ended): the keys it
    /// held count as released.
    Gone(u64),
}

/// A device the listener has open: its task, the id its events carry, and
/// whether it is a keyboard and whether its mouse buttons count.
struct Listener {
    task: tokio::task::JoinHandle<()>,
    id: u64,
    keyboard: bool,
    mouse: bool,
}

/// Start the global hotkey listener.
///
/// Enumerates keyboard input devices other than whisrs's own (and, for
/// mouse-button bindings, mice), listens for key events, and sends matching
/// commands through the provided channel. Rescans for devices while running
/// so hotplugged devices and late permission changes are picked up.
pub async fn start_hotkey_listener(
    config: &HotkeyConfig,
    llm_commands: &[LlmCommandConfig],
    agents: &[Agent],
    cmd_tx: mpsc::Sender<Command>,
) {
    let actions = build_actions(config, llm_commands, agents);
    let mut hold = build_hold(config);
    let caps_lock = caps_lock_fixer(&mut hold);

    if actions.is_empty() && hold.is_empty() {
        debug!("no hotkeys configured");
        return;
    }

    let mouse_buttons: HashSet<Key> = actions
        .iter()
        .map(|a| &a.binding)
        .chain(hold.triggers().iter().map(|t| &t.binding))
        .map(|b| b.trigger)
        .filter(|&k| is_mouse_button(k))
        .collect();
    let mouse_device = config
        .mouse_device
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_lowercase);

    let (event_tx, event_rx) = mpsc::channel(64);
    tokio::spawn(dispatch(actions, hold, caps_lock, event_rx, cmd_tx));

    let mut listeners: HashMap<NodeId, Listener> = HashMap::new();
    let mut next_id: u64 = 0;
    // Not keyboards or mice to use, or our own devices: remembered so they
    // are not reopened.
    let mut non_keyboards = HashSet::new();
    // Scans in a row with no keyboard listener, and whether an open in them
    // was denied; scans in a row with no mouse for the mouse-button hotkeys.
    let mut idle_scans = 0;
    let mut denied = false;
    let mut mouseless_scans = 0;
    // Each warning below fires once.
    let mut warned = false;
    let mut mouse_warned = false;
    let mut listing_warned = false;
    loop {
        match input_nodes() {
            Ok(nodes) => {
                // A listener that ended is dropped, so its node is reopened.
                let mut gone = Vec::new();
                listeners.retain(|_, l| {
                    let alive = !l.task.is_finished();
                    if !alive {
                        gone.push(l.id);
                    }
                    alive
                });
                let (added, removed) =
                    diff_nodes(listeners.keys().chain(non_keyboards.iter()), &nodes);
                for node in removed {
                    if let Some(l) = listeners.remove(&node) {
                        l.task.abort();
                        gone.push(l.id);
                    }
                    non_keyboards.remove(&node);
                }
                for id in gone {
                    let _ = event_tx.send(Input::Gone(id)).await;
                }
                for node in added {
                    let device = match Device::open(&node.0) {
                        Ok(device) => device,
                        Err(e) => {
                            denied |= e.kind() == std::io::ErrorKind::PermissionDenied;
                            debug!("cannot open {}: {e}", node.0.display());
                            continue;
                        }
                    };
                    let name = device.name().unwrap_or("unknown").to_string();
                    let mouse_ok =
                        !mouse_buttons.is_empty() && name_matches(&name, mouse_device.as_deref());
                    let keyboard = is_keyboard(&device, &node.0, &OWN_DEVICE_NAMES);
                    if keyboard {
                        info!("hotkey listener monitoring keyboard: {name}");
                    } else if mouse_ok
                        && !OWN_DEVICE_NAMES.contains(&name.as_str())
                        && is_mouse(&device, &mouse_buttons)
                    {
                        info!("hotkey listener monitoring mouse: {name}");
                    } else {
                        non_keyboards.insert(node);
                        continue;
                    }
                    let id = next_id;
                    next_id += 1;
                    let tx = event_tx.clone();
                    let task = tokio::spawn(async move {
                        if let Err(e) = forward_device(device, id, mouse_ok, tx).await {
                            debug!("hotkey listener for '{name}' stopped: {e}");
                        }
                    });
                    listeners.insert(
                        node,
                        Listener {
                            task,
                            id,
                            keyboard,
                            mouse: mouse_ok,
                        },
                    );
                }
                if listeners.values().any(|l| l.keyboard) {
                    idle_scans = 0;
                    denied = false;
                } else {
                    idle_scans += 1;
                }
                if mouse_buttons.is_empty() || listeners.values().any(|l| l.mouse) {
                    mouseless_scans = 0;
                } else {
                    mouseless_scans += 1;
                }
                if idle_scans >= HOTKEY_WARN_SCANS && !warned {
                    warned = true;
                    if denied {
                        warn!(
                            "Cannot open /dev/input devices: permission denied, so hotkeys \
                             cannot fire.\n\
                             Fix: sudo usermod -aG input $USER\n\
                                  # Then log out and log back in"
                        );
                    } else {
                        warn!(
                            "No keyboard found in /dev/input yet. Hotkeys start when one is \
                             connected."
                        );
                    }
                }
                if mouseless_scans >= HOTKEY_WARN_SCANS && !mouse_warned {
                    mouse_warned = true;
                    warn!(
                        "no mouse{} found for the mouse-button hotkeys yet",
                        mouse_device
                            .as_deref()
                            .map(|n| format!(" named like '{n}'"))
                            .unwrap_or_default()
                    );
                }
            }
            Err(e) => {
                if !listing_warned {
                    listing_warned = true;
                    warn!("failed to enumerate input devices: {e}");
                }
            }
        }
        tokio::time::sleep(HOTKEY_SCAN_INTERVAL).await;
    }
}

/// The push-to-talk triggers: `[hotkeys] hold` and `caps_lock_hold`. An
/// invalid `hold` is warned about and skipped, as other bindings are.
fn build_hold(config: &HotkeyConfig) -> HoldMachine {
    let mut triggers = Vec::new();
    if let Some(spec) = config.hold.as_deref().filter(|s| !s.trim().is_empty()) {
        match parse_hotkey(spec) {
            Ok(binding) => {
                info!("hotkey: hold = {spec} (push-to-talk)");
                triggers.push(HoldTrigger::hold(binding));
            }
            Err(e) => warn!("invalid hold hotkey '{spec}': {e}"),
        }
    }
    if config.caps_lock_hold {
        info!("hotkey: caps_lock_hold (tap = Caps Lock, hold = push-to-talk)");
        triggers.push(HoldTrigger::caps_lock());
    }
    HoldMachine::new(triggers, Duration::from_millis(config.hold_min_ms))
}

/// The thread that keeps Caps Lock's lock right under `caps_lock_hold`.
/// Where it cannot work (Wayland, no X server), Caps Lock is refused: an
/// error is logged and it is left unbound.
fn caps_lock_fixer(
    hold: &mut HoldMachine,
) -> Option<std::sync::mpsc::Sender<caps_lock::CapsEvent>> {
    if !hold.triggers().iter().any(|t| t.caps_lock) {
        return None;
    }
    match caps_lock::CapsLock::connect() {
        Ok(fixer) => {
            match fixer.key() {
                Ok(caps_lock::CapsKey::Other) => warn!(
                    "caps_lock_hold: an XKB option maps Caps Lock to another key; holding it \
                     dictates, its own action is left as it is"
                ),
                Ok(key) => debug!("caps_lock_hold: Caps Lock is {key:?}"),
                Err(e) => warn!("caps_lock_hold: cannot read the keymap: {e:#}"),
            }
            match fixer.spawn() {
                Ok(tx) => Some(tx),
                Err(e) => {
                    error!("caps_lock_hold refused, Caps Lock is not bound: {e:#}");
                    hold.remove_caps_lock();
                    None
                }
            }
        }
        Err(e) => {
            error!("caps_lock_hold refused, Caps Lock is not bound: {e:#}");
            hold.remove_caps_lock();
            None
        }
    }
}

/// Build the dispatch table: every set `[hotkeys]` field, every
/// `[[llm_commands]]` entry's `hotkey` and optional `set_hotkey`, and every
/// usable `[[agents]]` entry's `hotkey` (a voice turn) and
/// `new_session_hotkey` (one in a fresh session). Invalid specs are
/// warned about and skipped, so one bad combo never disables the rest.
///
/// Split out of [`start_hotkey_listener`] — which needs real input devices and
/// so cannot be unit-tested — because the failure this guards against is
/// silent: a field added to [`HotkeyConfig`] but not listed here parses fine,
/// validates fine, shows up in the config editor, and simply never fires.
/// `every_fixed_hotkey_field_is_dispatched` below fails when that happens.
fn build_actions(
    config: &HotkeyConfig,
    llm_commands: &[LlmCommandConfig],
    agents: &[Agent],
) -> Vec<HotkeyAction> {
    let mut actions = Vec::new();

    // Every field of `HotkeyConfig` must appear in this table.
    let fixed = [
        ("toggle", &config.toggle, Command::Toggle { language: None }),
        ("cancel", &config.cancel, Command::Cancel),
        ("command", &config.command, Command::CommandMode),
        ("speak", &config.speak, Command::Speak),
        // A build without the recording feature binds nothing for it; the
        // config warns that `[hotkeys] recording` is ignored.
        #[cfg(feature = "recording")]
        (
            "recording",
            &config.recording,
            Command::Recording {
                action: RecordingAction::Toggle,
                title: None,
                id: None,
                options: RecordingOptions::default(),
            },
        ),
        (
            "next_profile",
            &config.next_profile,
            Command::SwitchProfile { name: None },
        ),
    ];
    for (label, spec, command) in fixed {
        let Some(spec) = spec else { continue };
        match parse_hotkey(spec) {
            Ok(binding) => {
                info!("hotkey: {label} = {spec}");
                actions.push(HotkeyAction { binding, command });
            }
            Err(e) => warn!("invalid {label} hotkey '{spec}': {e}"),
        }
    }

    for entry in llm_commands {
        match parse_hotkey(&entry.hotkey) {
            Ok(binding) => {
                info!("hotkey: llm-command '{}' = {}", entry.name, entry.hotkey);
                actions.push(HotkeyAction {
                    binding,
                    command: Command::LlmCommand {
                        name: entry.name.clone(),
                    },
                });
            }
            Err(e) => warn!(
                "invalid hotkey '{}' for llm-command '{}': {e}",
                entry.hotkey, entry.name
            ),
        }

        if let Some(set_hotkey) = &entry.set_hotkey {
            match parse_hotkey(set_hotkey) {
                Ok(binding) => {
                    info!(
                        "hotkey: llm-command '{}' set-instruction = {}",
                        entry.name, set_hotkey
                    );
                    actions.push(HotkeyAction {
                        binding,
                        command: Command::SetLlmInstruction {
                            name: entry.name.clone(),
                        },
                    });
                }
                Err(e) => warn!(
                    "invalid set_hotkey '{}' for llm-command '{}': {e}",
                    set_hotkey, entry.name
                ),
            }
        }
    }

    for agent in agents {
        for (key, spec, new) in [
            ("hotkey", &agent.hotkey, false),
            ("new_session_hotkey", &agent.new_session_hotkey, true),
        ] {
            let Some(spec) = spec else { continue };
            match parse_hotkey(spec) {
                Ok(binding) => {
                    info!("hotkey: agent '{}' {key} = {spec}", agent.name);
                    actions.push(HotkeyAction {
                        binding,
                        command: Command::Agent {
                            action: AgentAction::Toggle,
                            name: Some(agent.name.clone()),
                            text: None,
                            new,
                        },
                    });
                }
                Err(e) => warn!("invalid {key} '{spec}' for agent '{}': {e}", agent.name),
            }
        }
    }

    actions
}

/// Modifier keys, left and right. A physically held one turns injected
/// keystrokes into shortcuts.
const MODIFIER_KEYS: [Key; 8] = [
    Key::KEY_LEFTMETA,
    Key::KEY_RIGHTMETA,
    Key::KEY_LEFTALT,
    Key::KEY_RIGHTALT,
    Key::KEY_LEFTCTRL,
    Key::KEY_RIGHTCTRL,
    Key::KEY_LEFTSHIFT,
    Key::KEY_RIGHTSHIFT,
];

/// Whether `keys` (a device's `EVIOCGKEY` state) holds any modifier down.
///
/// `pub` only so the `whisrsd` binary crate can reach it. Hidden from the
/// docs to keep it off the supported surface.
#[doc(hidden)]
pub fn any_modifier_down(keys: &AttributeSetRef<Key>) -> bool {
    MODIFIER_KEYS.iter().any(|&k| keys.contains(k))
}

/// Enumerate input nodes by path and inode, so reused event numbers are new devices.
fn input_nodes() -> anyhow::Result<HashSet<NodeId>> {
    use std::os::unix::fs::DirEntryExt;

    let mut nodes = HashSet::new();
    for entry in std::fs::read_dir("/dev/input")? {
        let entry = entry?;
        let path = entry.path();
        if is_event_node(&path) {
            nodes.insert((path, entry.ino()));
        }
    }
    Ok(nodes)
}

/// Whether `name` contains `filter` (lowercase), any case; no filter
/// matches every name.
fn name_matches(name: &str, filter: Option<&str>) -> bool {
    filter.is_none_or(|f| name.to_lowercase().contains(f))
}

/// Whether `device` is a mouse with one of `buttons`: it has a left button
/// and is no touchpad (those report finger tools).
fn is_mouse(device: &Device, buttons: &HashSet<Key>) -> bool {
    let Some(keys) = device.supported_keys() else {
        return false;
    };
    keys.contains(Key::BTN_LEFT)
        && !keys.contains(Key::BTN_TOOL_FINGER)
        && buttons.iter().any(|&b| keys.contains(b))
}

/// Whether `path` names an `eventN` node.
fn is_event_node(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("event"))
}

/// Whether `device` is a keyboard to use: it reports both `KEY_A` and
/// `KEY_LEFTMETA`, and is not named in `skip_names` (our own devices).
fn is_keyboard(device: &Device, path: &Path, skip_names: &[&str]) -> bool {
    let Some(keys) = device.supported_keys() else {
        return false;
    };
    if !(keys.contains(Key::KEY_A) && keys.contains(Key::KEY_LEFTMETA)) {
        return false;
    }
    let dev_name = device.name().unwrap_or("unknown");
    if skip_names.contains(&dev_name) {
        debug!("skipping own device: {} ({})", dev_name, path.display());
        return false;
    }
    debug!("found keyboard: {} ({})", dev_name, path.display());
    true
}

/// Identity of a `/dev/input` node: its path plus its inode. The inode
/// changes when a node is recreated, so a replugged device that reuses an
/// `eventN` number is reclassified rather than served from the cache.
type NodeId = (PathBuf, u64);

/// Keyboards open for read-only key-state probes, cached per node so
/// a probe does not reopen every `/dev/input/event*` node each time (that
/// costs 100+ ms; the key-state read itself is microseconds).
///
/// [`refresh`](Self::refresh) lists `/dev/input`, opens only new nodes, and
/// drops vanished ones. A node that fails to open is not cached, so it is
/// retried next time: udev applies the `input` group a few ms after a
/// hotplugged node appears, and a probe in that window must not skip the
/// keyboard for good. [`any_modifier_held`](Self::any_modifier_held)
/// evicts a device whose read fails (unplugged), so it is reclassified if
/// its node comes back. Devices are never grabbed.
///
/// `pub` only so the `whisrsd` binary crate can reach it. Hidden from the
/// docs to keep it off the supported surface.
#[doc(hidden)]
pub struct KeyboardCache {
    /// Device names never probed: our own uinput devices, whose modifiers
    /// are the ones we press.
    skip_names: &'static [&'static str],
    /// `Some` = a keyboard to probe; `None` = not a keyboard, or skipped by
    /// name. Unopenable nodes are left out so they are retried.
    nodes: HashMap<NodeId, Option<Device>>,
}

impl KeyboardCache {
    /// An empty cache that will ignore devices named in `skip_names`.
    pub fn new(skip_names: &'static [&'static str]) -> Self {
        Self {
            skip_names,
            nodes: HashMap::new(),
        }
    }

    /// Bring the cache in line with `/dev/input`: classify new nodes, drop
    /// vanished ones. Cheap when nothing changed (one `read_dir`).
    pub fn refresh(&mut self) -> anyhow::Result<()> {
        let current = input_nodes()?;
        let (added, removed) = diff_nodes(self.nodes.keys(), &current);
        for node in removed {
            self.nodes.remove(&node);
        }
        for node in added {
            let device = match Device::open(&node.0) {
                Ok(device) => device,
                Err(e) => {
                    debug!("cannot open {}: {e}", node.0.display());
                    continue;
                }
            };
            let probe = is_keyboard(&device, &node.0, self.skip_names);
            self.nodes.insert(node, probe.then_some(device));
        }
        Ok(())
    }

    /// Whether any cached keyboard reports a modifier down (`EVIOCGKEY`).
    /// A device whose read fails is evicted and counts as not held.
    pub fn any_modifier_held(&mut self) -> bool {
        let mut held = false;
        let mut failed = Vec::new();
        for (node, device) in &self.nodes {
            let Some(device) = device else { continue };
            match device.get_key_state() {
                Ok(keys) => {
                    if any_modifier_down(&keys) {
                        held = true;
                        break;
                    }
                }
                Err(e) => {
                    debug!("cannot read key state of {}: {e}", node.0.display());
                    failed.push(node.clone());
                }
            }
        }
        for node in failed {
            self.nodes.remove(&node);
        }
        held
    }

    /// Number of cached keyboards (probed devices).
    pub fn keyboard_count(&self) -> usize {
        self.nodes.values().filter(|d| d.is_some()).count()
    }
}

/// Split the node sets: (in `current` but not `cached`, in `cached` but not
/// `current`). Pure, so the cache bookkeeping is testable without
/// `/dev/input`.
fn diff_nodes<'a>(
    cached: impl Iterator<Item = &'a NodeId>,
    current: &HashSet<NodeId>,
) -> (Vec<NodeId>, Vec<NodeId>) {
    let cached: HashSet<&NodeId> = cached.collect();
    let added = current
        .iter()
        .filter(|n| !cached.contains(n))
        .cloned()
        .collect();
    let removed = cached
        .into_iter()
        .filter(|n| !current.contains(*n))
        .cloned()
        .collect();
    (added, removed)
}

/// Forward one device's key presses and releases to [`dispatch`], tagged
/// with its `id`. Repeats are dropped, and so are mouse buttons unless
/// `mouse_ok`.
async fn forward_device(
    device: Device,
    id: u64,
    mouse_ok: bool,
    tx: mpsc::Sender<Input>,
) -> anyhow::Result<()> {
    let mut stream = device.into_event_stream()?;
    loop {
        let event = stream.next_event().await?;
        if event.event_type() != EventType::KEY {
            continue;
        }
        let InputEventKind::Key(key) = event.kind() else {
            continue;
        };
        if is_mouse_button(key) && !mouse_ok {
            continue;
        }
        let down = match event.value() {
            1 => true,
            0 => false,
            _ => continue, // Repeat (2).
        };
        let event = Input::Key {
            device: id,
            key,
            down,
            time: event.timestamp(),
        };
        if tx.send(event).await.is_err() {
            return Ok(());
        }
    }
}

/// Match every device's key events against the bindings and the hold
/// triggers, and send the commands they ask for. Tracks the keys held across
/// devices, so a modifier on one keyboard and a mouse button combine; a
/// device that goes away releases the keys it held.
async fn dispatch(
    actions: Vec<HotkeyAction>,
    mut hold: HoldMachine,
    caps_lock: Option<std::sync::mpsc::Sender<caps_lock::CapsEvent>>,
    mut events: mpsc::Receiver<Input>,
    cmd_tx: mpsc::Sender<Command>,
) {
    // The keys each device holds, and all of them together.
    let mut held_by: HashMap<u64, HashSet<Key>> = HashMap::new();
    let mut held: HashSet<Key> = HashSet::new();
    let send_caps = |event| {
        if let Some(caps) = &caps_lock {
            let _ = caps.send(event);
        }
    };
    loop {
        let deadline = hold.deadline();
        let tick = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(Instant::from_std(deadline)).await,
                None => std::future::pending().await,
            }
        };
        let (hold_events, time) = tokio::select! {
            input = events.recv() => {
                let Some(input) = input else { return };
                let now = std::time::Instant::now();
                // The keys this input releases for good: none still held on
                // another device.
                let (released, time) = match input {
                    Input::Key { device, key, down: true, time } => {
                        held_by.entry(device).or_default().insert(key);
                        held.insert(key);
                        for action in &actions {
                            if key == action.binding.trigger
                                && modifiers_held(&held, &action.binding.modifiers)
                            {
                                debug!("hotkey matched: {:?}", action.command);
                                let _ = cmd_tx.send(action.command.clone()).await;
                            }
                        }
                        (Vec::new(), Some((hold.press(key, &held, now), time)))
                    }
                    Input::Key { device, key, down: false, time } => {
                        if let Some(keys) = held_by.get_mut(&device) {
                            keys.remove(&key);
                        }
                        (vec![key], Some((Vec::new(), time)))
                    }
                    Input::Gone(device) => {
                        let keys = held_by.remove(&device).unwrap_or_default();
                        (keys.into_iter().collect(), None)
                    }
                };
                let (mut hold_events, time) =
                    time.unwrap_or_else(|| (Vec::new(), SystemTime::now()));
                for key in released {
                    if held_by.values().any(|keys| keys.contains(&key)) {
                        continue;
                    }
                    held.remove(&key);
                    let events = hold.release(key, now);
                    let trigger = events
                        .iter()
                        .any(|e| matches!(e, HoldEvent::CapsLockReleased { .. }));
                    if key == Key::KEY_CAPSLOCK && !trigger {
                        send_caps(caps_lock::CapsEvent::Ignored);
                    }
                    hold_events.extend(events);
                }
                (hold_events, time)
            }
            () = tick => (hold.tick(std::time::Instant::now()), SystemTime::now()),
        };
        for event in hold_events {
            let action = match event {
                HoldEvent::Start => HoldAction::Start,
                HoldEvent::Stop => HoldAction::Stop,
                HoldEvent::Cancel => HoldAction::Cancel,
                HoldEvent::CapsLockPressed => {
                    send_caps(caps_lock::CapsEvent::Pressed);
                    continue;
                }
                HoldEvent::CapsLockReleased { tap } => {
                    send_caps(caps_lock::CapsEvent::Released { tap });
                    continue;
                }
            };
            debug!(
                "hold: {action:?} sent {} µs after the input event",
                SystemTime::now()
                    .duration_since(time)
                    .unwrap_or_default()
                    .as_micros()
            );
            let _ = cmd_tx.send(Command::Hold { action }).await;
        }
    }
}

/// True iff *exactly* the required modifiers are held — no more, no fewer —
/// with left/right variants treated as equivalent.
///
/// Requiring an exact set (not just a subset) means a less-specific binding
/// (e.g. `Ctrl+Alt+X`) does NOT also match when a more-specific one
/// (`Ctrl+Alt+Shift+X`) is pressed, so both can be bound to the same trigger
/// key with different modifier sets without shadowing each other.
fn modifiers_held(held: &HashSet<Key>, required: &[Key]) -> bool {
    /// Collapse right-hand modifier variants onto their left counterpart;
    /// non-modifier keys map to themselves.
    fn canon(k: Key) -> Key {
        match k {
            Key::KEY_RIGHTMETA => Key::KEY_LEFTMETA,
            Key::KEY_RIGHTALT => Key::KEY_LEFTALT,
            Key::KEY_RIGHTCTRL => Key::KEY_LEFTCTRL,
            Key::KEY_RIGHTSHIFT => Key::KEY_LEFTSHIFT,
            other => other,
        }
    }
    fn is_modifier(k: Key) -> bool {
        matches!(
            canon(k),
            Key::KEY_LEFTMETA | Key::KEY_LEFTALT | Key::KEY_LEFTCTRL | Key::KEY_LEFTSHIFT
        )
    }

    let required_canon: HashSet<Key> = required.iter().map(|k| canon(*k)).collect();

    // Every required modifier must be held...
    if !required_canon
        .iter()
        .all(|m| held.iter().any(|h| canon(*h) == *m))
    {
        return false;
    }
    // ...and no modifier outside the required set may be held.
    !held
        .iter()
        .any(|h| is_modifier(*h) && !required_canon.contains(&canon(*h)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_modifier_match() {
        let ctrl_alt = [Key::KEY_LEFTCTRL, Key::KEY_LEFTALT];
        let ctrl_alt_shift = [Key::KEY_LEFTCTRL, Key::KEY_LEFTALT, Key::KEY_LEFTSHIFT];

        // Ctrl+Alt held → matches Ctrl+Alt, not Ctrl+Alt+Shift.
        let held: HashSet<Key> =
            HashSet::from([Key::KEY_LEFTCTRL, Key::KEY_LEFTALT, Key::KEY_PAGEUP]);
        assert!(modifiers_held(&held, &ctrl_alt));
        assert!(!modifiers_held(&held, &ctrl_alt_shift));

        // Ctrl+Alt+Shift held → matches Ctrl+Alt+Shift, NOT the Ctrl+Alt
        // subset (the extra Shift must disqualify it — the shadowing bug).
        let held: HashSet<Key> = HashSet::from([
            Key::KEY_LEFTCTRL,
            Key::KEY_LEFTALT,
            Key::KEY_LEFTSHIFT,
            Key::KEY_PAGEUP,
        ]);
        assert!(modifiers_held(&held, &ctrl_alt_shift));
        assert!(!modifiers_held(&held, &ctrl_alt));
    }

    #[test]
    fn right_hand_modifiers_are_equivalent() {
        let held: HashSet<Key> = HashSet::from([Key::KEY_RIGHTCTRL, Key::KEY_PAGEUP]);
        assert!(modifiers_held(&held, &[Key::KEY_LEFTCTRL]));
    }

    #[test]
    fn bare_binding_requires_no_modifier_held() {
        // A bare binding ("ScrollLock") fires only when no modifier is held,
        // so it stays distinct from "Shift+ScrollLock".
        let held: HashSet<Key> = HashSet::from([Key::KEY_SCROLLLOCK]);
        assert!(modifiers_held(&held, &[]));

        for m in [Key::KEY_LEFTSHIFT, Key::KEY_RIGHTCTRL, Key::KEY_LEFTMETA] {
            let held: HashSet<Key> = HashSet::from([m, Key::KEY_SCROLLLOCK]);
            assert!(!modifiers_held(&held, &[]), "{m:?} held must not match");
        }
    }

    fn all_hotkeys_set() -> HotkeyConfig {
        HotkeyConfig {
            toggle: Some("Super+Shift+W".to_string()),
            cancel: Some("Super+Shift+D".to_string()),
            command: Some("Super+Shift+G".to_string()),
            speak: Some("Super+Shift+R".to_string()),
            recording: Some("Super+Shift+M".to_string()),
            next_profile: Some("Super+Shift+P".to_string()),
            hold: Some("Super+Shift+H".to_string()),
            hold_min_ms: 300,
            caps_lock_hold: true,
            mouse_device: Some("Logitech".to_string()),
        }
    }

    /// The `[hotkeys]` fields that are settings, not bindings of
    /// [`build_actions`]: push-to-talk is [`build_hold`]'s.
    const NOT_ACTIONS: [&str; 4] = ["hold", "hold_min_ms", "caps_lock_hold", "mouse_device"];

    /// Every field of [`HotkeyConfig`] must be wired to a command in
    /// [`build_actions`]. Derived from serde rather than a hand-written count,
    /// so a new field added to the struct fails here instead of shipping as
    /// a binding that parses, validates, and silently never fires.
    #[test]
    fn every_fixed_hotkey_field_is_dispatched() {
        let config = all_hotkeys_set();
        let fields = toml::Value::try_from(&config)
            .expect("HotkeyConfig serializes")
            .as_table()
            .expect("as a table")
            .len();

        let actions = build_actions(&config, &[], &[]);
        // `[hotkeys] recording` alone binds nothing in a build without the
        // recording feature, which warns that it is ignored.
        let ignored = usize::from(!cfg!(feature = "recording")) + NOT_ACTIONS.len();
        assert_eq!(
            actions.len(),
            fields - ignored,
            "every set [hotkeys] field must produce a listener action — a new field \
             needs a line in build_actions' `fixed` table"
        );
    }

    /// `[hotkeys] next_profile` sends the switch with no name: the daemon
    /// picks the next profile.
    #[test]
    fn next_profile_hotkey_switches_to_the_next_profile() {
        let config = HotkeyConfig {
            next_profile: Some("Super+Shift+P".to_string()),
            ..Default::default()
        };
        let actions = build_actions(&config, &[], &[]);
        assert_eq!(actions.len(), 1);
        assert!(
            matches!(actions[0].command, Command::SwitchProfile { name: None }),
            "{:?}",
            actions[0].command
        );
    }

    /// Built without the recording feature, `[hotkeys] recording` registers
    /// no key: pressing it would only reach a daemon that refuses it.
    #[cfg(not(feature = "recording"))]
    #[test]
    fn recording_hotkey_binds_nothing_without_the_feature() {
        let config = HotkeyConfig {
            recording: Some("ScrollLock".to_string()),
            ..Default::default()
        };
        assert!(build_actions(&config, &[], &[]).is_empty());
        let actions = build_actions(&all_hotkeys_set(), &[], &[]);
        assert!(actions
            .iter()
            .all(|a| !matches!(a.command, Command::Recording { .. })));
    }

    /// `[hotkeys] recording` takes the same forms as the other fields, the
    /// bare ScrollLock/Pause/F13-F24 bindings included.
    #[cfg(feature = "recording")]
    #[test]
    fn recording_hotkey_accepts_a_bare_binding() {
        let config = HotkeyConfig {
            recording: Some("ScrollLock".to_string()),
            ..Default::default()
        };
        let actions = build_actions(&config, &[], &[]);
        assert_eq!(actions.len(), 1);
        assert!(actions[0].binding.modifiers.is_empty());
        assert_eq!(actions[0].binding.trigger, Key::KEY_SCROLLLOCK);
        assert!(matches!(
            actions[0].command,
            Command::Recording {
                action: RecordingAction::Toggle,
                ..
            }
        ));
    }

    /// Each field is wired to its own command — a mis-ordered `fixed` table
    /// would silently send one key's press through another's handler.
    #[test]
    fn each_field_dispatches_its_own_command() {
        let actions = build_actions(&all_hotkeys_set(), &[], &[]);
        for expected in [
            Command::Toggle { language: None },
            Command::Cancel,
            Command::CommandMode,
            Command::Speak,
            #[cfg(feature = "recording")]
            Command::Recording {
                action: RecordingAction::Toggle,
                title: None,
                id: None,
                options: RecordingOptions::default(),
            },
        ] {
            assert_eq!(
                actions
                    .iter()
                    .filter(
                        |a| std::mem::discriminant(&a.command) == std::mem::discriminant(&expected)
                    )
                    .count(),
                1,
                "{expected:?} must be dispatched exactly once"
            );
        }
    }

    /// An unset binding registers nothing.
    #[test]
    fn an_unset_binding_registers_nothing() {
        let config = HotkeyConfig {
            command: Some("Super+Shift+G".to_string()),
            ..Default::default()
        };
        let actions = build_actions(&config, &[], &[]);
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0].command, Command::CommandMode));
    }

    /// One invalid spec must not take the others down with it.
    #[test]
    fn an_invalid_binding_is_skipped_not_fatal() {
        let config = HotkeyConfig {
            toggle: Some("Super+Shift+W".to_string()),
            speak: Some("NotAKey".to_string()),
            ..Default::default()
        };
        let actions = build_actions(&config, &[], &[]);
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0].command, Command::Toggle { .. }));
    }

    /// An agent's hotkey records a voice turn for that agent, and its
    /// `new_session_hotkey` one in a fresh session; one without a hotkey
    /// binds nothing.
    #[test]
    fn agent_hotkeys_dispatch_a_voice_turn() {
        use crate::agent::{Harness, Permissions};
        let agent = |name: &str, hotkey: Option<&str>| Agent {
            name: name.to_string(),
            hotkey: hotkey.map(str::to_string),
            new_session_hotkey: None,
            harness: Harness::Claude,
            dir: PathBuf::from("/proj"),
            permissions: Permissions::Auto,
            command: "claude".to_string(),
            args: Vec::new(),
            instruction: String::new(),
            feedback: crate::agent::progress::Feedback::Brief,
        };
        let mut jarvis = agent("jarvis", Some("Super+Shift+J"));
        jarvis.new_session_hotkey = Some("Super+Shift+N".to_string());
        let mut broken = agent("broken", Some("Super+Nope"));
        broken.new_session_hotkey = Some("Super+Nada".to_string());
        let mut only_new = agent("fresh", None);
        only_new.new_session_hotkey = Some("Super+Shift+F".to_string());
        let agents = [jarvis, agent("quiet", None), broken, only_new];
        let actions = build_actions(&HotkeyConfig::default(), &[], &agents);
        assert_eq!(actions.len(), 3);
        assert_eq!(actions[0].binding.trigger, Key::KEY_J);
        assert!(matches!(
            &actions[0].command,
            Command::Agent { action: AgentAction::Toggle, name: Some(n), text: None, new: false }
                if n == "jarvis"
        ));
        assert_eq!(actions[1].binding.trigger, Key::KEY_N);
        assert!(matches!(
            &actions[1].command,
            Command::Agent { action: AgentAction::Toggle, name: Some(n), text: None, new: true }
                if n == "jarvis"
        ));
        assert_eq!(actions[2].binding.trigger, Key::KEY_F);
        assert!(matches!(
            &actions[2].command,
            Command::Agent { action: AgentAction::Toggle, name: Some(n), new: true, .. }
                if n == "fresh"
        ));
    }

    /// `[hotkeys] hold` and `caps_lock_hold` are push-to-talk triggers, not
    /// actions; an invalid `hold` is skipped; a section that leaves out
    /// `hold_min_ms` gets 300 ms.
    #[test]
    fn hold_settings_build_the_push_to_talk_triggers() {
        let config: HotkeyConfig =
            toml::from_str("hold = \"MouseSide\"\ncaps_lock_hold = true\n").unwrap();
        assert_eq!(config.hold_min_ms, 300);
        assert_eq!(config.mouse_device, None);
        assert!(build_actions(&config, &[], &[]).is_empty());
        let hold = build_hold(&config);
        let triggers: Vec<(Key, bool)> = hold
            .triggers()
            .iter()
            .map(|t| (t.binding.trigger, t.caps_lock))
            .collect();
        assert_eq!(
            triggers,
            [(Key::BTN_SIDE, false), (Key::KEY_CAPSLOCK, true)]
        );

        for config in [
            HotkeyConfig::default(),
            HotkeyConfig {
                hold: Some("D".to_string()),
                ..Default::default()
            },
            HotkeyConfig {
                hold: Some(" ".to_string()),
                ..Default::default()
            },
        ] {
            assert!(build_hold(&config).is_empty(), "{:?}", config.hold);
        }
    }

    /// A device that goes away (unplugged mid-hold) releases the keys it
    /// held, unless another device still holds the same key: the hold ends
    /// instead of waiting for a release that never comes.
    #[tokio::test]
    async fn a_device_that_goes_away_releases_its_keys() {
        let config: HotkeyConfig = toml::from_str("hold = \"MouseSide\"\n").unwrap();
        let (event_tx, event_rx) = mpsc::channel(8);
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        tokio::spawn(dispatch(
            Vec::new(),
            build_hold(&config),
            None,
            event_rx,
            cmd_tx,
        ));
        let press = |device, down| Input::Key {
            device,
            key: Key::BTN_SIDE,
            down,
            time: SystemTime::now(),
        };
        let mut next = || {
            let cmd = cmd_rx.try_recv();
            match cmd {
                Ok(Command::Hold { action }) => Some(action),
                _ => None,
            }
        };
        let settle = || tokio::time::sleep(Duration::from_millis(20));

        for input in [press(0, true), press(1, true), press(0, false)] {
            event_tx.send(input).await.unwrap();
        }
        settle().await;
        // Held on device 1 still: started, not ended.
        assert_eq!(next(), Some(HoldAction::Start));
        assert_eq!(next(), None);

        event_tx.send(Input::Gone(1)).await.unwrap();
        settle().await;
        assert_eq!(next(), Some(HoldAction::Cancel));
        assert_eq!(next(), None);
    }

    /// The mouse filter matches part of the name, any case; none matches all.
    #[test]
    fn mouse_device_matches_part_of_the_name_in_any_case() {
        let name = "Logitech Wireless Mouse";
        assert!(name_matches(name, None));
        assert!(name_matches(name, Some("logitech")));
        assert!(name_matches(name, Some("wireless mouse")));
        assert!(!name_matches(name, Some("razer")));
    }

    fn key_set(keys: &[Key]) -> evdev::AttributeSet<Key> {
        let mut set = evdev::AttributeSet::new();
        for &k in keys {
            set.insert(k);
        }
        set
    }

    /// Every modifier counts, on either side of the keyboard.
    #[test]
    fn any_modifier_down_sees_left_and_right_modifiers() {
        for &k in &MODIFIER_KEYS {
            assert!(any_modifier_down(&key_set(&[k])), "{k:?} is a modifier");
        }
        assert!(any_modifier_down(&key_set(&[
            Key::KEY_W,
            Key::KEY_RIGHTALT
        ])));
    }

    /// Ordinary keys, and no keys at all, are not a held modifier.
    #[test]
    fn any_modifier_down_ignores_non_modifiers_and_empty() {
        assert!(!any_modifier_down(&key_set(&[])));
        assert!(!any_modifier_down(&key_set(&[
            Key::KEY_W,
            Key::KEY_A,
            Key::KEY_CAPSLOCK,
            Key::KEY_SPACE,
        ])));
    }

    fn node(path: &str, ino: u64) -> NodeId {
        (PathBuf::from(path), ino)
    }

    fn sorted(mut v: Vec<NodeId>) -> Vec<NodeId> {
        v.sort();
        v
    }

    /// Unchanged nodes need no work: nothing reopened, nothing dropped.
    #[test]
    fn diff_nodes_is_empty_when_nothing_changed() {
        let cached = [node("/dev/input/event0", 1), node("/dev/input/event1", 2)];
        let current: HashSet<NodeId> = cached.iter().cloned().collect();
        let (added, removed) = diff_nodes(cached.iter(), &current);
        assert!(added.is_empty() && removed.is_empty());
    }

    /// A plugged node is classified, an unplugged one dropped.
    #[test]
    fn diff_nodes_sees_hotplug_both_ways() {
        let cached = [node("/dev/input/event0", 1), node("/dev/input/event1", 2)];
        let current: HashSet<NodeId> = [node("/dev/input/event0", 1), node("/dev/input/event5", 9)]
            .into_iter()
            .collect();
        let (added, removed) = diff_nodes(cached.iter(), &current);
        assert_eq!(added, vec![node("/dev/input/event5", 9)]);
        assert_eq!(removed, vec![node("/dev/input/event1", 2)]);
    }

    /// A node number reused by a new device (new inode) is reclassified.
    #[test]
    fn diff_nodes_reclassifies_a_reused_node_number() {
        let cached = [node("/dev/input/event3", 7)];
        let current: HashSet<NodeId> = [node("/dev/input/event3", 8)].into_iter().collect();
        let (added, removed) = diff_nodes(cached.iter(), &current);
        assert_eq!(sorted(added), vec![node("/dev/input/event3", 8)]);
        assert_eq!(sorted(removed), vec![node("/dev/input/event3", 7)]);
    }

    #[test]
    fn is_event_node_only_matches_event_nodes() {
        assert!(is_event_node(Path::new("/dev/input/event12")));
        assert!(!is_event_node(Path::new("/dev/input/mice")));
        assert!(!is_event_node(Path::new("/dev/input/by-id")));
    }
}
