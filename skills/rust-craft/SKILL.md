---
name: rust-craft
description: Write minimal, idiomatic, zero-bloat Rust code with clean error handling and unit tests.
---

# Rust Craft

Follow these principles when writing or modifying Rust code:

1. **Minimalism first**: Prefer `std` over adding external crates unless a dependency eliminates substantial complexity.
2. **Explicit errors**: Return `Result<T, String>` or focused enums; never swallow errors silently.
3. **Surgical edits**: Inspect the file with `read_file` before calling `edit_file`. Change only what is needed.
4. **Verify**: Run `cargo test` and `cargo build` after every change via `bash`.
5. **No warnings**: Fix compiler warnings cleanly rather than scattering `#[allow(...)]`.
