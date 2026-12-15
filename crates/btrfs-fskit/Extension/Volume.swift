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

final class BtrfsVolume: FSVolume, FSVolume.Operations, FSVolume.OpenCloseOperations,
                         FSVolume.ReadWriteOperations, FSVolume.XattrOperations {
    private let device: FSBlockDeviceResource
    private let loadRequest: MountRequest
    private let uuid: UUID
    private let root: UInt64
    private let totalBytes: UInt64
    private let lifecycle = NSLock()
    private let requests = DispatchGroup()
    private var activation: MountRequest?
    private var reader: Reader?
    private var unloaded = false
    private let lock = NSLock()
    private let items = NSMapTable<NSNumber, Item>.strongToWeakObjects()

    init(device: FSBlockDeviceResource, request: MountRequest) throws {
        // Probe read-only until all three stages have supplied their options.
        let probe = try Reader(device)
        self.device = device
        loadRequest = request
        uuid = probe.uuid
        root = probe.root
        totalBytes = probe.totalBytes
        super.init(volumeID: FSVolume.Identifier(uuid: probe.uuid),
                   volumeName: FSFileName(string: probe.label))
    }

    var deviceName: String { device.bsdName }

    private var requiredOptions: FSVolume.MountOptions = []
    var requestedMountOptions: FSVolume.MountOptions {
        get {
            lifecycle.withLock {
                reader?.writable == true ? requiredOptions : requiredOptions.union(.readOnly)
            }
        }
        set { lifecycle.withLock { requiredOptions.formUnion(newValue) } }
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
        stats.totalBytes = totalBytes
        let free = (try? withReader(writing: true) { $0.availableBytes }) ?? 0
        stats.freeBytes = free
        stats.availableBytes = free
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
        if inode == root { return .rootDirectory }
        guard let id = FSItem.Identifier(rawValue: inode) else { throw POSIXError(.EOVERFLOW) }
        return id
    }

    func activate(options: FSTaskOptions,
                  replyHandler reply: @escaping @Sendable (FSItem?, Error?) -> Void) {
        do {
            let request = try loadRequest.applying(options)
            try lifecycle.withLock {
                guard !unloaded, activation == nil, reader == nil else { throw POSIXError(.EBUSY) }
                activation = request
            }
            reply(item(root, parent: root), nil)
        } catch {
            reply(nil, error)
        }
    }

    func deactivate(options: FSDeactivateOptions, replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        lifecycle.withLock {
            activation = nil
            drain()
        }
        reply(nil)
    }

    func mount(options: FSTaskOptions, replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        do {
            try lifecycle.withLock {
                guard let activation, !unloaded, reader == nil else { throw POSIXError(.EBUSY) }
                let request = try activation.applying(options)
                if request.writable && requiredOptions.contains(.readOnly) { throw POSIXError(.EROFS) }
                let mount = try Reader(device, request: request)
                guard mount.uuid == uuid, mount.root == root else { throw POSIXError(.EIO) }
                reader = mount
                self.activation = nil
            }
            reply(nil)
        } catch {
            reply(error)
        }
    }

    // Admission and teardown share the lifecycle lock, but completion never
    // needs it. Leave the group before replying: a reply can trigger unmount.
    private func withReader<T>(writing: Bool = false, _ body: (Reader) throws -> T) throws -> T {
        let mount = try lifecycle.withLock { () -> Reader in
            guard let reader else { throw POSIXError(.ENODEV) }
            if writing && requiredOptions.contains(.readOnly) { throw POSIXError(.EROFS) }
            requests.enter()
            return reader
        }
        defer { requests.leave() }
        return try body(mount)
    }

    private func drain() {
        requests.wait()
        reader = nil
        lock.withLock { items.removeAllObjects() }
    }

    func shutdown() {
        lifecycle.withLock {
            unloaded = true
            activation = nil
            drain()
        }
    }

    func unmount(replyHandler reply: @escaping @Sendable () -> Void) {
        // Successful mutations already include their durability barriers.
        lifecycle.withLock { drain() }
        reply()
    }

    func synchronize(flags: FSSyncFlags, replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        do {
            try withReader { try $0.sync() }
            reply(nil)
        } catch {
            reply(error)
        }
    }

    func reclaimItem(_ item: FSItem, replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        (item as? Item)?.reclaim()
        reply(nil)
    }

    func lookupItem(named name: FSFileName, inDirectory directory: FSItem,
                    replyHandler reply: @escaping @Sendable (FSItem?, FSFileName?, Error?) -> Void) {
        guard let directory = directory as? Item else { return reply(nil, nil, POSIXError(.EINVAL)) }
        do {
            let child = try withReader { reader in
                item(try reader.lookup(directory.inode, name: name), parent: directory.inode)
            }
            reply(child, name, nil)
        } catch {
            reply(nil, nil, error)
        }
    }

    private func attributes(_ request: FSItem.GetAttributesRequest, metadata: BtrfsMetadata,
                            inode: UInt64, parent: UInt64, reader: Reader) throws -> FSItem.Attributes {
        let attrs = FSItem.Attributes()
        if request.isAttributeWanted(.fileID) { attrs.fileID = try identifier(inode) }
        if request.isAttributeWanted(.type) { attrs.type = metadata.itemType }
        if request.isAttributeWanted(.size) { attrs.size = metadata.size }
        // Synthetic noowners IDs keep local UID matches and the Linux ACL
        // mask from overriding the mount's access policy.
        if request.isAttributeWanted(.mode) {
            attrs.mode = metadata.kind == BTRFS_FILE ? (reader.writable ? 0o666 : 0o444) : 0o555
        }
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
            if inode == root {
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
            let attrs = try withReader { reader in
                try attributes(desiredAttributes, metadata: reader.metadata(item.inode),
                               inode: item.inode, parent: item.parent, reader: reader)
            }
            reply(attrs, nil)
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
            try withReader { reader in
                let snapshot = try directory.entries(using: reader)
                try snapshot.enumerate(from: cookie.rawValue, dots: request == nil) { inode, name, next in
                    let metadata = try reader.metadata(inode)
                    let attrs = try request.map {
                        try attributes($0, metadata: metadata, inode: inode, parent: directory.inode, reader: reader)
                    }
                    let id = try identifier(inode)
                    return packer.packEntry(name: name, itemType: metadata.itemType,
                                            itemID: id, nextCookie: FSDirectoryCookie(next), attributes: attrs)
                }
            }
            // File data changes never invalidate directory cookies.
            reply(FSDirectoryVerifier(1), nil)
        } catch {
            reply(.initial, error)
        }
    }

    func openItem(_ item: FSItem, modes: FSVolume.OpenModes,
                  replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        guard let item = item as? Item else { return reply(POSIXError(.EINVAL)) }
        do {
            try withReader(writing: modes.contains(.write)) { reader in
                if modes.contains(.write) { try reader.checkWrite(item.inode) }
                if modes.contains(.read) { try reader.checkRead(item.inode) }
            }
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
            reply(try withReader { try $0.read(item.inode, at: offset, length: length, into: buffer) }, nil)
        } catch {
            reply(0, error)
        }
    }

    func readSymbolicLink(_ item: FSItem,
                          replyHandler reply: @escaping @Sendable (FSFileName?, Error?) -> Void) {
        guard let item = item as? Item else { return reply(nil, POSIXError(.EINVAL)) }
        do {
            reply(try withReader { try $0.readLink(item.inode) }, nil)
        } catch {
            reply(nil, error)
        }
    }

    func getXattr(named name: FSFileName, of item: FSItem,
                  replyHandler reply: @escaping @Sendable (Data?, Error?) -> Void) {
        guard let item = item as? Item else { return reply(nil, POSIXError(.EINVAL)) }
        do {
            reply(try withReader { try $0.getXattr(item.inode, name: name) }, nil)
        } catch {
            reply(nil, error)
        }
    }

    func listXattrs(of item: FSItem,
                    replyHandler reply: @escaping @Sendable ([FSFileName]?, Error?) -> Void) {
        guard let item = item as? Item else { return reply(nil, POSIXError(.EINVAL)) }
        do {
            reply(try withReader { try $0.listXattrs(item.inode) }, nil)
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
        guard let item = item as? Item else { return reply(0, POSIXError(.EINVAL)) }
        do {
            reply(try withReader(writing: true) { try $0.write(item.inode, at: offset, contents: contents) }, nil)
        } catch {
            reply(0, error)
        }
    }

    func setAttributes(_ newAttributes: FSItem.SetAttributesRequest, on item: FSItem,
                       replyHandler reply: @escaping @Sendable (FSItem.Attributes?, Error?) -> Void) {
        newAttributes.consumedAttributes = []
        guard let item = item as? Item else { return reply(nil, POSIXError(.EINVAL)) }
        do {
            try withReader(writing: true) { reader in
                guard reader.writable else { throw POSIXError(.EROFS) }
                let unsupported: [FSItem.Attribute] = [
                    .type, .mode, .uid, .gid, .flags, .linkCount, .fileID, .parentID, .allocSize,
                    .accessTime, .modifyTime, .changeTime, .birthTime, .backupTime, .addedTime,
                    .supportsLimitedXAttrs, .inhibitKernelOffloadedIO,
                ]
                guard newAttributes.isValid(.size), !unsupported.contains(where: newAttributes.isValid) else {
                    throw POSIXError(.ENOTSUP)
                }
                try reader.truncate(item.inode, size: newAttributes.size)
            }
            newAttributes.consumedAttributes = .size
            let attrs = FSItem.Attributes()
            attrs.size = newAttributes.size
            reply(attrs, nil)
        } catch {
            reply(nil, error)
        }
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
