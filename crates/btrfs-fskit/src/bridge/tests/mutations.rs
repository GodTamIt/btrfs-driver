//! Synchronous namespace callbacks on exclusive copies of the shared fixture.

use super::*;

fn input(bytes: &[u8]) -> Bytes {
    Bytes {
        data: bytes.as_ptr(),
        length: bytes.len(),
    }
}

pub(super) fn attributes(mode: u32) -> Changes {
    Changes {
        uid: 12,
        gid: 34,
        mode,
        has_uid: true,
        has_gid: true,
        has_mode: true,
        ..Changes::default()
    }
}

pub(super) fn create(
    volume: &Session,
    parent: u64,
    name: &[u8],
    kind: ItemKind,
    attrs: Changes,
    target: Option<&[u8]>,
) -> Result<u64, Status> {
    let mut id = 0;
    // SAFETY: Both byte slices live through the call and are separate from id.
    let status = unsafe {
        btrfs_fskit_create(
            volume,
            parent,
            input(name),
            kind,
            &attrs,
            target.map(input).as_ref(),
            &mut id,
        )
    };
    if status == Status::Ok {
        Ok(id)
    } else {
        assert_eq!(id, 0);
        Err(status)
    }
}

fn lookup(volume: &Session, parent: u64, name: &[u8]) -> Result<u64, Status> {
    let mut id = 0;
    // SAFETY: The complete name is borrowed separately from id.
    let status = unsafe { btrfs_fskit_lookup(volume, parent, name.as_ptr(), name.len(), &mut id) };
    if status == Status::Ok {
        Ok(id)
    } else {
        Err(status)
    }
}

pub(super) fn remove(volume: &Session, id: u64, parent: u64, name: &[u8]) -> Status {
    // SAFETY: The name is live until return.
    unsafe { btrfs_fskit_remove(volume, id, parent, input(name)) }
}

pub(super) fn rename(
    volume: &Session,
    id: u64,
    from: (u64, &[u8]),
    to: (u64, &[u8]),
    over: Option<u64>,
) -> Status {
    // SAFETY: The two names and optional destination handle live until return.
    unsafe {
        btrfs_fskit_rename(
            volume,
            id,
            from.0,
            input(from.1),
            to.0,
            input(to.1),
            over.as_ref(),
            0,
        )
    }
}

