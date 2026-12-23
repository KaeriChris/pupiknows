//! Begrenzte Plätze für teure Anfragen: insgesamt und je Konto, damit ein
//! einzelnes Konto nicht alle anderen aufhält.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit};

/// Eine Sorte Plätze.
#[derive(Debug)]
pub struct Slots {
    total: Semaphore,
    per_user: usize,
    users: Mutex<Option<HashMap<i64, Arc<Semaphore>>>>,
}

/// Belegter Platz; wird beim Verwerfen frei.
#[derive(Debug)]
pub struct Slot {
    _user: OwnedSemaphorePermit,
    _total: SemaphorePermit<'static>,
}

impl Slots {
    /// Höchstens `total` Plätze, davon `per_user` je Konto.
    pub const fn new(total: usize, per_user: usize) -> Self {
        Self {
            total: Semaphore::const_new(total),
            per_user,
            users: Mutex::new(None),
        }
    }

    /// Wartet auf einen Platz: erst auf den des Kontos, dann auf einen
    /// allgemeinen. Wer sein Kontingent ausschöpft, hält so nur sich selbst
    /// auf. `None`, wenn nach `wait` keiner frei ist.
    pub async fn take(&'static self, user: i64, wait: Duration) -> Option<Slot> {
        tokio::time::timeout(wait, self.wait_for(user)).await.ok()?
    }

    async fn wait_for(&'static self, user: i64) -> Option<Slot> {
        let own = {
            let mut guard = self.users.lock().unwrap_or_else(PoisonError::into_inner);
            let map = guard.get_or_insert_default();
            // Konten ohne laufende oder wartende Anfragen vergessen.
            map.retain(|_, s| Arc::strong_count(s) > 1);
            map.entry(user)
                .or_insert_with(|| Arc::new(Semaphore::new(self.per_user)))
                .clone()
        };
        let user = own.acquire_owned().await.ok()?;
        let total = self.total.acquire().await.ok()?;
        Some(Slot {
            _user: user,
            _total: total,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_account_leaves_room_for_others() {
        static S: Slots = Slots::new(3, 2);
        let short = Duration::from_millis(30);
        let a = S.take(1, short).await.unwrap();
        let _b = S.take(1, short).await.unwrap();
        assert!(S.take(1, short).await.is_none(), "Kontingent voll");
        let _c = S.take(2, short).await.unwrap();
        assert!(S.take(3, short).await.is_none(), "insgesamt voll");
        drop(a);
        assert!(S.take(3, short).await.is_some());
    }
}
