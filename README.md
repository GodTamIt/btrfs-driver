# btrfs-driver

The goal is a feature-complete, read/write Btrfs driver for macOS, Windows and
Linux. The three platforms share one Rust filesystem implementation.

**Status:** The shared crate can locate candidate superblocks on a device. It
can't validate a filesystem, mount it or write to it yet.

- **macOS:** Use Apple's [FSKit]. We want `FSFileSystem` for multi-device
  filesystems. For now, only `FSUnaryFileSystem` is available. Its single-resource
  constraint belongs in the adapter, not in the filesystem model.
- **Windows:** A first-class target alongside macOS. The choice of host framework
  is open.
- **Linux:** Lower priority for delivery, but the easiest place to compare
  disposable images against `btrfs-progs` and the native driver.

[Architecture](docs/ARCHITECTURE.md) describes the boundaries between filesystem
operations, storage and the host. [btrfs-diskformat] owns the on-disk types. As the
driver encounters missing layouts or accessors, add them there rather than
creating a second description of the format here.

## Development

From a worktree on Linux or Apple silicon macOS:

```sh
nix develop path:./nix    # or use direnv with the checked-in .envrc
just check                # formatting, Clippy, tests, doctests and API docs
just doc                  # target/doc/btrfs_driver/index.html
```

The explicit `path:` avoids asking Nix's libgit2 to open a SHA-256 repository.
The flake lives in `nix/` so Nix doesn't copy build artifacts into the store.

Without Nix, use the Rust toolchain in [nix/rust-toolchain.toml](nix/rust-toolchain.toml)
and run `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings`.
The development shell uses nightly rustfmt for import grouping only.

To test changes to a local checkout of [btrfs-diskformat] without committing a
machine-specific dependency, run this from the worktree:

```sh
cargo test --workspace --config 'patch.crates-io.btrfs-diskformat.path="../../btrfs-diskformat"'
```

Cargo may update `Cargo.lock` for the patch. Keep the registry version in the
committed lockfile.

## Git worktrees

Use Git with SHA-256 support. The parent directory holds the bare clone; each
branch has a sibling worktree named after it. To clone an existing `main`:

```sh
mkdir btrfs-driver && cd btrfs-driver
git clone --bare git@github.com:GodTamIt/btrfs-driver.git .bare
printf 'gitdir: %s/.bare\n' "$PWD" > .git
git config remote.origin.fetch '+refs/heads/*:refs/remotes/origin/*'
git fetch origin
git worktree add main main
git branch --set-upstream-to=origin/main main
```

From `btrfs-driver/`, use `git worktree add -b my-change my-change main` for a
new branch. Run Cargo from `main/` or `my-change/`, not the bare parent.

[FSKit]: https://developer.apple.com/documentation/fskit
[btrfs-diskformat]: https://github.com/GodTamIt/btrfs-diskformat
