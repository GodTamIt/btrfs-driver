import Foundation
import FSKit

private extension BtrfsKind {
    var itemType: FSItem.ItemType {
        switch self {
        case BTRFS_FILE: return .file
        case BTRFS_DIRECTORY: return .directory
        case BTRFS_SYMLINK: return .symlink
        case BTRFS_FIFO: return .fifo
        case BTRFS_SOCKET: return .socket
        case BTRFS_CHARACTER: return .charDevice
        case BTRFS_BLOCK: return .blockDevice
        default: return .unknown
        }
    }
}

private extension BtrfsTimestamp {
    init(_ time: timespec) throws {
        guard let nanos = UInt32(exactly: time.tv_nsec) else { throw POSIXError(.EINVAL) }
        self.init(seconds: Int64(time.tv_sec), nanos: nanos)
    }

    var time: timespec { timespec(tv_sec: Int(seconds), tv_nsec: Int(nanos)) }
}

private extension BtrfsSetAttributes {
    init(_ request: FSItem.SetAttributesRequest, creating type: FSItem.ItemType? = nil) throws {
        if request.isValid(.type) && request.type != type { throw POSIXError(.EINVAL) }
        let readOnly: [FSItem.Attribute] = [
            .linkCount, .fileID, .parentID, .allocSize, .supportsLimitedXAttrs, .inhibitKernelOffloadedIO,
        ]
        guard !readOnly.contains(where: request.isValid) else { throw POSIXError(.EINVAL) }
        self.init()
        has_flags = request.isValid(.flags)
        if has_flags { flags = request.flags }
        has_mode = request.isValid(.mode)
        has_uid = request.isValid(.uid)
        has_gid = request.isValid(.gid)
        has_size = request.isValid(.size) && (type == nil || type == .file)
        has_accessed = request.isValid(.accessTime)
        has_modified = request.isValid(.modifyTime)
        has_changed = request.isValid(.changeTime)
        has_created = request.isValid(.birthTime)
        if has_mode { mode = request.mode }
        if has_uid { uid = request.uid }
        if has_gid { gid = request.gid }
        if has_size { size = request.size }
        if has_accessed { accessed = try BtrfsTimestamp(request.accessTime) }
        if has_modified { modified = try BtrfsTimestamp(request.modifyTime) }
        if has_changed { changed = try BtrfsTimestamp(request.changeTime) }
        if has_created {
            created = try BtrfsTimestamp(request.birthTime)
            // Btrfs reserves an all-zero birth time for an absent timestamp.
            has_created = created.seconds != 0 || created.nanos != 0
        }
    }

    var isEmpty: Bool {
        !has_flags && !has_mode && !has_uid && !has_gid && !has_size &&
            !has_accessed && !has_modified && !has_changed && !has_created
    }

    // The bridge canonicalizes flag aliases. Avoid a fallible read after publication.
    func result(for request: FSItem.SetAttributesRequest) -> FSItem.Attributes {
        let result = FSItem.Attributes()
        var consumed: FSItem.Attribute = []
        if has_flags {
            result.flags = flags
            consumed.insert(.flags)
        }
        if has_mode {
            result.mode = mode
            consumed.insert(.mode)
        }
        if has_uid {
            result.uid = uid
            consumed.insert(.uid)
        }
        if has_gid {
            result.gid = gid
            consumed.insert(.gid)
        }
        if has_size {
            result.size = size
            consumed.insert(.size)
        }
        if has_accessed {
            result.accessTime = accessed.time
            consumed.insert(.accessTime)
        }
        if has_modified {
            result.modifyTime = modified.time
            consumed.insert(.modifyTime)
        }
        if has_changed {
            result.changeTime = changed.time
            consumed.insert(.changeTime)
        }
        if has_created {
            result.birthTime = created.time
            consumed.insert(.birthTime)
        }
        request.consumedAttributes = consumed
        return result
    }
}

final class Item: FSItem {
    let inode: UInt64
    let parent: UInt64
    // FSKit assigns sequence numbers as attribute objects are populated. A read
    // of an older generation must not receive a newer number than an update.
    let attributeLock = NSLock()

    init(inode: UInt64, parent: UInt64) {
        self.inode = inode
        self.parent = parent
        super.init()
    }
}

// Export shared selectors without requiring the SDK to name CommonOperations.
class BtrfsVolume: FSVolume, FSVolume.PathConfOperations {
    let source: Source
    private let labelLock = NSLock()
    private let loadRequest: MountRequest
    private let uuid: UUID
    private let root: UInt64
    private let totalBytes: UInt64
    private let lifecycle = NSLock()
    private let requests = DispatchGroup()
    private var activation: MountRequest?
    private var reader: Reader?
    private var unloaded = false
    private var teardownError: Error?
    private let lock = NSLock()
    private let items = NSMapTable<NSNumber, Item>.strongToWeakObjects()

