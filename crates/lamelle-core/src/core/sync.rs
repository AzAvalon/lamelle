//! Locks that outlive a panic.

use std::sync::{Mutex, MutexGuard, PoisonError};

/// `m` locked, also once a thread panicked holding it. What the library's locks guard (caches,
/// queues, pools of buffers) is whole at every point a panic can happen; a poisoned lock would
/// instead make every later read panic, a decoder bug reached by one slide taking down all
/// reads of the engine.
pub(crate) fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_outlive_a_panic_holding_them() {
        let m = Mutex::new(1);
        let _ = std::thread::scope(|s| {
            s.spawn(|| {
                let _g = lock(&m);
                panic!("a decoder bug");
            })
            .join()
        });
        assert!(m.is_poisoned());
        *lock(&m) += 1;
        assert_eq!(*lock(&m), 2);
    }
}