#[test]
#[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
fn property_flags_label_and_inert_special_files_survive_reopen() {
    fn verify(volume: &Session, root: u64) {
        assert_eq!(block_on(volume.mount.current_label()).unwrap(), "FSKit λ");
        let id = hello(volume, root);
        assert_eq!(metadata(volume, id).flags, UF_NODUMP);
        check_xattr(volume, id, b"btrfs.compression", b"zlib");
        let mut names = Bytes::default();
        assert_eq!(btrfs_fskit_list_xattrs(volume, id, &mut names), Status::Ok);
        check_bytes(names, b"btrfs.compression\0");
        for (name, kind) in [
            (b"pipe".as_slice(), ItemKind::Fifo),
            (b"socket", ItemKind::Socket),
        ] {
            let id = lookup(volume, root, name).unwrap();
            assert_eq!(metadata(volume, id).kind, kind);
            assert_eq!(
                btrfs_fskit_open_item(volume, id, true, false),
                Status::Unsupported
            );
        }
    }
    edit_image(
        |volume, root| {
            let id = hello(volume, root);
            // SAFETY: The bridge only borrows the label until return.
            let label = |name: &[u8]| unsafe { btrfs_fskit_set_label(volume, input(name)) };
            for bad in [b"a\0b".as_slice(), &[0xff], &[b'x'; 256]] {
                assert_eq!(label(bad), Status::InvalidOption);
            }
            assert_eq!(label(b""), Status::Ok);
            assert_eq!(label("FSKit λ".as_bytes()), Status::Ok);
            let property = |value: Option<&[u8]>, mode| {
                set_xattr(volume, id, b"btrfs.compression", value, mode)
            };
            assert_eq!(property(Some(b"zlib"), XATTR_REPLACE), Status::NoAttribute);
            assert_eq!(property(Some(b"zlib\0"), XATTR_SET), Status::InvalidOption);
            assert_eq!(property(Some(b"none"), XATTR_CREATE), Status::Ok);
            assert_eq!(property(Some(b"zlib"), XATTR_CREATE), Status::Exists);
            assert_eq!(property(None, XATTR_DELETE), Status::Ok);
            assert_eq!(property(None, XATTR_DELETE), Status::NoAttribute);
            assert_eq!(property(Some(b"zlib"), XATTR_SET), Status::Ok);
            let flags = |flags| chflags(volume, id, flags);
            assert_eq!(flags(0x8000), Err(Status::Unsupported));
            for (user, system) in [(UF_IMMUTABLE, SF_IMMUTABLE), (UF_APPEND, SF_APPEND)] {
                let both = user | system | UF_NODUMP;
                for alias in [user, system] {
                    assert_eq!(flags(alias | UF_NODUMP), Ok(both));
                    assert_eq!(metadata(volume, id).flags, both);
                    assert_eq!(
                        btrfs_fskit_check_write(volume, id),
                        Status::PermissionDenied
                    );
                    assert_eq!(flags(both), Ok(both));
                    assert_eq!(flags(both & !alias), Ok(UF_NODUMP));
                    assert_eq!(metadata(volume, id).flags, UF_NODUMP);
                    assert_eq!(btrfs_fskit_check_write(volume, id), Status::Ok);
                }
            }
            assert_eq!(
                flags(UF_IMMUTABLE | SF_APPEND),
                Ok(UF_IMMUTABLE | SF_IMMUTABLE | UF_APPEND | SF_APPEND)
            );
            assert_eq!(flags(UF_NODUMP), Ok(UF_NODUMP));
            // Both requests carry one alias. The first sets it and the second
            // clears the missing alias from the newly published pair.
            let start = std::sync::Barrier::new(2);
            thread::scope(|scope| {
                let first = scope.spawn(|| {
                    start.wait();
                    flags(SF_APPEND | UF_NODUMP).unwrap()
                });
                start.wait();
                let mut replies = [flags(UF_APPEND | UF_NODUMP).unwrap(), first.join().unwrap()];
                replies.sort_unstable();
                assert_eq!(replies, [UF_NODUMP, UF_NODUMP | UF_APPEND | SF_APPEND]);
            });
            assert_eq!(metadata(volume, id).flags, UF_NODUMP);
            assert!(
                block_on(volume.mount.metadata(InodeId(id)))
                    .unwrap()
                    .flags
                    .contains(FileFlags::COMPRESS)
            );
            create(
                volume,
                root,
                b"pipe",
                ItemKind::Fifo,
                attributes(0o600),
                None,
            )
            .unwrap();
            create(
                volume,
                root,
                b"socket",
                ItemKind::Socket,
                attributes(0o600),
                None,
            )
            .unwrap();
            assert_eq!(
                create(
                    volume,
                    root,
                    b"device",
                    ItemKind::Character,
                    attributes(0o600),
                    None
                ),
                Err(Status::Unsupported)
            );
            verify(volume, root);
        },
        verify,
    );
}

#[test]
#[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
fn exchange_checks_both_handles_and_refreshes_both_parents() {
    edit_image(
        |volume, root| {
            let docs = lookup(volume, root, b"docs").unwrap();
            let left = create(
                volume,
                root,
                b"left",
                ItemKind::Directory,
                attributes(0o700),
                None,
            )
            .unwrap();
            let right = create(
                volume,
                docs,
                b"right",
                ItemKind::Directory,
                attributes(0o700),
                None,
            )
            .unwrap();
            let old = Listing::load(volume, right, 0).unwrap();
            // SAFETY: Static names and the destination handle are borrowed for one call.
            let move_item = |over: Option<u64>, flags| unsafe {
                btrfs_fskit_rename(
                    volume,
                    left,
                    root,
                    input(b"left"),
                    docs,
                    input(b"right"),
                    over.as_ref(),
                    flags,
                )
            };
            assert_eq!(move_item(None, 1), Status::Exists);
            assert_eq!(move_item(None, 2), Status::NotFound);
            assert_eq!(move_item(Some(left), 2), Status::NotFound);
            assert_eq!(move_item(Some(right), 3), Status::InvalidOption);
            assert_eq!(move_item(Some(right), 2), Status::Ok);
            assert_eq!(lookup(volume, root, b"left"), Ok(right));
            assert_eq!(lookup(volume, docs, b"right"), Ok(left));
            assert_eq!(old.entry(1).unwrap().0, docs);
            assert_eq!(
                Listing::load(volume, right, 0).unwrap().entry(1).unwrap().0,
                root
            );
            assert_eq!(metadata(volume, left).parent, docs);
        },
        |_, _| {},
    );
}

