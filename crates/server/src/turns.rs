//! Turns by key: one holder of a key's turn at a time, holders of other keys beside it.

use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Mutex, Weak},
};

use tokio::sync::OwnedMutexGuard;

/// Whose turn each key is: a turn is held here only while someone holds or awaits it.
pub(crate) struct Turns<K>(Mutex<HashMap<K, Weak<tokio::sync::Mutex<()>>>>);

impl<K> Default for Turns<K> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<K: Clone + Eq + Hash> Turns<K> {
    /// The turn of `key`, once the holders before have let it go.
    pub(crate) async fn turn(&self, key: &K) -> OwnedMutexGuard<()> {
        let turn = {
            let mut turns = self.0.lock().unwrap();
            turns.retain(|_, turn| turn.strong_count() > 0);
            let held = turns.get(key).and_then(Weak::upgrade);
            held.unwrap_or_else(|| {
                let turn = Arc::default();
                turns.insert(key.clone(), Arc::downgrade(&turn));
                turn
            })
        };
        turn.lock_owned().await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// How many hold or await `key`'s turn of `turns`.
    pub(crate) fn holders<K: Eq + Hash>(turns: &Turns<K>, key: &K) -> usize {
        let turns = turns.0.lock().unwrap();
        turns.get(key).map_or(0, Weak::strong_count)
    }
}
