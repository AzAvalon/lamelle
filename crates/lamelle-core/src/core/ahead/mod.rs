//! What a scan reads next, and how much of it to prepare.
//!
//! Two parts that know little of each other. The `predictor` says which windows come next: it
//! sees every window read of one slide, recognises the reads that walk a level line by line
//! (`walk`), and names the windows after them, as many as the reads need (`depth`). The
//! `ledger` says when each run of windows may fetch its bytes and be decoded, and bounds what
//! is fetched for nothing: it knows no line, no level and no order but the one the runs were given in.
//!
//! Both are plain state machines. They do no I/O, read no clock and take no lock; the executor
//! prepares the windows and says when they are ready.

pub(crate) mod depth;
pub(crate) mod ledger;
pub(crate) mod predictor;
#[cfg(test)]
mod sim;
mod walk;
