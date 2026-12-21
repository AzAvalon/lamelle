//! The thread bounds of native targets: blobs, directories and their futures are `Send`, so
//! that work moves between threads.

#[cfg(not(target_arch = "wasm32"))]
mod bounds {
    use std::pin::Pin;

    /// `Send` on native targets; nothing in a browser, where everything runs on one thread.
    pub trait MaybeSend: Send {}
    impl<T: Send + ?Sized> MaybeSend for T {}

    /// `Sync` on native targets; nothing in a browser.
    pub trait MaybeSync: Sync {}
    impl<T: Sync + ?Sized> MaybeSync for T {}

    /// A boxed future, `Send` on native targets. Two aliases chosen by target, because a trait
    /// object accepts only auto traits as extra bounds.
    pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
}

#[cfg(not(target_arch = "wasm32"))]
pub use bounds::*;
