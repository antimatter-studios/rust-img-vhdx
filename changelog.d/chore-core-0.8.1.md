### Changed

- **Breaking:** Upgraded to rust-fs-core 0.8.1. Rust callers that pass block devices or use the salvage traits must use rust-fs-core 0.8. The VHDX C API uses core's device handles through its opt-in `ffi` feature.
