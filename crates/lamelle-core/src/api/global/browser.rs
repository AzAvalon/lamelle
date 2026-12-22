//! The default engine of a browser thread (a worker): set by the binding, which gives it its
//! spawner. Nothing is shared between threads in a browser.

#[cfg(target_arch = "wasm32")]
mod global {
    use std::cell::OnceCell;

    use crate::{api::Engine, core::error::Result as CoreResult};

    thread_local! {
        /// The engine of [`Engine::global`] on this thread, kept for the thread's life.
        static GLOBAL: OnceCell<&'static Engine> = const { OnceCell::new() };
    }

    impl Engine {
        /// The default engine of this thread.
        ///
        /// # Panics
        ///
        /// The binding has not set one: a browser engine needs the binding's spawner.
        pub fn global() -> &'static Engine {
            Engine::start_global().expect("the binding sets the default engine of a browser thread")
        }

        /// [`Engine::global`], with an error instead of a panic when the engine cannot start.
        ///
        /// # Errors
        ///
        /// The binding has not set one: a browser engine needs the binding's spawner.
        #[doc(hidden)]
        pub fn start_global() -> CoreResult<&'static Engine> {
            if let Some(engine) = Engine::try_global() {
                return Ok(engine);
            }
            let engine = Engine::builder().build()?;
            Ok(GLOBAL.with(|g| *g.get_or_init(|| Box::leak(Box::new(engine)))))
        }

        /// The default engine of this thread, when the binding set it; never makes it.
        #[doc(hidden)]
        pub fn try_global() -> Option<&'static Engine> {
            GLOBAL.with(|g| g.get().copied())
        }

        /// Makes `engine` the default of this thread; kept for the thread's life.
        ///
        /// # Errors
        ///
        /// `engine` back, once the default has been used or set.
        pub fn set_global(engine: Engine) -> Result<(), Engine> {
            GLOBAL.with(|g| {
                if g.get().is_some() {
                    return Err(engine);
                }
                let leaked: &'static Engine = Box::leak(Box::new(engine));
                // set once: the check above holds on this thread
                let _ = g.set(leaked);
                Ok(())
            })
        }
    }
}
