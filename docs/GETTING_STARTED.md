# Getting started

This page covers building, testing and validating btrfs-driver from source.
Most of it works on Linux or Apple silicon macOS. Windows builds have their own
[setup guide](../crates/btrfs-winfsp/README.md#build-and-run-on-windows-x64).

## Set up the dev shell

The Nix flake under `nix/` pins the Rust toolchain and every tool the tests use.
From a worktree:

```sh
nix develop path:./nix    # or let direnv load the checked-in .envrc
```

> [!TIP]
> Use `path:./nix` rather than `./nix` if your Nix's libgit2 lacks SHA-256
> support. This repository uses SHA-256 object IDs.

Every command is a [`just`](https://just.systems) recipe, and running `just`
with no arguments lists them all.

## Everyday commands

```sh
just fmt          # format; run it after every edit
just check        # formatting, Clippy, tests, doctests and API docs; run before committing
just doc          # build API docs into target/doc/btrfs_driver/index.html
```

`cargo test --workspace` also runs the Rustdoc examples. The dev shell uses
nightly rustfmt, but only for import grouping.

## Test against real images

The default tests are unprivileged and never touch a real disk. To go further,
start with the shared fixture images:

```sh
just fixtures             # Linux: generate target/fixtures
just check-images         # read target/fixtures through the Rust reader, no mount needed
just compat-images        # Linux: generate the 16-image compatibility set into target/compat
just check-compat         # read target/compat on any host
```

### Test on another platform

You don't need Linux to check the reader. Download the **`btrfs-fixtures`**
artifact from a trusted
[Native validation run](https://github.com/GodTamIt/btrfs-driver/actions/workflows/native.yml)
into `target/fixtures/`, or run `just fixtures` on a Linux machine and copy
the directory over. Then check the empty and populated images, with no mount
involved:

```sh
cargo run --locked -p btrfs-conformance -- check target/fixtures
```

The same suite checks names, file sizes, byte ranges and EOF, through the Rust
reader and through each native mount:

- **Read-only tests** require the image hashes to stay unchanged.
- **Writable tests** use disposable copies and reopen what they committed.

[Native validation](VALIDATION.md) walks through the prerequisites and mount
commands for each OS, and what CI checks.

## Opt-in suites

These need extra privileges, a specific host or a lot of time, so they never
run by default. Give each one a new, empty output directory.

| Command | What it does |
| --- | --- |
| `just test-mount` | Native mount tests on the current OS. See [native validation](VALIDATION.md#3-validate-a-native-mount). |
| `just test-block-write target/block-write` | FUSE writes to virtual block devices in a private Linux guest. |
| `just test-array-write target/array-write` | FUSE writes to arrays, then Linux remounts and scrubs them. |
| `just test-members target/members` | The Rust driver removes and rebuilds array members, then Linux checks and scrubs the sets. |
| `just test-send target/send` | The Rust driver and Linux exchange send streams on private virtual disks. |
| `just fuzz target/fuzz` | [Differential fuzzing](FUZZING.md) against Linux Btrfs. Needs x86_64 NixOS. |
| `just bench-mount target/bench` | Compares release FUSE with Linux Btrfs [in KVM](PERFORMANCE.md). |

CI runs the array, snapshot, emulated zoned and writable FUSE block tests, plus
all seven differential profiles.
[Read compatibility](READ_COMPATIBILITY.md) and
[array fixtures](ARRAY_FIXTURES.md) explain what those fixtures contain.

## Build without Nix

Install the toolchain pinned in [`nix/rust-toolchain.toml`](../nix/rust-toolchain.toml),
then run:

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

- Linux image tests need `mkfs.btrfs`.
- Windows builds need the tools listed in the
  [WinFsp guide](../crates/btrfs-winfsp/README.md#build-and-run-on-windows-x64).
- macOS builds need Xcode and a development team. See the
  [FSKit guide](../crates/btrfs-fskit/README.md#build-and-enable).

## Work on btrfs-diskformat alongside

The on-disk layouts live in [btrfs-diskformat](https://github.com/GodTamIt/btrfs-diskformat).
To test against a local checkout at `../../btrfs-diskformat`:

```sh
cargo test --workspace --config 'patch."https://github.com/GodTamIt/btrfs-diskformat".btrfs-diskformat.path="../../btrfs-diskformat"'
```

Cargo may update `Cargo.lock` for the patch. Don't commit that change: the
committed lockfile keeps the pinned Git source.
