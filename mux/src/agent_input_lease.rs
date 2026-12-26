//! One prompt at a time into each agent's input box.
//!
//! The box is shared: two senders that check it at the same moment both find
//! it empty, both type, and the agent takes both texts as one input. Each
//! sender holds the pane's lease from its check until its prompt is
//! submitted and recorded, and others wait for it.

use crate::pane::PaneId;
use parking_lot::Mutex;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

/// How long a sender waits for another's prompt before it is told the box
/// is busy, which senders retry.
const ACQUIRE_WAIT: Duration = Duration::from_secs(20);

static HELD: Mutex<BTreeSet<PaneId>> = Mutex::new(BTreeSet::new());

/// A lease, held until dropped.
pub struct Held(PaneId);

impl Drop for Held {
    fn drop(&mut self) {
        HELD.lock().remove(&self.0);
    }
}

fn try_hold(pane_id: PaneId) -> Option<Held> {
    let free = HELD.lock().insert(pane_id);
    // Built only when taken, since dropping one frees the pane.
    free.then(|| Held(pane_id))
}

/// Whether a prompt is being delivered to the pane.
pub(crate) fn is_held(pane_id: PaneId) -> bool {
    HELD.lock().contains(&pane_id)
}

/// Takes the lease on `pane_id`, waiting while another sender holds it.
pub async fn hold(pane_id: PaneId) -> Result<Held, String> {
    let started = Instant::now();
    loop {
        if let Some(held) = try_hold(pane_id) {
            return Ok(held);
        }
        if started.elapsed() >= ACQUIRE_WAIT {
            return Err("another prompt is being written to this agent".to_string());
        }
        smol::Timer::after(Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn one_sender_writes_into_a_pane_at_a_time() {
        let pane = 7_000_001;
        let held = smol::block_on(hold(pane)).unwrap();
        assert!(try_hold(pane).is_none());
        assert!(try_hold(pane + 1).is_some());
        drop(held);
        assert!(try_hold(pane).is_some());
    }
}
