use std::{collections::BTreeMap, ffi::c_void, fs, io, path::Path};

use btrfs_driver::{Credentials, InodeId, Kind, Mount, Permissions};
use windows::{
    Wdk::Storage::FileSystem::FILE_OPEN_FOR_BACKUP_INTENT,
    Win32::{
        Foundation::{HLOCAL, STATUS_ACCESS_DENIED, STATUS_BUFFER_TOO_SMALL, STATUS_NOT_SUPPORTED},
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW,
                SDDL_REVISION_1,
            },
            LookupAccountSidW, PSECURITY_DESCRIPTOR, PSID, SE_DACL_AUTO_INHERIT_REQ,
            SE_DACL_AUTO_INHERITED, SE_SELF_RELATIVE, SID_NAME_USE, SidTypeUser,
        },
        Storage::FileSystem::{
            DELETE, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
            FILE_READ_ATTRIBUTES, SYNCHRONIZE,
        },
    },
    core::{HSTRING, Owned, PWSTR},
};
use winfsp::{
    Result,
    constants::{FSP_FSCTL_TRANSACT_REQ_SIZEMAX, FspTransactKind},
    filesystem::FileSystemContext,
};

use super::{Btrfs, status};

mod writable;

// AccessCheck requires an owner and group. The Null SID gives no caller the
// owner's implicit rights. D:P is a protected, empty DACL, not a NULL DACL.
const EMPTY: &str = "O:S-1-0-0G:S-1-0-0D:P";

impl Btrfs {
    /// WinFsp calls CreatePrivateObjectSecurity even for ordinary creates.
    /// Inspect the original request, not the resulting token-dependent DACL.
    pub(super) fn check_create_security(&self) -> Result<()> {
        // SAFETY: Create runs synchronously on the dispatcher thread. The tag
        // selects the union arm. WinFsp places the descriptor in the trailing
        // buffer after the aligned header and includes both in Size.
        #[allow(unsafe_code)]
        let allowed = unsafe {
            self.with_operation_request(|request| {
                if request.Kind != FspTransactKind::FspFsctlTransactCreateKind as u32 {
                    return false;
                }
                let create = &request.Req.Create;
                if create.NamedStream != 0 {
                    return false;
                }
                let descriptor = &create.SecurityDescriptor;
                let size = usize::from(descriptor.Size);
                if size == 0 {
                    return descriptor.Offset == 0;
                }
                let offset = size_of_val(request) + usize::from(descriptor.Offset);
                let total = usize::from(request.Size);
                if total > FSP_FSCTL_TRANSACT_REQ_SIZEMAX || offset + size > total {
                    return false;
                }
                let start = std::ptr::from_ref(request).cast::<u8>().add(offset);
                inherited(std::slice::from_raw_parts(start, size))
            })
        };
        if allowed != Some(true) {
            return Err(STATUS_NOT_SUPPORTED.into());
        }
        Ok(())
    }

