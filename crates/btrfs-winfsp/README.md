# btrfs-winfsp

`btrfs-winfsp IMAGE MOUNTPOINT [SUBVOLUME_ID]` mounts a single-device Btrfs
image read-only on Windows. Omit the ID to mount the default subvolume or
supply a numeric ID such as `5` for the top-level subvolume. Use a disposable
image file, not a physical disk. Keep the image unchanged until you unmount it.

Lookup is case-sensitive. Directory listings exclude non-UTF-8 names, names
containing Win32 path or stream delimiters, wildcards, or control characters,
and names ending in a dot or space. Listings also omit symbolic links.
Resolving a path that contains a symbolic link returns `STATUS_NOT_SUPPORTED`;
the adapter neither follows the target nor exposes it as a file or reparse
point. Btrfs extended attributes are unavailable on this mount.

The adapter reports creation, access, modification, and change times in
100-nanosecond intervals, rounded down to the preceding tick and clamped
to the signed Windows time range. A missing creation time is reported as zero.

The adapter does not translate Unix permissions to Windows ACLs. Anyone with
access to the mount can read its contents. Available space is zero.

Each mount uses one Tokio runtime and configures WinFsp for up to 100 pending
requests. File reads fill WinFsp's buffers directly. The host waits for pending
callbacks to finish before it unmounts.

## Build and run on Windows x64

Install [WinFsp 2.1](https://winfsp.dev/), Rust for `x86_64-pc-windows-msvc`,
Visual Studio's C++ build tools with the Windows SDK, and LLVM with `libclang.dll`
for bindgen. In a Developer PowerShell at the workspace root, adjust these
installation paths if necessary:

```powershell
$env:LIBCLANG_PATH = "$env:ProgramFiles\LLVM\bin"
$env:Path = "${env:ProgramFiles(x86)}\WinFsp\bin;$env:Path"
cargo test -p btrfs-winfsp
cargo build -p btrfs-winfsp
```

The build uses the bundled import library and delay-loads `winfsp-x64.dll`.
Keep the WinFsp `bin` directory on `PATH` when running the executable. On other
operating systems the command exits with a diagnostic rather than mounting.

## Mount test

[Download the shared images](../../docs/VALIDATION.md#1-get-the-fixture-set)
into `target/fixtures/`. With `TEMP` on NTFS, run this from the workspace root:

```powershell
$env:BTRFS_FIXTURES = (Resolve-Path target/fixtures).Path
cargo test --locked -p btrfs-winfsp --test mount -- --ignored --nocapture
```

The test uses private directory mounts and verifies both images after unmount.

## Manual drive-letter mount

In a new scratch directory on Linux (or WSL) with `btrfs-progs`:

```sh
mkdir -p root/docs
printf 'WinFsp smoke\n' > root/docs/hello.txt
truncate -s 256M smoke.img empty.img
mkfs.btrfs -q -L smoke --rootdir root smoke.img
mkfs.btrfs -q empty.img
```

Copy both images to `C:\Temp` on Windows. Pick an **unused** drive letter and
run in the same PowerShell as the build:

```powershell
$before = (Get-FileHash C:\Temp\smoke.img).Hash
.\target\debug\btrfs-winfsp.exe C:\Temp\smoke.img X:
```

In a second PowerShell in the same session:

```powershell
Get-ChildItem X:\ -Recurse                      # docs and docs\hello.txt
Get-Content X:\docs\hello.txt                  # WinFsp smoke
Set-Content X:\new.txt 'must fail'             # expect an error
Add-Content X:\docs\hello.txt 'must fail'     # expect an error
Test-Path X:\new.txt                          # False
Get-Content X:\docs\hello.txt                  # unchanged
```

Press Enter in the first terminal to unmount (EOF also unmounts). Verify
`$before -eq (Get-FileHash C:\Temp\smoke.img).Hash` returns `True`. Repeat
with `empty.img`: `Get-ChildItem X:\` should succeed with no entries.

## Licensing

The Windows executable links the [WinFsp Rust bindings](https://github.com/SnowflakePowered/winfsp-rs)
under GPL-3.0. The [WinFsp license](https://github.com/winfsp/winfsp/blob/master/License.txt)
applies to the runtime and DLL.
