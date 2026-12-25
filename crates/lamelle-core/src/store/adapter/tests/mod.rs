//! The store adapter's tests, run against stores in memory
//! behind the engine's URLs.

mod ahead;
mod disk;
mod disk_tables;
mod faults;
mod hedge;
#[cfg(feature = "http")]
mod http;
mod merge_queued;
mod requests;
#[cfg(feature = "s3")]
mod s3;
#[cfg(any(feature = "http", feature = "s3"))]
mod server;
mod stream;
mod telemetry;
mod traces;