    /// The DACL is shared by callers. Reject privileged backup opens on the
    /// request itself, not by changing the descriptor returned for this path.
    pub(super) fn check_mapped_open(&self, options: u32) -> Result<()> {
        // SAFETY: Called only from synchronous Open on the dispatcher thread.
        // The request kind selects the Create union arm. No borrow escapes.
        #[allow(unsafe_code)]
        let allowed = unsafe {
            self.with_operation_request(|request| {
                if request.Kind != FspTransactKind::FspFsctlTransactCreateKind as u32 {
                    return false;
                }
                let create = &request.Req.Create;
                ordinary_open(
                    options | create.CreateOptions,
                    create.HasBackupPrivilege() != 0,
                    create.HasRestorePrivilege() != 0,
                )
            })
        };
        if allowed != Some(true) {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        Ok(())
    }
}

/// Accept only an empty inheritance request or the exact inherited grant
/// of full access to Everyone. An inherited ACE can itself restrict access;
/// neither its flag nor an unprotected DACL is sufficient on its own.
fn inherited(bytes: &[u8]) -> bool {
    if let [1, 0, lo, hi, offsets @ ..] = bytes
        && offsets == [0; 16]
    {
        let control = u16::from_le_bytes([*lo, *hi]);
        return control & !(SE_DACL_AUTO_INHERIT_REQ | SE_DACL_AUTO_INHERITED).0
            == SE_SELF_RELATIVE.0;
    }
    ["D:AI(A;ID;FA;;;WD)", "D:AI(A;OICIID;FA;;;WD)"]
        .iter()
        .any(|sddl| Descriptor::from_sddl(sddl).is_ok_and(|descriptor| descriptor.0 == bytes))
}

// CreateFileW also requires FILE_FLAG_BACKUP_SEMANTICS to open a directory.
// Without either privilege the usual descriptor check still applies.
fn ordinary_open(options: u32, backup: bool, restore: bool) -> bool {
    options & FILE_OPEN_FOR_BACKUP_INTENT.0 == 0 || !(backup || restore)
}

/// Each SID denotes a single user, never a group whose grants could accumulate.
pub(super) struct Mappings(BTreeMap<String, Credentials>);

impl Mappings {
    /// Reads UTF-8 `SID uid=N,gid=N[,groups=N:N]` rows. Unresolvable accounts,
    /// groups, duplicate SIDs and empty tables fail the mount.
    pub(super) fn load(path: &Path) -> io::Result<Self> {
        let users = Self::rows(&fs::read_to_string(path)?)?;
        let mut sddl = String::from(EMPTY);
        for sid in users.keys() {
            if !is_user(sid).map_err(|e| invalid(format!("cannot resolve {sid}: {e}")))? {
                return Err(invalid(format!("{sid} is not a user SID")));
            }
            sddl.push_str(&format!("(A;;FRFX;;;{sid})"));
        }
        // WinFsp 2.1 starts access checks with 1024 bytes. winfsp-rs cannot
        // update the required length on STATUS_BUFFER_OVERFLOW, so a retry
        // would loop forever. A child can only lose ACEs relative to its parent.
        if Descriptor::from_sddl(&sddl)?.0.len() > 1024 {
            return Err(invalid(
                "identity map exceeds WinFsp's 1024-byte descriptor buffer",
            ));
        }
        Ok(Self(users))
    }

    fn rows(text: &str) -> io::Result<BTreeMap<String, Credentials>> {
        let mut users = BTreeMap::new();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim_ascii();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let error =
                |message: &str| invalid(format!("identity map line {}: {message}", index + 1));
            let mut fields = line.split_ascii_whitespace();
            let (Some(sid), Some(spec), None) = (fields.next(), fields.next(), fields.next())
            else {
                return Err(error("expected SID uid=N,gid=N[,groups=N:N]"));
            };
            // Only canonical decimal components can be interpolated into SDDL.
            let valid = sid.strip_prefix("S-1-").is_some_and(|parts| {
                (2..=16).contains(&parts.split('-').count())
                    && parts
                        .split('-')
                        .all(|n| n.parse::<u32>().is_ok_and(|v| v.to_string() == n))
            });
            if !valid {
                return Err(error("expected a numeric S-1-... SID"));
            }
            let credentials = spec.parse().map_err(error)?;
            if users.insert(sid.to_owned(), credentials).is_some() {
                return Err(error("duplicate SID"));
            }
        }
        if users.is_empty() {
            return Err(invalid("empty identity map"));
        }
        Ok(users)
    }

    /// WinFsp shares reparse data across callers. Only flatten a path when
    /// doing so cannot bypass a search check for any mapped identity.
    pub(super) async fn check_link_search(&self, volume: &Mount, id: InodeId) -> Result<()> {
        for user in self.0.values() {
            if !volume.permissions(id, user).await.map_err(status)?.execute {
                return Err(STATUS_ACCESS_DENIED.into());
            }
        }
        Ok(())
    }

