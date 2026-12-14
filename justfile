set positional-arguments

# List development recipes.
default:
    @just --list

# Build every crate.
build *args:
    cargo build --workspace "$@"

# Run the tests, including Rustdoc examples.
test *args:
    cargo test --workspace "$@"

# Exercise a real read-only mount of a disposable image (requires /dev/fuse).
[linux]
test-mount:
    cargo test -p btrfs-fuse --test mount -- --ignored

# Build the workspace API reference.
doc:
    cargo doc --workspace --no-deps

# Format Rust and development tools.
fmt:
    cargo fmt --all
    just --fmt
    nixfmt nix/flake.nix

# Check formatting without changing files.
fmt-check:
    cargo fmt --all -- --check
    just --fmt --check
    nixfmt --check nix/flake.nix

# Lint every target.
lint:
    cargo clippy --workspace --all-targets -- -D warnings

# Run all unprivileged checks.
check: fmt-check lint test doc
