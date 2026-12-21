//! Where the futures of a read run when nobody waits on them.

use crate::core::io::BoxFut;

/// Starts futures that nobody awaits: the producers of a read and the opens of slides. The
/// public API supplies it; the core picks the lane from the slide.
pub trait Spawn: Send + Sync {
    /// For futures that only await: producers of store-backed slides.
    fn spawn(&self, fut: BoxFut<'static, ()>);
    /// For futures that may block their thread: producers and opens of local slides.
    fn spawn_blocking(&self, fut: BoxFut<'static, ()>);
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex},
        thread,
    };

    use super::*;
    use crate::core::task::block_on;

    /// A spawner with one thread per future, counting each lane.
    #[derive(Default)]
    struct Threads {
        lanes: Mutex<Vec<&'static str>>,
        handles: Mutex<Vec<thread::JoinHandle<()>>>,
    }

    impl Threads {
        fn start(&self, lane: &'static str, fut: BoxFut<'static, ()>) {
            self.lanes.lock().unwrap().push(lane);
            let h = thread::spawn(move || block_on(fut));
            self.handles.lock().unwrap().push(h);
        }
    }

    impl Spawn for Threads {
        fn spawn(&self, fut: BoxFut<'static, ()>) {
            self.start("spawn", fut);
        }

        fn spawn_blocking(&self, fut: BoxFut<'static, ()>) {
            self.start("blocking", fut);
        }
    }

    /// A spawner is shared as `Arc<dyn Spawn>`; the futures it is given run to completion.
    #[test]
    fn spawned_futures_run() {
        let threads = Arc::new(Threads::default());
        let spawner: Arc<dyn Spawn> = threads.clone();
        let out = Arc::new(Mutex::new(Vec::new()));
        for (i, blocking) in [(1, false), (2, true)] {
            let out = out.clone();
            let fut: BoxFut<'static, ()> = Box::pin(async move { out.lock().unwrap().push(i) });
            if blocking {
                spawner.spawn_blocking(fut);
            } else {
                spawner.spawn(fut);
            }
        }
        for h in threads.handles.lock().unwrap().drain(..) {
            h.join().unwrap();
        }
        let mut got = out.lock().unwrap().clone();
        got.sort_unstable();
        assert_eq!(got, [1, 2]);
        assert_eq!(*threads.lanes.lock().unwrap(), ["spawn", "blocking"]);
    }
}
