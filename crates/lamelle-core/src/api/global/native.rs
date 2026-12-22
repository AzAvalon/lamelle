//! The default engine of a native process.

#[cfg(not(target_arch = "wasm32"))]
mod global {
    use std::sync::{Mutex, OnceLock};

    use crate::{
        api::Engine,
        core::{error::Result as CoreResult, sync::lock},
    };

    /// The engine of [`Engine::global`]: the one static of the library that holds state.
    static GLOBAL: OnceLock<Engine> = OnceLock::new();

    /// Held while the default engine starts, so that one thread starts it and the others wait.
    static STARTING: Mutex<()> = Mutex::new(());

    impl Engine {
        /// The default engine, built with default settings on first use.
        ///
        /// # Panics
        ///
        /// The default engine cannot start its threads.
        pub fn global() -> &'static Engine {
            Engine::start_global().expect("the default engine starts its threads")
        }

        /// [`Engine::global`], with an error instead of a panic when the engine cannot start.
        /// The next call tries again.
        ///
        /// # Errors
        ///
        /// The default engine cannot start its threads.
        #[doc(hidden)]
        pub fn start_global() -> CoreResult<&'static Engine> {
            if let Some(engine) = GLOBAL.get() {
                return Ok(engine);
            }
            let _starting = lock(&STARTING);
            if let Some(engine) = GLOBAL.get() {
                return Ok(engine);
            }
            let engine = Engine::builder().build()?;
            // an engine set while this one started stays the default
            Ok(GLOBAL.get_or_init(|| engine))
        }

        /// The default engine, when it was made or set; never makes it.
        #[doc(hidden)]
        pub fn try_global() -> Option<&'static Engine> {
            GLOBAL.get()
        }

        /// Makes `engine` the default.
        ///
        /// # Errors
        ///
        /// `engine` back, once the default has been used or set.
        pub fn set_global(engine: Engine) -> Result<(), Engine> {
            GLOBAL.set(engine)
        }
    }
}
