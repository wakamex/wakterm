//! What a person types into an agent's pane while Wakterm delivers a message
//! there.
//!
//! A message is written into the input box and submitted a moment later. Keys
//! pressed in between would join it, change it or submit it early, so they
//! are kept from just before the message is written until it has left the
//! box, and then reach the box in order. Ctrl-C and Escape are not kept,
//! since they stop the agent. Neither are keys pressed while a dialog has
//! replaced the box, which are meant for the dialog; keys kept before it
//! opened wait for the box, so that they cannot answer it.

use crate::pane::{Pane, PaneId};
use crate::Mux;
use parking_lot::Mutex;
use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wakterm_term::{KeyCode, KeyModifiers};

const POLL: Duration = Duration::from_millis(50);
/// The time between looks at a dialog that kept keys wait for.
const DIALOG_POLL: Duration = Duration::from_millis(250);
/// How long an agent has to show what a person typed just before a message,
/// so that the message is not written beside it.
const SETTLE: Duration = Duration::from_millis(400);
/// How long keys that are not kept, such as Escape held down, can put a
/// message off.
const LONGEST_SETTLE: Duration = Duration::from_secs(3);
/// How long a submitted message that is not seen in the input box keeps a
/// person's keys back.
const SUBMITTED_LIMIT: Duration = Duration::from_secs(5);
/// How long a message still in the box does, once nothing else follows
/// whether the agent took it.
const LONGEST: Duration = Duration::from_secs(30);
/// The pause around a kept Enter. Agents take an Enter that arrives with
/// text for part of a paste.
const ENTER_PAUSE: Duration = Duration::from_millis(200);
/// How long a new message waits for the keys kept during the last one.
const HANDOVER: Duration = Duration::from_secs(5);

/// One thing a person sends to a pane.
#[derive(Clone, Debug, PartialEq)]
pub enum Typed {
    Down(KeyCode, KeyModifiers),
    Up(KeyCode, KeyModifiers),
    Paste(String),
    /// Bytes for the program as they are, such as keys a client encoded.
    Bytes(Vec<u8>),
}

impl Typed {
    /// Whether this is Ctrl-C or Escape, alone.
    fn stops(&self) -> bool {
        match self {
            Self::Down(key, mods) | Self::Up(key, mods) => match key {
                KeyCode::Escape | KeyCode::Char('\u{1b}') => mods.is_empty(),
                KeyCode::Char('c') | KeyCode::Char('C') => *mods == KeyModifiers::CTRL,
                KeyCode::Char('\u{3}') => true,
                _ => false,
            },
            Self::Paste(_) => false,
            Self::Bytes(bytes) => {
                matches!(bytes.as_slice(), b"\x03" | b"\x1b")
                    || kitty_key(bytes)
                        .is_some_and(|(key, mods)| matches!((key, mods), (27, 1) | (99, 5)))
            }
        }
    }

    fn is_enter(&self) -> bool {
        match self {
            Self::Down(key, _) => matches!(key, KeyCode::Enter | KeyCode::Char('\r')),
            Self::Up(..) | Self::Paste(_) => false,
            Self::Bytes(bytes) => {
                bytes == b"\r" || kitty_key(bytes).is_some_and(|(key, _)| key == 13)
            }
        }
    }

    fn send(self, pane: &Arc<dyn Pane>) -> anyhow::Result<()> {
        match self {
            Self::Down(key, mods) => pane.key_down(key, mods),
            Self::Up(key, mods) => pane.key_up(key, mods),
            Self::Paste(text) => pane.send_paste(&text),
            Self::Bytes(bytes) => Ok(pane.writer().write_all(&bytes)?),
        }
    }
}

/// The key and modifiers of one key in the kitty keyboard protocol, such as
/// `ESC [ 99 ; 5 u` for Ctrl-C. Modifiers are 1 when none is held.
fn kitty_key(bytes: &[u8]) -> Option<(u32, u32)> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut fields = text.strip_prefix("\x1b[")?.strip_suffix('u')?.split(';');
    // Alternate keys and the event type follow a colon.
    let mut number = |default: &'static str| {
        let field = fields.next().unwrap_or(default);
        field.split(':').next()?.parse::<u32>().ok()
    };
    Some((number("")?, number("1")?))
}

struct Hold {
    id: u64,
    /// The agent process the keys are meant for.
    incarnation: Option<String>,
    typed: VecDeque<Typed>,
    submitted_at: Option<Instant>,
    /// Whether the delivery is over for the sender, so that nothing but the
    /// box tells when the keys may follow.
    unattended: bool,
    /// Whether the kept keys may go to the input box.
    released: bool,
    /// How many looks in a row found the input box off the screen.
    off_screen: u32,
    /// Kept keys are being sent, which are not to be kept again.
    sending: bool,
    pause_until: Option<Instant>,
}

