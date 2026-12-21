# lamelle-core

Implementation of [Lamelle](https://crates.io/crates/lamelle), shared by its Rust
facade, Python and browser bindings, and internal tooling. Applications should
depend on `lamelle`. This crate is published so Cargo can resolve the facade's
exact-version dependency. Binding hooks, tuning and test interfaces are internal
and can change even in patch releases. Build workspace consumers from one revision.
