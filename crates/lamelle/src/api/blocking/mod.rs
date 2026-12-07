//! The blocking API: each call runs its future to completion on the calling thread. Native
//! targets only: a browser's thread must never wait.

mod native;
