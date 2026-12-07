//! The thread bounds of the browser: everything runs on the thread of its event loop, so
//! blobs, directories and their futures need not be `Send`.

#[cfg(target_arch = "wasm32")]
mod bounds {
    use std::pin::Pin;

    /// `Send` on native targets; nothing in a browser, where everything runs on one thread.
    pub trait MaybeSend {}
    impl<T: ?Sized> MaybeSend for T {}

    /// `Sync` on native targets; nothing in a browser.
    pub trait MaybeSync {}
    impl<T: ?Sized> MaybeSync for T {}

    /// A boxed future, not `Send` in a browser. Two aliases chosen by target, because a trait
    /// object accepts only auto traits as extra bounds.
    pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;
}

#[cfg(target_arch = "wasm32")]
pub use bounds::*;
