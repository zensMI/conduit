---
project: rust-service
skills:
  - rust-pro
  - rust-async-patterns
  - rust-testing-patterns
mcps:
  - git
  - filesystem
  - github
boost_tags:
  - rust
  - cargo
  - tokio
  - cli
extra_skills_paths: []
strict: false
---

# Rust Project Link

This repository uses Rust (`Cargo.toml` / `Cargo.lock`).

## Engineering Conventions

- Run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` before finalizing changes.
- Prefer explicit error propagation (`anyhow::Context` or `thiserror`) over `.unwrap()` / `.expect()` in production code.
- Keep async functions cancellation-safe and avoid holding `std::sync::Mutex` guards across `.await` points.
- Verify public API contracts and unit tests whenever modifying shared library crates.