impl Hold {
    /// One look off the screen can be the middle of a redraw.
    fn dialog(&self) -> bool {
        self.off_screen > 1
    }

    /// The keys to send next: an Enter alone, or everything before one.
    fn next_batch(&mut self) -> Vec<Typed> {
        let before_enter = self.typed.iter().take_while(|typed| !typed.is_enter());
        let count = before_enter.count().max(1).min(self.typed.len());
        self.typed.drain(..count).collect()
    }
}

static HOLDS: Mutex<BTreeMap<PaneId, Hold>> = Mutex::new(BTreeMap::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static OWN: Cell<bool> = Cell::new(false);
}

/// Runs `press`, whose keys are Wakterm's own, such as those that answer a
/// dialog, and are never kept.
pub(crate) fn own<T>(press: impl FnOnce() -> T) -> T {
    let before = OWN.with(|own| own.replace(true));
    let result = press();
    OWN.with(|own| own.set(before));
    result
}

/// Keeps what a person typed into the pane while a message is delivered
/// there. Returns it when it is to be sent now.
pub(crate) fn keep(pane_id: PaneId, typed: Typed) -> Option<Typed> {
    if OWN.with(|own| own.get()) || typed.stops() {
        return Some(typed);
    }
    let mut holds = HOLDS.lock();
    match holds.get_mut(&pane_id) {
        Some(hold) if !hold.sending && !hold.dialog() => {
            hold.typed.push_back(typed);
            None
        }
        _ => Some(typed),
    }
}

/// Writes bytes a person typed to the pane's program, or keeps them.
pub fn write(pane: &Arc<dyn Pane>, bytes: &[u8]) -> anyhow::Result<()> {
    match keep(pane.pane_id(), Typed::Bytes(bytes.to_vec())) {
        Some(typed) => typed.send(pane),
        None => Ok(()),
    }
}

/// Whether keys kept from the pane wait for the message being delivered.
pub fn person_waits(pane_id: PaneId) -> bool {
    HOLDS
        .lock()
        .get(&pane_id)
        .is_some_and(|hold| !hold.typed.is_empty())
}

#[cfg(test)]
pub(crate) fn held_id(pane_id: PaneId) -> Option<u64> {
    HOLDS.lock().get(&pane_id).map(|hold| hold.id)
}

/// Keeps a person's keys until the delivery ends, whatever the input box
/// shows, as while a message is taken back out of it.
pub(crate) fn hold_until_delivered(pane_id: PaneId) {
    if let Some(hold) = HOLDS.lock().get_mut(&pane_id) {
        hold.submitted_at = None;
    }
}

/// Keeps a person's keys from an agent's input box. Dropping it lets them
/// through.
pub struct KeysHeld {
    pane_id: PaneId,
    id: u64,
}

impl KeysHeld {
    fn update(&self, update: impl FnOnce(&mut Hold)) {
        let mut holds = HOLDS.lock();
        let Some(hold) = holds
            .get_mut(&self.pane_id)
            .filter(|hold| hold.id == self.id)
        else {
            return;
        };
        update(hold);
        if hold.released && hold.typed.is_empty() {
            holds.remove(&self.pane_id);
        }
    }

    /// The message was submitted, so the keys are kept only until it has
    /// left the input box.
    pub fn submitted(&self) {
        self.update(|hold| hold.submitted_at = Some(Instant::now()));
    }

    /// Keeps the keys until a submitted message has left the input box,
    /// though its delivery is over for the sender.
    pub fn until_taken(self) {
        self.update(|hold| hold.unattended = true);
        std::mem::forget(self);
    }
}

impl Drop for KeysHeld {
    fn drop(&mut self) {
        self.update(|hold| hold.released = true);
    }
}

pub(crate) fn start(pane_id: PaneId, incarnation: Option<String>) -> Option<KeysHeld> {
    let mut holds = HOLDS.lock();
    if holds.contains_key(&pane_id) {
        return None;
    }
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    holds.insert(
        pane_id,
        Hold {
            id,
            incarnation,
            typed: VecDeque::new(),
            submitted_at: None,
            unattended: false,
            released: false,
            off_screen: 0,
            sending: false,
            pause_until: None,
        },
    );
    Some(KeysHeld { pane_id, id })
}