#[test]
#[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
fn fixed_identity_enforces_acl_sticky_and_ownership_even_on_cached_handles() {
    edit_as(
        c"act-as:uid=41;gid=42;groups=43",
        |volume, root| {
            let root_id = InodeId(root);
            let file = InodeId(hello(volume, root));
            // Prepare foreign objects and a named-user ACL that denies access despite other=rwx.
            block_on(volume.mount.set_attributes(
                root_id,
                SetAttributes {
                    uid: Some(51),
                    mode: Some(0o1777),
                    ..SetAttributes::default()
                },
            ))
            .unwrap();
            block_on(volume.mount.set_attributes(
                file,
                SetAttributes {
                    uid: Some(51),
                    mode: Some(0o777),
                    ..SetAttributes::default()
                },
            ))
            .unwrap();
            let mut acl = 2_u32.to_le_bytes().to_vec();
            for (tag, bits, id) in [
                (1u16, 7u16, u32::MAX),
                (2, 0, 41),
                (4, 7, u32::MAX),
                (16, 7, u32::MAX),
                (32, 7, u32::MAX),
            ] {
                acl.extend(tag.to_le_bytes());
                acl.extend(bits.to_le_bytes());
                acl.extend(id.to_le_bytes());
            }
            block_on(
                volume
                    .mount
                    .set_access_acl(file, Some(&acl), XattrMode::Set),
            )
            .unwrap();
            assert_eq!(
                btrfs_fskit_check_write(volume, file.0),
                Status::PermissionDenied
            );
            assert_eq!(
                btrfs_fskit_open_item(volume, file.0, true, false),
                Status::PermissionDenied
            );
            assert_eq!(
                set_xattr(
                    volume,
                    file.0,
                    b"btrfs.compression",
                    Some(b"none"),
                    XATTR_SET
                ),
                Status::PermissionDenied
            );
            // SAFETY: The label and name are static.
            unsafe {
                assert_eq!(
                    btrfs_fskit_set_label(volume, input(b"denied")),
                    Status::PermissionDenied
                );
                assert_eq!(
                    btrfs_fskit_link(volume, file.0, root, input(b"alias")),
                    Status::PermissionDenied
                );
            }
            let foreign = block_on(volume.mount.create_file(root_id, b"foreign", 51, 43, 0o660))
                .unwrap()
                .0;
            assert_eq!(btrfs_fskit_check_write(volume, foreign), Status::Ok);
            assert_eq!(
                remove(volume, foreign, root, b"foreign"),
                Status::PermissionDenied
            );
            let dir = create(
                volume,
                root,
                b"private",
                ItemKind::Directory,
                attributes(0o700),
                None,
            )
            .unwrap();
            let meta = metadata(volume, dir);
            assert_eq!((meta.uid, meta.gid), (41, 42));
            assert_eq!(
                rename(
                    volume,
                    dir,
                    (root, b"private"),
                    (root, b"foreign"),
                    Some(foreign)
                ),
                Status::PermissionDenied
            );
            let version = Listing::load(volume, dir, 0).unwrap().version;
            let change =
                |mut changes: Changes| btrfs_fskit_set_attributes(volume, dir, &mut changes);
            assert_eq!(chflags(volume, dir, UF_NODUMP), Ok(UF_NODUMP));
            for alias in [UF_IMMUTABLE, SF_IMMUTABLE, UF_APPEND, SF_APPEND] {
                assert_eq!(chflags(volume, dir, alias), Err(Status::PermissionDenied));
            }
            assert_eq!(metadata(volume, dir).flags, UF_NODUMP);
            assert_eq!(
                chflags(volume, foreign, UF_NODUMP),
                Err(Status::PermissionDenied)
            );
            assert_eq!(
                change(Changes {
                    has_uid: true,
                    uid: 0,
                    ..Changes::default()
                }),
                Status::PermissionDenied
            );
            assert_eq!(
                change(Changes {
                    has_gid: true,
                    gid: 1,
                    ..Changes::default()
                }),
                Status::PermissionDenied
            );
            assert_eq!(
                change(Changes {
                    has_gid: true,
                    gid: 43,
                    ..Changes::default()
                }),
                Status::Ok
            );
            assert_eq!(
                change(Changes {
                    has_mode: true,
                    mode: 0o600,
                    ..Changes::default()
                }),
                Status::Ok
            );
            assert_eq!(lookup(volume, dir, b".."), Err(Status::PermissionDenied));
            assert!(matches!(
                Listing::load(volume, dir, version),
                Err(Status::PermissionDenied)
            ));
            assert_eq!(
                create(volume, dir, b"bad", ItemKind::File, attributes(0o600), None),
                Err(Status::PermissionDenied)
            );
        },
        |_, _| {},
    );
}

