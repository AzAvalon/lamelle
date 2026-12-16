//! The default engine of a native process.

#[cfg(not(target_arch = "wasm32"))]
mod global {
    use std::sync::OnceLock;

    use crate::api::Engine;

    /// The engine of [`Engine::global`]: the one static of the library that holds state.
    static GLOBAL: OnceLock<Engine> = OnceLock::new();

    impl Engine {
        /// The default engine, built with default settings on first use.
        ///
        /// # Panics
        ///
        /// The default engine cannot start its threads.
        pub fn global() -> &'static Engine {
            GLOBAL.get_or_init(|| {
                Engine::builder()
                    .build()
                    .expect("the default engine starts its threads")
            })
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