/// Starts keeping what a person types into the pane, and waits until the
/// agent had time to show what they typed just before.
pub async fn hold(pane_id: PaneId) -> Result<KeysHeld, String> {
    let deadline = Instant::now() + HANDOVER;
    let held = loop {
        if let Some(held) = start(pane_id, Mux::get().incarnation_in(pane_id)) {
            break held;
        }
        if Instant::now() >= deadline {
            return Err("keys typed during an earlier message are still being sent".to_string());
        }
        smol::Timer::after(POLL).await;
    };
    let id = held.id;
    promise::spawn::spawn_into_main_thread(async move {
        while let Some(pause) = step(pane_id, id) {
            smol::Timer::after(pause).await;
        }
    })
    .detach();
    let settled_by = Instant::now() + LONGEST_SETTLE;
    while Mux::get().agent_input_within(pane_id, SETTLE) && Instant::now() < settled_by {
        smol::Timer::after(POLL).await;
    }
    Ok(held)
}

/// Looks at the pane, ends the hold or sends kept keys when it is time, and
/// returns how long to wait until the next look, or None once it is over.
pub(crate) fn step(pane_id: PaneId, id: u64) -> Option<Duration> {
    let mux = Mux::try_get()?;
    let incarnation = mux.incarnation_in(pane_id);
    let on_screen = mux.input_box_on_screen(pane_id);
    let in_box = mux.typed_prompt_in_box(pane_id);
    let left_box = !in_box && mux.typed_prompt_left_box(pane_id);
    let batch = {
        let mut holds = HOLDS.lock();
        let hold = holds.get_mut(&pane_id).filter(|hold| hold.id == id)?;
        if hold.incarnation != incarnation {
            // They could run as a command in the shell the agent left.
            if !hold.typed.is_empty() {
                log::warn!(
                    "dropped {} keys or pastes typed into pane {pane_id} during a message, since \
                     its agent is gone",
                    hold.typed.len()
                );
            }
            holds.remove(&pane_id);
            return None;
        }
        hold.off_screen = if on_screen { 0 } else { hold.off_screen + 1 };
        if let Some(submitted) = hold.submitted_at.map(|at| at.elapsed()) {
            hold.released |= left_box
                || (submitted >= SUBMITTED_LIMIT && !in_box)
                || (submitted >= LONGEST && hold.unattended);
        }
        if !hold.released {
            return Some(POLL);
        }
        if hold.typed.is_empty() {
            holds.remove(&pane_id);
            return None;
        }
        if !on_screen {
            return Some(if hold.dialog() { DIALOG_POLL } else { POLL });
        }
        if let Some(left) = hold
            .pause_until
            .and_then(|until| until.checked_duration_since(Instant::now()))
        {
            return Some(left);
        }
        hold.sending = true;
        hold.pause_until = Some(Instant::now() + ENTER_PAUSE);
        hold.next_batch()
    };
    match mux.get_pane(pane_id) {
        Some(pane) => {
            for typed in batch {
                if let Err(err) = typed.send(&pane) {
                    log::warn!("sending keys kept from pane {pane_id}: {err:#}");
                }
            }
        }
        None => log::warn!("pane {pane_id} closed with kept keys"),
    }
    if let Some(hold) = HOLDS.lock().get_mut(&pane_id) {
        hold.sending = false;
    }
    Some(POLL)
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn ctrl_c_and_escape_are_told_from_other_keys_however_they_are_sent() {
        let down = |key, mods| Typed::Down(key, mods).stops();
        assert!(down(KeyCode::Char('c'), KeyModifiers::CTRL));
        assert!(down(KeyCode::Escape, KeyModifiers::NONE));
        assert!(!down(KeyCode::Char('c'), KeyModifiers::NONE));
        assert!(!down(KeyCode::Char('u'), KeyModifiers::CTRL));
        assert!(!down(KeyCode::UpArrow, KeyModifiers::NONE));
        let bytes = |bytes: &str| Typed::Bytes(bytes.as_bytes().to_vec());
        for text in ["\x03", "\x1b", "\x1b[99;5u", "\x1b[27u", "\x1b[27;1:3u"] {
            assert!(bytes(text).stops(), "{text:?}");
        }
        for text in ["c", "\x1b[A", "\x1b[99u", "\x1b[27;2u", "\x1b\x1b", "\r"] {
            assert!(!bytes(text).stops(), "{text:?}");
        }
        for text in ["\r", "\x1b[13u", "\x1b[13;2u"] {
            assert!(bytes(text).is_enter(), "{text:?}");
        }
        assert!(!bytes("go\r").is_enter());
    }
}