    static func load(source: Source, request: MountRequest) throws -> BtrfsVolume {
        #if FSKIT_HANDLER
        if #available(macOS 27, *) { return try HandlerVolume(source: source, request: request) }
        #endif
        return try OperationsVolume(source: source, request: request)
    }

    init(source: Source, request: MountRequest) throws {
        // Probe read-only until all three stages have supplied their options.
        let probe = try source.probe()
        self.source = source
        loadRequest = request
        uuid = probe.uuid
        root = probe.root
        totalBytes = probe.totalBytes
        super.init(volumeID: FSVolume.Identifier(uuid: probe.uuid),
                   volumeName: FSFileName(string: probe.label))
    }

    func setName(_ newName: FSFileName, reader: Reader) throws -> FSFileName {
        try labelLock.withLock {
            try reader.setLabel(newName)
            name = newName.data.isEmpty ? FSFileName(string: "Btrfs") : newName
            return name
        }
    }

    private var requiredOptions: FSVolume.MountOptions = []
    @objc var requestedMountOptions: FSVolume.MountOptions {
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

    @objc var supportedVolumeCapabilities: FSVolume.SupportedCapabilities {
        let capabilities = FSVolume.SupportedCapabilities()
        capabilities.caseFormat = .sensitive
        capabilities.supports64BitObjectIDs = true
        capabilities.supportsHardLinks = true
        capabilities.supportsSymbolicLinks = true
        capabilities.supportsSparseFiles = true
        capabilities.doesNotSupportSettingFilePermissions = lifecycle.withLock { reader?.writable != true }
        return capabilities
    }

    @objc var volumeStatistics: FSStatFSResult {
        let stats = FSStatFSResult(fileSystemTypeName: "btrfs")
        stats.blockSize = 4096
        stats.ioSize = 65536
        stats.totalBytes = totalBytes
        if let (free, writable) = try? withAccess({ ($0.availableBytes, $1) }) {
            stats.freeBytes = free
            stats.availableBytes = writable ? free : 0
        }
        return stats
    }

    // All live aliases of an inode must return the same FSItem. FSKit owns
    // those references; the cache must not extend their lifetime past reclaim.
    func item(_ inode: UInt64, parent: UInt64) -> Item {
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

    func start(options: FSTaskOptions,
               replyHandler reply: @escaping @Sendable (FSItem?, Error?) -> Void) {
        do {
            let request = try loadRequest.applying(options)
            try lifecycle.withLock {
                if let teardownError { throw teardownError }
                guard !unloaded, activation == nil, reader == nil else { throw POSIXError(.EBUSY) }
                activation = request
            }
            reply(item(root, parent: root), nil)
        } catch {
            reply(nil, error)
        }
    }

    func stop(options: FSDeactivateOptions, replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        let error = lifecycle.withLock {
            activation = nil
            return drain()
        }
        reply(error)
    }

    @objc(mountWithOptions:replyHandler:)
    func mount(options: FSTaskOptions, replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        do {
            try lifecycle.withLock {
                guard let activation, !unloaded, reader == nil else { throw POSIXError(.EBUSY) }
                let request = try activation.applying(options, final: true)
                if request.writable && requiredOptions.contains(.readOnly) { throw POSIXError(.EROFS) }
                let mount = try Reader(source, request: request)
                guard mount.uuid == uuid, mount.root == root else { throw POSIXError(.EIO) }
                if mount.degraded {
                    NSLog("btrfs: degraded read-only mount; absent devices may contain newer data")
                }
                if mount.pendingLog {
                    NSLog("btrfs: ignoring pending tree log; recent changes, including fsynced data, may be missing")
                }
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
    func withReader<T>(writing: Bool = false, _ body: (Reader) throws -> T) throws -> T {
        try withAccess { reader, writable in
            if writing && !writable { throw POSIXError(.EROFS) }
            return try body(reader)
        }
    }

    private func withAccess<T>(_ body: (Reader, Bool) throws -> T) throws -> T {
        let (mount, writable) = try lifecycle.withLock { () -> (Reader, Bool) in
            guard let reader else { throw POSIXError(.ENODEV) }
            requests.enter()
            return (reader, reader.writable && !requiredOptions.contains(.readOnly))
        }
        defer { requests.leave() }
        return try body(mount, writable)
    }

    // unmount has no error parameter. Report a failed barrier at the next
    // fallible lifecycle callback and never reactivate this session.
    private func drain() -> Error? {
        requests.wait()
        do {
            try reader?.finish()
        } catch {
            teardownError = error
            NSLog("btrfs: final synchronization failed: %@", error.localizedDescription)
        }
        reader = nil
        lock.withLock { items.removeAllObjects() }
        return teardownError
    }

    func shutdown() -> Error? {
        lifecycle.withLock {
            unloaded = true
            activation = nil
            return drain()
        }
    }

    @objc(unmountWithReplyHandler:)
    func unmount(replyHandler reply: @escaping @Sendable () -> Void) {
        lifecycle.withLock { _ = drain() }
        reply()
    }

    @objc(synchronizeWithFlags:replyHandler:)
    func synchronize(flags: FSSyncFlags, replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        do {
            try withReader { try $0.sync() }
            reply(nil)
        } catch {
            reply(error)
        }
    }

    @objc(reclaimItem:replyHandler:)
    func reclaimItem(_ item: FSItem, replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        if let item = item as? Item {
            // Unmount already drops all cached listings.
            try? withReader { $0.reclaim(item.inode) }
        }
        reply(nil)
    }
}

// The two generations use the same Objective-C read/write selectors with
// different reply types. Only the selected subclass may implement them.
final class OperationsVolume: BtrfsVolume, FSVolume.Operations, FSVolume.OpenCloseOperations,
                              FSVolume.ReadWriteOperations, FSVolume.XattrOperations,
                              FSVolume.PreallocateOperations, FSVolume.RenameOperations {
    func activate(options: FSTaskOptions, replyHandler reply: @escaping @Sendable (FSItem?, Error?) -> Void) {
        start(options: options, replyHandler: reply)
    }

    func deactivate(options: FSDeactivateOptions, replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        stop(options: options, replyHandler: reply)
    }

    func setVolumeName(_ name: FSFileName, replyHandler reply: @escaping @Sendable (FSFileName?, Error?) -> Void) {
        do {
            reply(try withReader(writing: true) { try setName(name, reader: $0) }, nil)
        } catch { reply(nil, error) }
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
}

extension BtrfsVolume {
    func update(_ request: FSItem.SetAttributesRequest, item: Item, reader: Reader) throws -> FSItem.Attributes {
        var changes = try BtrfsSetAttributes(request)
        return try item.attributeLock.withLock {
            if changes.has_size || changes.has_mode {
                let kind = try reader.metadata(item.inode).kind
                if kind != BTRFS_FILE { changes.has_size = false }
                if kind == BTRFS_SYMLINK { changes.has_mode = false }
            }
            if !changes.isEmpty { try reader.setAttributes(item.inode, changes: &changes) }
            return changes.result(for: request)
        }
    }

    func makeItem(_ name: FSFileName, type: FSItem.ItemType, in directory: Item,
                  attributes: FSItem.SetAttributesRequest, target: FSFileName?, reader: Reader) throws -> Item {
        let kind: BtrfsKind
        switch type {
        case .file: kind = BTRFS_FILE
        case .directory: kind = BTRFS_DIRECTORY
        case .symlink where target != nil: kind = BTRFS_SYMLINK
        case .fifo: kind = BTRFS_FIFO
        case .socket: kind = BTRFS_SOCKET
        default: throw POSIXError(.ENOTSUP)
        }
        var changes = try BtrfsSetAttributes(attributes, creating: type)
        if type == .fifo || type == .socket {
            // mknod assigns all four times in the creation transaction.
            changes.has_accessed = false
            changes.has_modified = false
            changes.has_changed = false
            changes.has_created = false
        }
        let inode = try reader.create(directory.inode, name: name, kind: kind, attributes: changes, target: target)
        var used: FSItem.Attribute = reader.fixedOwner ? [] : [.uid, .gid]
        if changes.has_flags { used.insert(.flags) }
        if changes.has_mode { used.insert(.mode) }
        if changes.has_size { used.insert(.size) }
        if changes.has_accessed { used.insert(.accessTime) }
        if changes.has_modified { used.insert(.modifyTime) }
        if changes.has_changed { used.insert(.changeTime) }
        if changes.has_created { used.insert(.birthTime) }
        if attributes.isValid(.type) { used.insert(.type) }
        attributes.consumedAttributes = used
        return item(inode, parent: directory.inode)
    }

    func attributes(_ request: FSItem.GetAttributesRequest, inode: UInt64, parent: UInt64,
                    reader: Reader) throws -> FSItem.Attributes {
        let owner = reader.writable ? item(inode, parent: parent) : nil
        owner?.attributeLock.lock()
        defer { owner?.attributeLock.unlock() }
        let metadata = try reader.metadata(inode)
        let attrs = FSItem.Attributes()
        if request.isAttributeWanted(.fileID) { attrs.fileID = try identifier(inode) }
        if request.isAttributeWanted(.type) { attrs.type = metadata.kind.itemType }
        if request.isAttributeWanted(.flags) { attrs.flags = metadata.flags }
        if request.isAttributeWanted(.size) { attrs.size = metadata.size }
        if request.isAttributeWanted(.allocSize) { attrs.allocSize = metadata.allocated }
        // Only writable mounts expose Unix ownership. Never enable set-ID execution.
        if request.isAttributeWanted(.mode) {
            attrs.mode = reader.writable ? metadata.mode & 0o1777 : (metadata.kind == BTRFS_FILE ? 0o444 : 0o555)
        }
        if request.isAttributeWanted(.uid) { attrs.uid = reader.writable ? metadata.uid : 99 }
        if request.isAttributeWanted(.gid) { attrs.gid = reader.writable ? metadata.gid : 99 }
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
            } else if reader.writable {
                // The bridge resolves directory parents in the same generation as the attributes.
                if metadata.parent != 0 { attrs.parentID = try identifier(metadata.parent) }
            } else if metadata.kind == BTRFS_DIRECTORY {
                // The directory may have been reached through a lookup of "..".
                do {
                    attrs.parentID = try identifier(reader.lookup(inode, name: FSFileName(string: "..")))
                } catch let error as POSIXError where error.code == .EACCES {
                    // A child that denies search must not hide its siblings.
                }
            } else if metadata.nlink == 1 && parent != 0 {
                attrs.parentID = try identifier(parent)
            }
        }
        return attrs
    }
}

extension OperationsVolume {
    func getAttributes(_ desiredAttributes: FSItem.GetAttributesRequest, of item: FSItem,
                       replyHandler reply: @escaping @Sendable (FSItem.Attributes?, Error?) -> Void) {
        guard let item = item as? Item else { return reply(nil, POSIXError(.EINVAL)) }
        do {
            let attrs = try withReader { reader in
                try attributes(desiredAttributes, inode: item.inode, parent: item.parent, reader: reader)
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
        enumerate(directory, startingAt: cookie, verifier: verifier, attributes: request, packer: packer, reply: reply)
    }
}

extension BtrfsVolume {
    func enumerate(_ directory: FSItem, startingAt cookie: FSDirectoryCookie,
                   verifier: FSDirectoryVerifier, attributes request: FSItem.GetAttributesRequest?,
                   packer: FSDirectoryEntryPacker, reply: @Sendable (FSDirectoryVerifier, Error?) -> Void) {
        guard let directory = directory as? Item else { return reply(.initial, POSIXError(.EINVAL)) }
        do {
            let version = try withReader { reader in
                let snapshot = try reader.snapshot(directory.inode, cookie: cookie, verifier: verifier)
                try snapshot.enumerate(from: cookie.rawValue, dots: request == nil) { inode, kind, name, next in
                    let attrs: FSItem.Attributes?
                    do {
                        attrs = try request.map {
                            try attributes($0, inode: inode, parent: directory.inode, reader: reader)
                        }
                    } catch let error as POSIXError where error.code == .ENOENT {
                        // The snapshot can outlive an unlinked child. Never substitute
                        // attributes from a new object that happens to have its name.
                        return true
                    }
                    let id = try identifier(inode)
                    return packer.packEntry(name: name, itemType: kind.itemType,
                                            itemID: id, nextCookie: FSDirectoryCookie(next), attributes: attrs)
                }
                return snapshot.verifier
            }
            reply(version, nil)
        } catch {
            reply(.initial, error)
        }
    }
}

extension OperationsVolume {
    func openItem(_ item: FSItem, modes: FSVolume.OpenModes,
                  replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        guard let item = item as? Item else { return reply(POSIXError(.EINVAL)) }
        do {
            try withReader(writing: modes.contains(.write)) { try $0.open(item.inode, modes: modes) }
            reply(nil)
        } catch {
            reply(error)
        }
    }

    func closeItem(_ item: FSItem, modes: FSVolume.OpenModes,
                   replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        guard let item = item as? Item else { return reply(POSIXError(.EINVAL)) }
        do {
            try withReader { try $0.close(item.inode, retaining: modes) }
            reply(nil)
        } catch {
            reply(error)
        }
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
        guard let item = item as? Item else { return reply(POSIXError(.EINVAL)) }
        do {
            try withReader(writing: true) { try $0.setXattr(item.inode, name: name, value: value, policy: policy) }
            reply(nil)
        } catch {
            reply(error)
        }
    }

    func preallocateSpace(for item: FSItem, at offset: off_t, length: Int,
                          flags: FSVolume.PreallocateFlags,
                          replyHandler reply: @escaping @Sendable (Int, Error?) -> Void) {
        guard let item = item as? Item else { return reply(0, POSIXError(.EINVAL)) }
        // fromEOF ignores the supplied offset. All supported requests are
        // all-or-nothing, but a Btrfs reservation need not be contiguous.
        guard flags.contains(.fromEOF), flags.isSubset(of: [.fromEOF, .all, .persist]) else {
            return reply(0, POSIXError(.ENOTSUP))
        }
        do {
            let count = try withReader(writing: true) { reader in
                try reader.preallocate(item.inode, length: length, persist: flags.contains(.persist))
            }
            reply(count, nil)
        } catch {
            reply(0, error)
        }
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
            let attrs = try withReader(writing: true) { try update(newAttributes, item: item, reader: $0) }
            reply(attrs, nil)
        } catch {
            reply(nil, error)
        }
    }

    private func create(_ name: FSFileName, type: FSItem.ItemType, in directory: FSItem,
                        attributes: FSItem.SetAttributesRequest, target: FSFileName?,
                        reply: @Sendable (FSItem?, FSFileName?, Error?) -> Void) {
        attributes.consumedAttributes = []
        guard let directory = directory as? Item else { return reply(nil, nil, POSIXError(.EINVAL)) }
        do {
            let child = try withReader(writing: true) { reader in
                try makeItem(name, type: type, in: directory, attributes: attributes, target: target, reader: reader)
            }
            reply(child, name, nil)
        } catch {
            reply(nil, nil, error)
        }
    }

    func createItem(named name: FSFileName, type: FSItem.ItemType, inDirectory directory: FSItem,
                    attributes: FSItem.SetAttributesRequest,
                    replyHandler reply: @escaping @Sendable (FSItem?, FSFileName?, Error?) -> Void) {
        create(name, type: type, in: directory, attributes: attributes, target: nil, reply: reply)
    }

    func createLink(to item: FSItem, named name: FSFileName, inDirectory directory: FSItem,
                    replyHandler reply: @escaping @Sendable (FSFileName?, Error?) -> Void) {
        guard let source = item as? Item, let directory = directory as? Item else {
            return reply(nil, POSIXError(.EINVAL))
        }
        do {
            try withReader(writing: true) { try $0.link(source.inode, parent: directory.inode, name: name) }
            reply(name, nil)
        } catch {
            reply(nil, error)
        }
    }

    func createSymbolicLink(named name: FSFileName, inDirectory directory: FSItem,
                            attributes: FSItem.SetAttributesRequest, linkContents: FSFileName,
                            replyHandler reply: @escaping @Sendable (FSItem?, FSFileName?, Error?) -> Void) {
        create(name, type: .symlink, in: directory, attributes: attributes, target: linkContents, reply: reply)
    }

    func removeItem(_ item: FSItem, named name: FSFileName, fromDirectory directory: FSItem,
                    replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        guard let item = item as? Item, let directory = directory as? Item else {
            return reply(POSIXError(.EINVAL))
        }
        do {
            try withReader(writing: true) { try $0.remove(item.inode, parent: directory.inode, name: name) }
            reply(nil)
        } catch {
            reply(error)
        }
    }

    func renameItem(_ item: FSItem, inDirectory sourceDirectory: FSItem, named sourceName: FSFileName,
                    to destinationName: FSFileName, inDirectory destinationDirectory: FSItem, overItem: FSItem?,
                    replyHandler reply: @escaping @Sendable (FSFileName?, Error?) -> Void) {
        guard let item = item as? Item, let source = sourceDirectory as? Item,
              let destination = destinationDirectory as? Item, overItem == nil || overItem is Item else {
            return reply(nil, POSIXError(.EINVAL))
        }
        do {
            try withReader(writing: true) { reader in
                try reader.rename(item.inode, parent: source.inode, name: sourceName,
                                  destination: destination.inode, newName: destinationName,
                                  over: (overItem as? Item)?.inode)
            }
            reply(destinationName, nil)
        } catch {
            reply(nil, error)
        }
    }
}