struct Listing {
    handle: *const Directory,
    version: u64,
}

impl Listing {
    fn load(volume: &Session, id: u64, resume: u64) -> Result<Self, Status> {
        let mut handle = ptr::null();
        let mut version = 0;
        let status = btrfs_fskit_entries(volume, id, resume, &mut version, &mut handle);
        if status != Status::Ok {
            return Err(status);
        }
        assert_ne!(version, 0);
        Ok(Self { handle, version })
    }

    fn entry(&self, index: u64) -> Result<(u64, ItemKind, &[u8]), Status> {
        let mut entry = Entry::default();
        // SAFETY: The snapshot remains live through the returned borrow.
        let status = unsafe { btrfs_fskit_entry(&*self.handle, index, &mut entry) };
        if status != Status::Ok {
            return Err(status);
        }
        // SAFETY: A successful callback lends one name from this snapshot.
        let name = unsafe { slice::from_raw_parts(entry.name, entry.name_len) };
        Ok((entry.inode, entry.kind, name))
    }
}

impl Drop for Listing {
    fn drop(&mut self) {
        // SAFETY: This is the sole release of the reference from entries.
        unsafe { btrfs_fskit_free_entries(self.handle) };
    }
}

#[test]
#[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
fn open_aliases_and_replacement_follow_item_identity() {
    edit_image(edit_names, check_names);
}

fn edit_names(volume: &Session, root: u64) {
    let dir = create(
        volume,
        root,
        b"folder",
        ItemKind::Directory,
        attributes(0o750),
        None,
    )
    .unwrap();
    let old = create(
        volume,
        dir,
        b"\xff",
        ItemKind::File,
        attributes(0o640),
        None,
    )
    .unwrap();
    assert_eq!(lookup(volume, dir, b"\xff"), Ok(old));
    assert_eq!(metadata(volume, old).parent, dir);
    assert_eq!(btrfs_fskit_open_item(volume, old, true, true), Status::Ok);
    // SAFETY: The names are static.
    unsafe {
        assert_eq!(
            btrfs_fskit_link(volume, dir, root, input(b"bad")),
            Status::Unsupported
        );
        assert_eq!(
            btrfs_fskit_link(volume, old, root, input(b"alias")),
            Status::Ok
        );
        assert_eq!(
            btrfs_fskit_link(volume, old, root, input(b"alias")),
            Status::Exists
        );
    }
    assert_eq!(lookup(volume, root, b"alias"), Ok(old));
    assert_eq!(metadata(volume, old).nlink, 2);
    assert_eq!(metadata(volume, old).parent, 0);
    assert_eq!(
        rename(volume, old, (dir, b"\xff"), (root, b"alias"), Some(old)),
        Status::Ok
    );
    assert_eq!(remove(volume, old, dir, b"\xff"), Status::Ok);
    assert_eq!(metadata(volume, old).parent, root);
    let new = create(
        volume,
        dir,
        b"\xff",
        ItemKind::File,
        attributes(0o600),
        None,
    )
    .unwrap();
    assert_ne!(new, old);
    assert_eq!(remove(volume, old, dir, b"\xff"), Status::NotFound);
    let replace = |over| rename(volume, new, (dir, b"\xff"), (root, b"alias"), over);
    assert_eq!(replace(None), Status::Exists);
    assert_eq!(replace(Some(new)), Status::NotFound);
    assert_eq!(btrfs_fskit_open_item(volume, old, true, false), Status::Ok);
    assert_eq!(btrfs_fskit_close_item(volume, old, true), Status::Ok);
    assert_eq!(replace(Some(old)), Status::Ok);
    assert_eq!(metadata(volume, old).nlink, 0);
    assert_eq!(metadata(volume, old).parent, 0);
    let mut count = 0;
    // SAFETY: The input and count are separate and live through the call.
    let status = unsafe { btrfs_fskit_write(volume, old, 0, b"held".as_ptr(), 4, &mut count) };
    assert_eq!((status, count), (Status::Ok, 4));
    assert_eq!(metadata(volume, new).size, 0);
    assert_eq!(btrfs_fskit_close_item(volume, old, false), Status::Ok);
    assert_eq!(lookup(volume, root, b"alias"), Ok(new));
    assert_eq!(metadata(volume, new).parent, root);
    assert_eq!(
        btrfs_fskit_open_item(volume, old, true, false),
        Status::NotFound
    );
    assert_eq!(volume.metadata(InodeId(old)), Err(Status::NotFound));
    let link = create(
        volume,
        dir,
        b"target",
        ItemKind::Symlink,
        attributes(0o777),
        Some(b"../\xff"),
    )
    .unwrap();
    assert_eq!(metadata(volume, link).kind, ItemKind::Symlink);
    assert_eq!(remove(volume, dir, root, b"folder"), Status::NotEmpty);
    race_open_and_unlink(volume, root);
}

