# Project Instructions

* No backward compatibility for any changes *

## After Code Changes

After making any code updates, always run:

1. `cargo clippy` - Check for lints and common mistakes
2. `cargo test` - Run the test suite

Fix any issues found before considering the task complete.

- Rust is kept as `cargo fmt` formats it under `rustfmt.toml`, and CI checks it. A `cargo fmt` reformat alone needs neither step above.
