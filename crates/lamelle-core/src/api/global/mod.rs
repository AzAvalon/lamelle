//! The default engine of [`Slide::open`](crate::Slide::open): a static on native targets, one
//! per thread in a browser (a worker), where nothing is shared between threads.

mod browser;
mod native;