fn race_open_and_unlink(volume: &Session, root: u64) {
    let id = create(
        volume,
        root,
        b"race",
        ItemKind::File,
        attributes(0o600),
        None,
    )
    .unwrap();
    let start = std::sync::Barrier::new(2);
    let unlink = || remove(volume, id, root, b"race");
    thread::scope(|scope| {
        let open = scope.spawn(|| {
            start.wait();
            btrfs_fskit_open_item(volume, id, true, false)
        });
        start.wait();
        let result = unlink();
        match (open.join().unwrap(), result) {
            (Status::Ok, Status::Ok) => {
                assert_eq!(metadata(volume, id).nlink, 0);
                assert_eq!(btrfs_fskit_close_item(volume, id, false), Status::Ok);
                assert_eq!(volume.metadata(InodeId(id)), Err(Status::NotFound));
            }
            (Status::NotFound, Status::Ok) => (),
            pair => panic!("inconsistent open/unlink: {pair:?}"),
        }
    });
    assert_eq!(lookup(volume, root, b"race"), Err(Status::NotFound));
}

fn check_names(volume: &Session, root: u64) {
    let file = lookup(volume, root, b"alias").unwrap();
    let meta = metadata(volume, file);
    assert_eq!(
        (meta.mode, meta.uid, meta.gid, meta.nlink),
        (0o100600, 12, 34, 1)
    );
    let dir = lookup(volume, root, b"folder").unwrap();
    assert_eq!(lookup(volume, dir, b"\xff"), Err(Status::NotFound));
    let link = lookup(volume, dir, b"target").unwrap();
    let mut bytes = Bytes::default();
    assert_eq!(btrfs_fskit_read_link(volume, link, &mut bytes), Status::Ok);
    // SAFETY: The returned target is live until its single release.
    unsafe {
        assert_eq!(slice::from_raw_parts(bytes.data, bytes.length), b"../\xff");
        btrfs_fskit_free_bytes(bytes);
        assert_eq!(
            btrfs_fskit_link(volume, file, root, input(b"bad")),
            Status::ReadOnly
        );
    }
    assert_eq!(remove(volume, file, root, b"alias"), Status::ReadOnly);
    assert_eq!(
        rename(volume, file, (root, b"alias"), (root, b"bad"), None),
        Status::ReadOnly
    );
    assert_eq!(
        create(
            volume,
            root,
            b"bad",
            ItemKind::File,
            attributes(0o600),
            None
        ),
        Err(Status::ReadOnly)
    );
}

#[test]
#[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
fn cookies_survive_replacement_and_directory_moves() {
    edit_image(edit_directory, |volume, root| {
        assert_eq!(lookup(volume, root, b"one"), Err(Status::NotFound));
        assert_eq!(lookup(volume, root, b"two"), Err(Status::NotFound));
    });
}

