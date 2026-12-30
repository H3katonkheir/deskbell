//! Keeps an agent's mouse and keyboard actions in the order it sent them,
//! although every message is handled on its own thread.

use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

#[derive(Default)]
pub struct Turns {
    line: Mutex<Line>,
    changed: Condvar,
}

#[derive(Default)]
struct Line {
    next: u64,
    /// Turns not finished yet, with the JSON-RPC id of their message.
    active: BTreeMap<u64, Value>,
}

/// A place in the line, given up when dropped.
pub struct Turn {
    turns: Arc<Turns>,
    number: u64,
}

impl Turns {
    fn lock(&self) -> MutexGuard<'_, Line> {
        self.line.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Join the end of the line. Call this in the order messages arrive.
    pub fn take(self: &Arc<Self>, id: &Value) -> Turn {
        let mut line = self.lock();
        let number = line.next;
        line.next += 1;
        line.active.insert(number, id.clone());
        Turn {
            turns: self.clone(),
            number,
        }
    }

    /// The client gave up on this message: nothing needs to wait for it.
    pub fn cancel(&self, id: &Value) {
        self.lock().active.retain(|_, i| i != id);
        self.changed.notify_all();
    }
}

impl Turn {
    /// Block until everything ahead has finished. False if this turn was
    /// cancelled in the meantime.
    pub fn wait(&self) -> bool {
        let mut line = self.turns.lock();
        loop {
            if !line.active.contains_key(&self.number) {
                return false;
            }
            if line.active.range(..self.number).next().is_none() {
                return true;
            }
            line = self
                .turns
                .changed
                .wait(line)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.turns.lock().active.remove(&self.number);
        self.turns.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn turns_run_in_the_order_they_were_taken() {
        let turns = Arc::new(Turns::default());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let threads: Vec<_> = (0..20)
            .map(|i| {
                let (turn, seen) = (turns.take(&json!(i)), seen.clone());
                thread::spawn(move || {
                    // Later turns get to `wait` first.
                    thread::sleep(Duration::from_millis(20 - i));
                    assert!(turn.wait());
                    seen.lock().unwrap().push(i);
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(*seen.lock().unwrap(), (0..20).collect::<Vec<_>>());
    }

    #[test]
    fn cancelling_a_turn_lets_the_next_one_go() {
        let turns = Arc::new(Turns::default());
        let first = turns.take(&json!(1));
        let second = turns.take(&json!("two"));
        let third = turns.take(&json!(3));
        turns.cancel(&json!("two"));
        assert!(!second.wait());
        turns.cancel(&json!(1)); // still running, but no longer waited for
        assert!(third.wait());
        drop(first);
    }
}