    /// `ancestors` contains every directory traversed to reach `id` by this
    /// literal path. Only the selected root has no ancestors.
    pub(super) async fn descriptor(
        &self,
        volume: &Mount,
        ancestors: &[InodeId],
        id: InodeId,
    ) -> Result<Descriptor> {
        // WinFsp skips intermediate access checks for tokens with traverse privilege.
        let mut sddl = String::from(EMPTY);
        for (sid, user) in &self.0 {
            let mask = rights(volume, ancestors, id, user).await?;
            allow(&mut sddl, sid, mask);
        }
        Ok(Descriptor::from_sddl(&sddl)?)
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// Group and user SIDs can have the same numeric shape, even within one domain.
fn is_user(text: &str) -> windows::core::Result<bool> {
    let mut sid = PSID::default();
    let mut kind = SID_NAME_USE::default();
    let mut name = [0u16; 257];
    let mut domain = [0u16; 257];
    // SAFETY: Conversion allocates a LocalFree-owned SID, kept alive throughout
    // the lookup. Both output capacities count writable UTF-16 units.
    #[allow(unsafe_code)]
    unsafe {
        ConvertStringSidToSidW(&HSTRING::from(text), &mut sid)?;
        let _owner = Owned::new(HLOCAL(sid.0));
        LookupAccountSidW(
            None,
            sid,
            Some(PWSTR(name.as_mut_ptr())),
            &mut (name.len() as u32),
            Some(PWSTR(domain.as_mut_ptr())),
            &mut (domain.len() as u32),
            &mut kind,
        )?;
    }
    Ok(kind == SidTypeUser)
}

fn allow(sddl: &mut String, sid: &str, mask: u32) {
    if mask != 0 {
        sddl.push_str(&format!("(A;;0x{mask:x};;;{sid})"));
    }
}

fn access_mask(permissions: Permissions, directory: bool, writable: bool) -> u32 {
    let mut mask = 0;
    if permissions.read {
        mask |= FILE_GENERIC_READ.0;
    }
    if permissions.execute {
        mask |= FILE_GENERIC_EXECUTE.0;
    }
    if writable && permissions.write && (!directory || permissions.execute) {
        mask |= FILE_GENERIC_WRITE.0 | FILE_READ_ATTRIBUTES.0;
    }
    mask
}

/// Never grant FILE_DELETE_CHILD: it bypasses sticky-directory checks on
/// individual children. A writable directory alone cannot authorize traversal.
pub(super) async fn rights(
    volume: &Mount,
    ancestors: &[InodeId],
    id: InodeId,
    user: &Credentials,
) -> Result<u32> {
    let mut parent_write = false;
    for &dir in ancestors {
        let perms = volume.permissions(dir, user).await.map_err(status)?;
        if !perms.execute {
            return Ok(0);
        }
        parent_write = perms.write;
    }
    let perms = volume.permissions(id, user).await.map_err(status)?;
    let meta = volume.metadata(id).await.map_err(status)?;
    let mut mask = access_mask(perms, meta.kind == Kind::Directory, volume.is_writable());
    if volume.is_writable()
        && parent_write
        && let Some(&parent) = ancestors.last()
    {
        let dir = volume.metadata(parent).await.map_err(status)?;
        if dir.mode & 0o1000 == 0 || user.uid == dir.uid || user.uid == meta.uid {
            mask |= DELETE.0 | SYNCHRONIZE.0 | FILE_READ_ATTRIBUTES.0;
        }
    }
    Ok(mask)
}

/// A self-relative Windows security descriptor, independent of the callback buffer.
pub(super) struct Descriptor(Vec<u8>);

impl Descriptor {
    fn from_sddl(sddl: &str) -> windows::core::Result<Self> {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        let mut size = 0;
        // SAFETY: On success Windows returns a self-relative descriptor of
        // `size` bytes. Copy it before the HLOCAL owner calls LocalFree.
        #[allow(unsafe_code)]
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl),
                SDDL_REVISION_1,
                &mut descriptor,
                Some(&mut size),
            )?;
            let _owner = Owned::new(HLOCAL(descriptor.0));
            Ok(Self(
                std::slice::from_raw_parts(descriptor.0.cast(), size as usize).to_vec(),
            ))
        }
    }

    /// Returns the required byte count. A short destination is left untouched.
    pub(super) fn copy(&self, target: Option<&mut [c_void]>) -> Result<u64> {
        let size = self.0.len();
        if let Some(target) = target {
            let out = target.get_mut(..size).ok_or(STATUS_BUFFER_TOO_SMALL)?;
            // SAFETY: WinFsp supplies a distinct byte buffer, not typed objects.
            // The checked prefix has room for the complete descriptor.
            #[allow(unsafe_code)]
            unsafe {
                self.0
                    .as_ptr()
                    .copy_to_nonoverlapping(out.as_mut_ptr().cast(), size);
            }
        }
        Ok(size as u64)
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::{
        Security::{SE_DACL_PRESENT, SE_DACL_PROTECTED},
        Storage::FileSystem::{FILE_GENERIC_EXECUTE, FILE_GENERIC_READ},
    };

    use super::*;

    const SID: &str = "S-1-5-21-42-12-37-1001";

    #[test]
    fn creation_never_discards_an_explicit_or_restrictive_acl() {
        let mut empty = [0; 20];
        empty[0] = 1;
        empty[2..4].copy_from_slice(
            &(SE_SELF_RELATIVE | SE_DACL_AUTO_INHERIT_REQ)
                .0
                .to_le_bytes(),
        );
        assert!(inherited(&empty));
        assert!(!inherited(&empty[..19]));
        empty[4] = 20;
        assert!(!inherited(&empty));
        for sddl in ["D:AI(A;ID;FA;;;WD)", "D:AI(A;OICIID;FA;;;WD)"] {
            let descriptor = Descriptor::from_sddl(sddl).unwrap();
            assert!(inherited(&descriptor.0));
            assert!(!inherited(&descriptor.0[..descriptor.0.len() - 1]));
        }
        for sddl in [
            "D:",
            "D:P(A;;FA;;;WD)",
            "D:AI(A;;FA;;;WD)",
            "D:AI(A;ID;FR;;;WD)",
            "D:AI(A;ID;FA;;;SY)",
            "D:AI(D;;FW;;;WD)(A;ID;FA;;;WD)",
            "D:AI(D;ID;FW;;;WD)",
            "O:SYD:AI(A;ID;FA;;;WD)",
            "D:AI(A;ID;FA;;;WD)S:(AU;SA;FR;;;WD)",
        ] {
            assert!(
                !inherited(&Descriptor::from_sddl(sddl).unwrap().0),
                "{sddl}"
            );
        }
    }

    #[test]
    fn backup_intent_requires_an_unprivileged_request_on_mapped_mounts() {
        let intent = FILE_OPEN_FOR_BACKUP_INTENT.0;
        assert!(ordinary_open(intent, false, false));
        assert!(ordinary_open(0, true, true));
        assert!(!ordinary_open(intent, true, false));
        assert!(!ordinary_open(intent, false, true));
        assert!(!ordinary_open(intent, true, true));
    }

    #[tokio::test]
    #[ignore = "requires the populated BTRFS_FIXTURES image"]
    async fn mapped_aliases_check_all_ancestors() -> btrfs_conformance::Result<()> {
        use std::{env, path::PathBuf, sync::Arc};

        use btrfs_driver::{Transaction, Volume};

        let fixtures =
            PathBuf::from(env::var_os("BTRFS_FIXTURES").ok_or("missing BTRFS_FIXTURES")?);
        let scratch = tempfile::tempdir()?;
        let image = scratch.path().join("aliases.img");
        let source = fixtures.join("populated.img");
        assert!(source.symlink_metadata()?.is_file());
        io::copy(
            &mut fs::File::open(source)?,
            &mut fs::File::create_new(&image)?,
        )?;
        let mut tx = Transaction::open_image(&image).await?;
        let root = tx.base().root();
        let file = tx.base().lookup(root, b"hello.txt").await?;
        let private = tx.create_dir(root, b"private", 1000, 1000, 0o700)?;
        let nested = tx.create_dir(private, b"nested", 1000, 1000, 0o755)?;
        tx.hard_link(file, private, b"alias")?;
        tx.hard_link(file, nested, b"alias")?;
        tx.commit().await?;

        let server = Btrfs {
            volume: Arc::new(Mount::from(Volume::open_image(&image).await?)),
            mutation: Default::default(),
            runtime: tokio::runtime::Handle::current(),
            symlink_root: None,
            mappings: Some(Mappings(Mappings::rows(&format!(
                "{SID} uid=100123,gid=100123"
            ))?)),
            lookups: None,
            folded: None,
            host_cache: false,
            buffered: false,
            writeback: None,
            creation: Default::default(),
        };
        let file = server
            .volume
            .lookup(server.volume.root(), b"hello.txt")
            .await?;
        let empty = Descriptor::from_sddl(EMPTY)?;
        for name in [
            "hello.txt",
            r"private\alias",
            r"private\nested\alias",
            "hello.txt",
        ] {
            let (node, acl) = server.resolve_open(name).await.unwrap();
            assert_eq!(node.id, file);
            assert_eq!(acl.unwrap().0 == empty.0, name != "hello.txt", "{name}");
        }
        Ok(())
    }

    #[test]
    fn parses_explicit_users_without_inferring_groups() {
        let text =
            format!("# users\r\n{SID}\tuid=0,gid=10\r\n{SID}2 uid=42,gid=5,groups=20:30\r\n");
        let users = Mappings::rows(&text).unwrap();
        assert_eq!(users[SID].uid, 0);
        assert!(users[SID].groups.is_empty());
        assert_eq!(users[&format!("{SID}2")].groups, [20, 30]);
    }

    #[test]
    fn rejects_ambiguous_or_malformed_rows() {
        for text in [
            "# empty".to_owned(),
            "BA uid=0,gid=0".to_owned(),
            "S-1-5-021-1 uid=0,gid=0".to_owned(),
            format!("{SID})(A;;FA;;;WD uid=0,gid=0"),
            format!("{SID} uid=0,gid=0\n{SID} uid=1,gid=1"),
            format!("{SID} uid=0"),
            format!("{SID} uid=0,gid=0 extra"),
        ] {
            assert!(Mappings::rows(&text).is_err(), "{text}");
        }
        assert!(!is_user("S-1-5-32-544").unwrap());
        assert!(!is_user("S-1-1-0").unwrap());
    }

    #[test]
    fn directory_creation_needs_both_write_and_search_without_broad_delete_rights() {
        use windows::Win32::Storage::FileSystem::{
            FILE_ADD_FILE, FILE_DELETE_CHILD, FILE_WRITE_DATA, FILE_WRITE_EA,
        };
        let mut permissions = Permissions {
            read: false,
            write: true,
            execute: false,
        };
        assert_eq!(access_mask(permissions, true, true), 0);
        assert_eq!(access_mask(permissions, false, false), 0);
        let mask = access_mask(permissions, false, true);
        assert_ne!(mask & FILE_WRITE_DATA.0, 0);
        assert_ne!(mask & FILE_WRITE_EA.0, 0);
        permissions.execute = true;
        let mask = access_mask(permissions, true, true);
        assert_ne!(mask & FILE_ADD_FILE.0, 0);
        assert_eq!(mask & (FILE_DELETE_CHILD | DELETE).0, 0);
    }

    #[test]
    fn native_dacl_grants_only_read_and_execute_and_never_becomes_null() {
        let read_mask = FILE_GENERIC_READ.0;
        let execute_mask = FILE_GENERIC_EXECUTE.0;
        for (read, execute, expected) in [
            (false, false, 0),
            (true, false, read_mask),
            (false, true, execute_mask),
            (true, true, read_mask | execute_mask),
        ] {
            let mut sddl = String::from(EMPTY);
            allow(
                &mut sddl,
                SID,
                access_mask(
                    Permissions {
                        read,
                        execute,
                        write: true,
                    },
                    false,
                    false,
                ),
            );
            let descriptor = Descriptor::from_sddl(&sddl).unwrap();
            let bytes = &descriptor.0;
            assert_eq!(descriptor.copy(None).unwrap(), bytes.len() as u64);
            assert_eq!(
                descriptor.copy(Some(&mut [])).unwrap_err().to_ntstatus(),
                STATUS_BUFFER_TOO_SMALL.0
            );

            // SECURITY_DESCRIPTOR_RELATIVE followed at its Dacl offset by
            // an ACL header and, for nonempty grants, one ACCESS_ALLOWED_ACE.
            let flags = (SE_SELF_RELATIVE | SE_DACL_PRESENT | SE_DACL_PROTECTED).0;
            assert_eq!(
                u16::from_le_bytes(bytes[2..4].try_into().unwrap()) & flags,
                flags
            );
            let offset = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
            assert_ne!(offset, 0);
            let acl = &bytes[offset..];
            let count = u16::from_le_bytes(acl[4..6].try_into().unwrap());
            assert_eq!(count, u16::from(expected != 0));
            if count != 0 {
                assert_eq!(acl[8], 0);
                assert_eq!(
                    u32::from_le_bytes(acl[12..16].try_into().unwrap()),
                    expected
                );
            }
        }
    }
}
