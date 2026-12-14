# btrfs-driver

Before editing a file, read every `AGENTS.md` on the path from the repository root to its directory.

Keep shared rules here. Add a nested `AGENTS.md` only when a directory has its own cross-file conventions or constraints. Link it from its parent rather than repeating its rules. Keep details specific to one function or file next to the code.

## Development

- Enter `nix develop path:./nix` or use direnv. Run `just fmt` after edits and `just check` before committing. `cargo test --workspace` includes the Rustdoc examples.
- Keep dependency versions in `[workspace.dependencies]`. Inherit them and the workspace lints in each crate.

## Interfaces

- Read [the architecture](docs/ARCHITECTURE.md) before adding a layer. Identify its caller, what the caller can rely on, and what an alternative implementation can change.
- Keep platform types, callback lifetimes, native errors, FFI and OS conditionals in adapters. Implement filesystem semantics once. Give every replaceable service a documented contract and run the same conformance tests against each implementation.
- Use distinct types for distinct address spaces, identities and units. Treat disk bytes as untrusted. Reject unsupported writes before changing any device.
- Extend `btrfs-diskformat` for on-disk layouts and format constants. Respect its clean-room rules: use published specifications and observations from test images, not Linux Btrfs source.
- Keep default tests unprivileged. Use disposable images, never real disks, for integration tests. Gate platform modules, tests and dependencies on their target OS. Keep native mount tests opt-in (`just test-mount`). Add shared filesystem expectations in `crates/btrfs-conformance`; see [native validation](docs/VALIDATION.md).
- Update the [feature table](README.md#btrfs-feature-status) when support changes. Distinguish cross-checks from native mount tests.

## Rust

- Prefer trait implementations, then inherent methods, over free functions. Use typed library errors and translate them at the boundary. No panicking `unwrap` or `expect` outside tests, examples and obvious static initialization.
- Justify individual Clippy exceptions. Do not use blanket allows.
- Put unit tests in a trailing `#[cfg(test)] mod tests` and integration tests in the crate's `tests/` directory. Test observable behavior, not implementation details.

## Documentation

- Write Markdown and doc comments in the style of the Rust standard library. State the current contract in the present tense. Use the imperative for instructions. Keep decision history, personal preferences, and comparisons with other projects out of documentation; record rationale for changes in commits.
- Document every `pub` and `pub(crate)` item and significant private interface. Describe what callers can rely on: units, ownership, preconditions, errors, and edge cases. Use intra-doc links. Omit anything the signature already states.
- Give common operations runnable `# Examples` covering ordinary use and meaningful boundaries or failures. Hide incidental setup. Use `# Errors`, `# Panics`, and `# Safety` where applicable.
- Use ordinary comments for non-obvious constraints and the failures they prevent.
