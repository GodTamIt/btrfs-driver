import Foundation
import FSKit

private extension BtrfsMetadata {
    var itemType: FSItem.ItemType {
        switch kind {
        case BTRFS_FILE: return .file
        case BTRFS_DIRECTORY: return .directory
        case BTRFS_SYMLINK: return .symlink
        default: return .unknown
        }
    }
}

private extension BtrfsTimestamp {
    var time: timespec { timespec(tv_sec: Int(seconds), tv_nsec: Int(nanos)) }
}

private final class Item: FSItem {
    let inode: UInt64
    let parent: UInt64
    private let lock = NSLock()
    private var snapshot: DirectorySnapshot?

    init(inode: UInt64, parent: UInt64) {
        self.inode = inode
        self.parent = parent
        super.init()
    }

    func entries(using reader: Reader) throws -> DirectorySnapshot {
        try lock.withLock {
            if let snapshot { return snapshot }
            let listing = try reader.snapshot(inode)
            snapshot = listing
            return listing
        }
    }

    func reclaim() {
        lock.withLock { snapshot = nil }
    }
}

final class ReadOnlyVolume: FSVolume, FSVolume.Operations, FSVolume.OpenCloseOperations,
                            FSVolume.ReadWriteOperations, FSVolume.XattrOperations {
    private var reader: Reader
    private var policyFixed: Bool
    private let lock = NSLock()
    private let items = NSMapTable<NSNumber, Item>.strongToWeakObjects()

    init(device: FSBlockDeviceResource, loadPolicy: String?) throws {
        let reader = try Reader(device, policy: loadPolicy ?? "permissive")
        self.reader = reader
        policyFixed = loadPolicy != nil
        super.init(volumeID: FSVolume.Identifier(uuid: reader.uuid),
                   volumeName: FSFileName(string: reader.label))
    }

    var requestedMountOptions: FSVolume.MountOptions = .readOnly {
        didSet { requestedMountOptions.insert(.readOnly) }
    }
    var maximumLinkCount: Int { Int(UInt16.max) }
    var maximumNameLength: Int { 255 }
    var truncatesLongNames: Bool { false }
    var restrictsOwnershipChanges: Bool { true }

    var supportedVolumeCapabilities: FSVolume.SupportedCapabilities {
        let capabilities = FSVolume.SupportedCapabilities()
        capabilities.caseFormat = .sensitive
        capabilities.supports64BitObjectIDs = true
        capabilities.supportsHardLinks = true
        capabilities.supportsSymbolicLinks = true
        capabilities.doesNotSupportSettingFilePermissions = true
        return capabilities
    }

    var volumeStatistics: FSStatFSResult {
        let stats = FSStatFSResult(fileSystemTypeName: "btrfs")
        stats.blockSize = 4096
        stats.ioSize = 65536
        stats.totalBytes = lock.withLock { reader.totalBytes }
        return stats
    }

    // All live aliases of an inode must return the same FSItem. FSKit owns
    // those references; the cache must not extend their lifetime past reclaim.
    private func item(_ inode: UInt64, parent: UInt64) -> Item {
        lock.withLock {
            let key = NSNumber(value: inode)
            if let live = items.object(forKey: key) { return live }
            let result = Item(inode: inode, parent: parent)
            items.setObject(result, forKey: key)
            return result
        }
    }

    private func identifier(_ inode: UInt64) throws -> FSItem.Identifier {
        if inode == reader.root { return .rootDirectory }
        guard let id = FSItem.Identifier(rawValue: inode) else { throw POSIXError(.EOVERFLOW) }
        return id
    }

    func activate(options: FSTaskOptions,
                  replyHandler reply: @escaping @Sendable (FSItem?, Error?) -> Void) {
        do {
            let policy = try options.permissionPolicy()
            // FSKit delivers module-specific mount flags at activation. Freeze the
            // reader before publishing any items or caching directory listings.
            try lock.withLock {
                if let policy, policy != reader.policy {
                    guard !policyFixed else { throw POSIXError(.EINVAL) }
                    reader = try reader.reopen(policy: policy)
                }
                policyFixed = true
            }
            reply(item(reader.root, parent: reader.root), nil)
        } catch {
            reply(nil, error)
        }
    }

    func deactivate(options: FSDeactivateOptions, replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        lock.withLock { items.removeAllObjects() }
        reply(nil)
    }

    func mount(options: FSTaskOptions, replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        do {
            if let policy = try options.permissionPolicy(), policy != reader.policy {
                throw POSIXError(.EINVAL)
            }
            reply(nil)
        } catch {
            reply(error)
        }
    }

    func unmount(replyHandler reply: @escaping @Sendable () -> Void) {
        reply()
    }

    func synchronize(flags: FSSyncFlags, replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        reply(nil)
    }

    func reclaimItem(_ item: FSItem, replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        (item as? Item)?.reclaim()
        reply(nil)
    }

    func lookupItem(named name: FSFileName, inDirectory directory: FSItem,
                    replyHandler reply: @escaping @Sendable (FSItem?, FSFileName?, Error?) -> Void) {
        guard let directory = directory as? Item else { return reply(nil, nil, POSIXError(.EINVAL)) }
        do {
            let inode = try reader.lookup(directory.inode, name: name)
            reply(item(inode, parent: directory.inode), name, nil)
        } catch {
            reply(nil, nil, error)
        }
    }

    private func attributes(_ request: FSItem.GetAttributesRequest, metadata: BtrfsMetadata,
                            inode: UInt64, parent: UInt64) throws -> FSItem.Attributes {
        let attrs = FSItem.Attributes()
        if request.isAttributeWanted(.fileID) { attrs.fileID = try identifier(inode) }
        if request.isAttributeWanted(.type) { attrs.type = metadata.itemType }
        if request.isAttributeWanted(.size) { attrs.size = metadata.size }
        // Use macOS noowners IDs and read-only modes. Local UID matches and
        // the Linux ACL mask must not override the reader's access decision.
        if request.isAttributeWanted(.mode) { attrs.mode = metadata.kind == BTRFS_FILE ? 0o444 : 0o555 }
        if request.isAttributeWanted(.uid) { attrs.uid = 99 }
        if request.isAttributeWanted(.gid) { attrs.gid = 99 }
        if request.isAttributeWanted(.linkCount) { attrs.linkCount = metadata.nlink }
        if request.isAttributeWanted(.accessTime) { attrs.accessTime = metadata.accessed.time }
        if request.isAttributeWanted(.modifyTime) { attrs.modifyTime = metadata.modified.time }
        if request.isAttributeWanted(.changeTime) { attrs.changeTime = metadata.changed.time }
        if metadata.has_created && request.isAttributeWanted(.birthTime) {
            attrs.birthTime = metadata.created.time
        }
        if request.isAttributeWanted(.parentID) {
            if inode == reader.root {
                attrs.parentID = .parentOfRoot
            } else if metadata.kind == BTRFS_DIRECTORY {
                // The directory may have been reached through a lookup of "..".
                do {
                    attrs.parentID = try identifier(reader.lookup(inode, name: FSFileName(string: "..")))
                } catch let error as POSIXError where error.code == .EACCES {
                    // A child that denies search must not hide its siblings.
                }
            } else if metadata.nlink == 1 {
                attrs.parentID = try identifier(parent)
            }
        }
        return attrs
    }

    func getAttributes(_ desiredAttributes: FSItem.GetAttributesRequest, of item: FSItem,
                       replyHandler reply: @escaping @Sendable (FSItem.Attributes?, Error?) -> Void) {
        guard let item = item as? Item else { return reply(nil, POSIXError(.EINVAL)) }
        do {
            let metadata = try reader.metadata(item.inode)
            reply(try attributes(desiredAttributes, metadata: metadata, inode: item.inode, parent: item.parent), nil)
        } catch {
            reply(nil, error)
        }
    }

    func enumerateDirectory(_ directory: FSItem, startingAt cookie: FSDirectoryCookie,
                            verifier: FSDirectoryVerifier, attributes request: FSItem.GetAttributesRequest?,
                            packer: FSDirectoryEntryPacker,
                            replyHandler reply: @escaping @Sendable (FSDirectoryVerifier, Error?) -> Void) {
        guard let directory = directory as? Item else { return reply(.initial, POSIXError(.EINVAL)) }
        do {
            let snapshot = try directory.entries(using: reader)
            try snapshot.enumerate(from: cookie.rawValue, dots: request == nil) { inode, name, next in
                let metadata = try reader.metadata(inode)
                let attrs = try request.map {
                    try attributes($0, metadata: metadata, inode: inode, parent: directory.inode)
                }
                let id = try identifier(inode)
                return packer.packEntry(name: name, itemType: metadata.itemType,
                                        itemID: id, nextCookie: FSDirectoryCookie(next), attributes: attrs)
            }
            // One nonzero directory version suffices for this immutable view.
            reply(FSDirectoryVerifier(1), nil)
        } catch {
            reply(.initial, error)
        }
    }

    func openItem(_ item: FSItem, modes: FSVolume.OpenModes,
                  replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        guard let item = item as? Item else { return reply(POSIXError(.EINVAL)) }
        guard !modes.contains(.write) else { return reply(POSIXError(.EROFS)) }
        do {
            if modes.contains(.read) { try reader.checkRead(item.inode) }
            reply(nil)
        } catch {
            reply(error)
        }
    }

    func closeItem(_ item: FSItem, modes: FSVolume.OpenModes,
                   replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        reply(nil)
    }

    func read(from item: FSItem, at offset: off_t, length: Int, into buffer: FSMutableFileDataBuffer,
              replyHandler reply: @escaping @Sendable (Int, Error?) -> Void) {
        guard let item = item as? Item else { return reply(0, POSIXError(.EINVAL)) }
        do {
            reply(try reader.read(item.inode, at: offset, length: length, into: buffer), nil)
        } catch {
            reply(0, error)
        }
    }

    func readSymbolicLink(_ item: FSItem,
                          replyHandler reply: @escaping @Sendable (FSFileName?, Error?) -> Void) {
        guard let item = item as? Item else { return reply(nil, POSIXError(.EINVAL)) }
        do {
            reply(try reader.readLink(item.inode), nil)
        } catch {
            reply(nil, error)
        }
    }

    func getXattr(named name: FSFileName, of item: FSItem,
                  replyHandler reply: @escaping @Sendable (Data?, Error?) -> Void) {
        guard let item = item as? Item else { return reply(nil, POSIXError(.EINVAL)) }
        do {
            reply(try reader.getXattr(item.inode, name: name), nil)
        } catch {
            reply(nil, error)
        }
    }

    func listXattrs(of item: FSItem,
                    replyHandler reply: @escaping @Sendable ([FSFileName]?, Error?) -> Void) {
        guard let item = item as? Item else { return reply(nil, POSIXError(.EINVAL)) }
        do {
            reply(try reader.listXattrs(item.inode), nil)
        } catch {
            reply(nil, error)
        }
    }

    func setXattr(named name: FSFileName, to value: Data?, on item: FSItem, policy: FSVolume.SetXattrPolicy,
                  replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        reply(POSIXError(.EROFS))
    }

    func write(contents: Data, to item: FSItem, at offset: off_t,
               replyHandler reply: @escaping @Sendable (Int, Error?) -> Void) {
        reply(0, POSIXError(.EROFS))
    }

    func setAttributes(_ newAttributes: FSItem.SetAttributesRequest, on item: FSItem,
                       replyHandler reply: @escaping @Sendable (FSItem.Attributes?, Error?) -> Void) {
        reply(nil, POSIXError(.EROFS))
    }

    func createItem(named name: FSFileName, type: FSItem.ItemType, inDirectory directory: FSItem,
                    attributes: FSItem.SetAttributesRequest,
                    replyHandler reply: @escaping @Sendable (FSItem?, FSFileName?, Error?) -> Void) {
        reply(nil, nil, POSIXError(.EROFS))
    }

    func createLink(to item: FSItem, named name: FSFileName, inDirectory directory: FSItem,
                    replyHandler reply: @escaping @Sendable (FSFileName?, Error?) -> Void) {
        reply(nil, POSIXError(.EROFS))
    }

    func createSymbolicLink(named name: FSFileName, inDirectory directory: FSItem,
                            attributes: FSItem.SetAttributesRequest, linkContents: FSFileName,
                            replyHandler reply: @escaping @Sendable (FSItem?, FSFileName?, Error?) -> Void) {
        reply(nil, nil, POSIXError(.EROFS))
    }

    func removeItem(_ item: FSItem, named name: FSFileName, fromDirectory directory: FSItem,
                    replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        reply(POSIXError(.EROFS))
    }

    func renameItem(_ item: FSItem, inDirectory sourceDirectory: FSItem, named sourceName: FSFileName,
                    to destinationName: FSFileName, inDirectory destinationDirectory: FSItem, overItem: FSItem?,
                    replyHandler reply: @escaping @Sendable (FSFileName?, Error?) -> Void) {
        reply(nil, POSIXError(.EROFS))
    }
}