fn edit_directory(volume: &Session, root: u64) {
    let mkdir = |parent, name: &[u8]| {
        create(
            volume,
            parent,
            name,
            ItemKind::Directory,
            attributes(0o755),
            None,
        )
        .unwrap()
    };
    let one = mkdir(root, b"one");
    let two = mkdir(root, b"two");
    let child = mkdir(one, b"child");
    let dest = mkdir(two, b"child");
    let initial = Listing::load(volume, two, 0).unwrap();
    let dots = Listing::load(volume, child, 0).unwrap();
    let retired = Listing::load(volume, dest, 0).unwrap();
    assert_eq!(
        initial.entry(2),
        Ok((dest, ItemKind::Directory, b"child".as_slice()))
    );
    assert_eq!(
        Listing::load(volume, two, 0).unwrap().version,
        initial.version
    );
    assert!(matches!(
        Listing::load(volume, one, initial.version),
        Err(Status::BadCookie)
    ));
    assert_eq!(
        rename(volume, one, (root, b"one"), (child, b"loop"), None),
        Status::InvalidOption
    );
    assert_eq!(
        btrfs_fskit_open_item(volume, child, true, false),
        Status::Ok
    );
    assert_eq!(btrfs_fskit_open_item(volume, dest, true, false), Status::Ok);
    let replace = || rename(volume, child, (one, b"child"), (two, b"child"), Some(dest));
    assert_eq!(replace(), Status::Busy);
    assert_eq!(btrfs_fskit_close_item(volume, dest, false), Status::Ok);
    assert_eq!(replace(), Status::Ok);
    let fresh = Listing::load(volume, two, 0).unwrap();
    assert_ne!(fresh.version, initial.version);
    assert_eq!(fresh.entry(2).unwrap().0, child);
    assert_eq!(
        Listing::load(volume, two, initial.version)
            .unwrap()
            .entry(2)
            .unwrap()
            .0,
        dest
    );
    assert_eq!(lookup(volume, child, b".."), Ok(two));
    assert_eq!(dots.entry(1).unwrap().0, one);
    assert_eq!(
        Listing::load(volume, child, 0).unwrap().entry(1).unwrap().0,
        two
    );
    assert_eq!(
        Listing::load(volume, one, 0).unwrap().entry(2),
        Err(Status::End)
    );
    assert!(matches!(
        Listing::load(volume, dest, 0),
        Err(Status::NotFound)
    ));
    assert!(matches!(
        Listing::load(volume, dest, retired.version),
        Err(Status::BadCookie)
    ));
    btrfs_fskit_reclaim(volume, two);
    assert!(matches!(
        Listing::load(volume, two, fresh.version),
        Err(Status::BadCookie)
    ));
    assert_eq!(fresh.entry(2).unwrap().0, child);
    assert_eq!(remove(volume, child, two, b"child"), Status::Busy);
    assert_eq!(btrfs_fskit_close_item(volume, child, false), Status::Ok);
    assert_eq!(
        rename(volume, child, (two, b"child"), (two, b"new"), None),
        Status::Ok
    );
    assert_eq!(remove(volume, child, two, b"new"), Status::Ok);
    assert_eq!(remove(volume, one, root, b"one"), Status::Ok);
    assert_eq!(remove(volume, two, root, b"two"), Status::Ok);
}

#[test]
#[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
fn final_close_releases_only_the_unused_temporary_tail() {
    edit_image(
        |session, root| {
            let file = create(
                session,
                root,
                b"reserve",
                ItemKind::File,
                attributes(0o600),
                None,
            )
            .unwrap();
            let reserve = |persist| {
                let mut bytes = 0;
                let status = btrfs_fskit_preallocate(session, file, 8191, persist, &mut bytes);
                (status, bytes)
            };
            assert_eq!(
                btrfs_fskit_open_item(session, file, true, false),
                Status::Ok
            );
            assert_eq!(reserve(false), (Status::Unsupported, 0));
            assert_eq!(btrfs_fskit_open_item(session, file, true, true), Status::Ok);
            assert_eq!(reserve(true), (Status::Ok, 8192));
            assert_eq!(reserve(false), (Status::Ok, 8192));
            assert_eq!(reserve(false), (Status::Ok, 8192));
            assert_eq!(reserve(true), (Status::Unsupported, 0));
            assert_eq!(metadata(session, file).size, 0);
            assert_eq!(btrfs_fskit_close_item(session, file, true), Status::Ok);
            assert_eq!(metadata(session, file).allocated, 24576);
            let mut count = 0;
            // SAFETY: The source and output are distinct for the whole call.
            let status =
                unsafe { btrfs_fskit_write(session, file, 8192, b"kept".as_ptr(), 4, &mut count) };
            assert_eq!((status, count), (Status::Ok, 4));
            assert_eq!(btrfs_fskit_close_item(session, file, false), Status::Ok);
            assert_eq!(metadata(session, file).allocated, 12288);
        },
        |session, root| {
            let file = lookup(session, root, b"reserve").unwrap();
            let info = metadata(session, file);
            assert_eq!((info.size, info.allocated), (8196, 12288));
            assert_eq!(
                &block_on(session.mount.read_bytes(InodeId(file), 8190, 10)).unwrap()[..],
                b"\0\0kept"
            );
        },
    );
}

