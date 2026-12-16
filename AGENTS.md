# btrfs-driver

Before editing a file, read every `AGENTS.md` on the path from the repository root to its directory.

Keep shared rules here. Add a nested `AGENTS.md` only when a directory has its own cross-file conventions or constraints. Link it from its parent rather than repeating its rules. Keep details specific to one function or file next to the code.

## Development

- Enter `nix develop path:./nix` or use direnv. Run `just fmt` after edits and `just check` before committing. `cargo test --workspace` includes the Rustdoc examples.
- Keep dependency versions in `[workspace.dependencies]`. Inherit them and the workspace lints in each crate.

## Interfaces

- Read [the architecture](docs/ARCHITECTURE.md) before adding a layer. Give each area that can evolve independently a narrow, documented interface. Design it around what callers need, not the first implementation's API. Use a trait for interchangeable behavior and a module or concrete type when encapsulation is enough.
- Separate policy from mechanism. Keep shared validation and filesystem semantics on the caller's side of a backend interface. Select implementations at the boundary, not at each call site. Keep platform types, callback lifetimes, native errors, FFI and OS conditionals in adapters.
- Specify ownership, units, concurrency, cancellation, failure and fallback behavior where relevant. Run the same contract tests against each implementation, and test policy independently with controlled inputs or a substitute backend.
- Use distinct types for distinct address spaces, identities and units. Treat disk bytes as untrusted. Reject unsupported writes before changing any device.
- Extend `btrfs-diskformat` for on-disk layouts and format constants. Respect its clean-room rules: use published specifications and observations from test images, not Linux Btrfs source.
- Keep default tests unprivileged. Use disposable images, never real disks, for integration tests. Gate platform modules, tests and dependencies on their target OS. Keep native mount tests opt-in (`just test-mount`). Add shared filesystem expectations in `crates/btrfs-conformance`; see [native validation](docs/VALIDATION.md).
- Update the [feature tracker](docs/FEATURES.md) and the summary in `README.md` when support changes. Distinguish cross-checks from native mount tests.

## Rust

- Prefer trait implementations, then inherent methods, over free functions. Use typed library errors and translate them at the boundary. No panicking `unwrap` or `expect` outside tests, examples and obvious static initialization.
- Justify individual Clippy exceptions. Do not use blanket allows.
- Put unit tests in a trailing `#[cfg(test)] mod tests` and integration tests in the crate's `tests/` directory. Test observable behavior, not implementation details.

## Documentation

- State the current contract in the present tense. Keep decision history, personal preferences, and comparisons with other projects out of documentation; record rationale for changes in commits.
- Write Markdown guides for a colleague reading them start to finish. Open with what the page covers and when to use it, lead with the common task, and move rare edge cases later. Keep paragraphs short, put options and conditions in lists or tables, and address the reader as "you". Use GitHub alerts (`> [!WARNING]`) sparingly, for data-loss and safety. Use emoji only as status markers in the tables of `README.md` and `docs/FEATURES.md`, never in headings or prose. Describe behavior plainly, without promotional language. Link every new page from the README's documentation index.
- Write doc comments in the style of the Rust standard library.
- Document every `pub` and `pub(crate)` item and significant private interface. Describe what callers can rely on: units, ownership, preconditions, errors, and edge cases. Use intra-doc links. Omit anything the signature already states.
- Give common operations runnable `# Examples` covering ordinary use and meaningful boundaries or failures. Hide incidental setup. Use `# Errors`, `# Panics`, and `# Safety` where applicable.
- Use ordinary comments for non-obvious constraints and the failures they prevent.