#[test]
#[ignore = "requires BTRFS_FSKIT_IMAGE from the README"]
fn creation_requires_representable_attributes_and_inherits_the_parent_acl() {
    edit_image(
        |volume, root| {
            let file = |attrs| create(volume, root, b"test", ItemKind::File, attrs, None);
            let base = || attributes(0o666);
            for attrs in [
                Changes {
                    has_uid: false,
                    ..base()
                },
                Changes {
                    has_gid: false,
                    ..base()
                },
                Changes {
                    has_mode: false,
                    ..base()
                },
            ] {
                assert_eq!(file(attrs), Err(Status::Unsupported));
            }
            for attrs in [
                Changes {
                    has_created: true,
                    ..base()
                },
                Changes {
                    has_modified: true,
                    modified: Timestamp {
                        seconds: 42,
                        nanos: 1_000_000_000,
                    },
                    ..base()
                },
                Changes {
                    has_size: true,
                    size: u64::MAX,
                    ..base()
                },
            ] {
                assert_eq!(file(attrs), Err(Status::InvalidOption));
            }
            assert_eq!(file(attributes(0o4755)), Err(Status::InvalidOption));
            for name in [b"..".as_slice(), b"a/b", b"a\0b", b""] {
                assert_eq!(
                    create(volume, root, name, ItemKind::File, base(), None),
                    Err(Status::InvalidOption)
                );
            }
            assert_eq!(
                create(volume, root, b"test", ItemKind::Symlink, base(), Some(b"a")),
                Err(Status::Unsupported)
            );
            assert_eq!(lookup(volume, root, b"test"), Err(Status::NotFound));
            let mut acl = 2_u32.to_le_bytes().to_vec();
            for (tag, perm) in [(1_u16, 7_u16), (4, 4), (32, 0)] {
                acl.extend(tag.to_le_bytes());
                acl.extend(perm.to_le_bytes());
                acl.extend(u32::MAX.to_le_bytes());
            }
            block_on(
                volume
                    .mount
                    .set_default_acl(InodeId(root), Some(&acl), XattrMode::Create),
            )
            .unwrap();
            let id = file(Changes {
                has_size: true,
                size: (1 << 32) + 23,
                has_created: true,
                created: Timestamp {
                    seconds: -5,
                    nanos: 100,
                },
                has_changed: true,
                changed: Timestamp {
                    seconds: 72,
                    nanos: 230,
                },
                has_modified: true,
                modified: Timestamp {
                    seconds: 45,
                    nanos: 984,
                },
                has_accessed: true,
                accessed: Timestamp::default(),
                ..base()
            })
            .unwrap();
            assert_eq!(metadata(volume, id).mode, 0o100640);
            assert_eq!(file(base()), Err(Status::Exists));
        },
        |volume, root| {
            let id = lookup(volume, root, b"test").unwrap();
            let info = metadata(volume, id);
            assert_eq!(info.mode, 0o100640);
            assert_eq!((info.size, info.allocated), ((1 << 32) + 23, 0));
            assert_eq!(
                info.created,
                Timestamp {
                    seconds: -5,
                    nanos: 100
                }
            );
            assert_eq!(
                info.changed,
                Timestamp {
                    seconds: 72,
                    nanos: 230
                }
            );
            assert_eq!(
                info.modified,
                Timestamp {
                    seconds: 45,
                    nanos: 984
                }
            );
            assert_eq!(info.accessed, Timestamp::default());
            assert_eq!(
                &block_on(volume.mount.read_bytes(InodeId(id), 1 << 32, 32)).unwrap()[..],
                &[0; 23]
            );
        },
    );
}
