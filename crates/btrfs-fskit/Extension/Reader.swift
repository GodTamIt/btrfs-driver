import Foundation
import FSKit

/// Cached and direct byte ranges cannot change on a resource across remounts.
final class TransferRanges {
    let handle = btrfs_fskit_ranges()

    deinit { btrfs_fskit_free_ranges(handle) }
}

private final class Device {
    let resource: FSBlockDeviceResource
    let released = DispatchGroup()
    private let submission = NSLock()

    init(_ resource: FSBlockDeviceResource) {
        self.resource = resource
    }

    func read(into bytes: UnsafeMutableRawBufferPointer, at offset: UInt64, direct: Bool) -> Bool {
        // Serialize calls into the resource, not the wait for a direct read.
        // Rust keeps this buffer live until we return, even on cancellation.
        if direct {
            guard let start = off_t(exactly: offset) else { return false }
            let length = bytes.count
            let done = DispatchSemaphore(value: 0)
            var complete = false
            submission.withLock {
                resource.read(into: bytes, startingAt: start, length: length) { count, error in
                    complete = error == nil && count == length
                    done.signal()
                }
            }
            done.wait()
            return complete
        }
        return submission.withLock {
            transfer(offset: offset, length: bytes.count) { start, range in
                try resource.metadataRead(into: UnsafeMutableRawBufferPointer(rebasing: bytes[range]),
                                          startingAt: start, length: range.count)
            }
        }
    }

    // The kernel buffer cache keys by offset, not length. Use the same disjoint
    // blocks for every access, including probes and reads after publication.
    func transfer(offset: UInt64, length: Int, block: (off_t, Range<Int>) throws -> Void) -> Bool {
        let size = 4096
        guard let start = off_t(exactly: offset), start % off_t(size) == 0, length % size == 0 else { return false }
        do {
            for index in stride(from: 0, to: length, by: size) {
                try block(start + off_t(index), index..<(index + size))
            }
            return true
        } catch {
            return false
        }
    }
}

private func readDevice(_ context: UnsafeMutableRawPointer, _ offset: UInt64,
                        _ buffer: UnsafeMutableRawPointer, _ length: Int, _ direct: Bool) -> Bool {
    let device = Unmanaged<Device>.fromOpaque(context).takeUnretainedValue()
    let bytes = UnsafeMutableRawBufferPointer(start: buffer, count: length)
    return device.read(into: bytes, at: offset, direct: direct)
}

private func writeDevice(_ context: UnsafeMutableRawPointer, _ offset: UInt64,
                         _ buffer: UnsafeRawPointer, _ length: Int, _ mode: BtrfsWriteMode) -> Bool {
    let device = Unmanaged<Device>.fromOpaque(context).takeUnretainedValue()
    guard device.resource.isWritable else { return false }
    let bytes = UnsafeRawBufferPointer(start: buffer, count: length)
    if mode == BTRFS_WRITE_DIRECT {
        guard let start = off_t(exactly: offset) else { return false }
        return (try? device.resource.write(from: bytes, startingAt: start, length: length)) == length
    }
    guard mode == BTRFS_WRITE_CACHED || mode == BTRFS_WRITE_DELAYED else { return false }
    return device.transfer(offset: offset, length: length) { start, range in
        let block = UnsafeRawBufferPointer(rebasing: bytes[range])
        if mode == BTRFS_WRITE_DELAYED {
            try device.resource.delayedMetadataWrite(from: block, startingAt: start, length: range.count)
        } else {
            try device.resource.metadataWrite(from: block, startingAt: start, length: range.count)
        }
    }
}

private func flushDevice(_ context: UnsafeMutableRawPointer) -> Bool {
    let device = Unmanaged<Device>.fromOpaque(context).takeUnretainedValue()
    guard device.resource.isWritable else { return false }
    do {
        try device.resource.metadataFlush()
        return true
    } catch {
        return false
    }
}

private func releaseDevice(_ context: UnsafeMutableRawPointer) {
    let device = Unmanaged<Device>.fromOpaque(context).takeRetainedValue()
    device.released.leave()
}

private func check(_ status: BtrfsStatus) throws {
    switch status {
    case BTRFS_OK: return
    case BTRFS_UNSUPPORTED: throw POSIXError(.ENOTSUP)
    case BTRFS_PERMISSION_DENIED: throw POSIXError(.EACCES)
    case BTRFS_INVALID_OPTION: throw POSIXError(.EINVAL)
    case BTRFS_READ_ONLY: throw POSIXError(.EROFS)
    case BTRFS_NO_SPACE: throw POSIXError(.ENOSPC)
    case BTRFS_EXISTS: throw POSIXError(.EEXIST)
    case BTRFS_NOT_EMPTY: throw POSIXError(.ENOTEMPTY)
    case BTRFS_BUSY: throw POSIXError(.EBUSY)
    case BTRFS_TOO_MANY_LINKS: throw POSIXError(.EMLINK)
    case BTRFS_QUOTA_EXCEEDED: throw POSIXError(.EDQUOT)
    case BTRFS_NOT_FOUND: throw POSIXError(.ENOENT)
    case BTRFS_NO_ATTRIBUTE: throw POSIXError(.ENOATTR)
    case BTRFS_NOT_DIRECTORY: throw POSIXError(.ENOTDIR)
    case BTRFS_IS_DIRECTORY: throw POSIXError(.EISDIR)
    case BTRFS_BAD_COOKIE: throw FSError(.invalidDirectoryCookie)
    default: throw POSIXError(.EIO)
    }
}

private extension FSFileName {
    func withBytes<T>(_ body: (BtrfsBytes) throws -> T) throws -> T {
        try data.withUnsafeBytes { bytes in
            guard !bytes.isEmpty, let address = bytes.baseAddress else { throw POSIXError(.EINVAL) }
            return try body(BtrfsBytes(data: address, length: bytes.count))
        }
    }
}

/// A reference to one immutable version of the directory, held while packing.
final class DirectorySnapshot {
    private let handle: OpaquePointer
    let verifier: FSDirectoryVerifier

    fileprivate init(volume: OpaquePointer, parent: UInt64, resume: UInt64) throws {
        var snapshot: OpaquePointer?
        var version: UInt64 = 0
        try check(btrfs_fskit_entries(volume, parent, resume, &version, &snapshot))
        guard let snapshot else { throw POSIXError(.EIO) }
        handle = snapshot
        verifier = FSDirectoryVerifier(version)
    }

    deinit {
        btrfs_fskit_free_entries(handle)
    }

    func enumerate(from start: UInt64, dots: Bool,
                   pack: (UInt64, BtrfsKind, FSFileName, UInt64) throws -> Bool) throws {
        // Reclaim can drop the item's reference while we copy a borrowed name.
        defer { withExtendedLifetime(self) {} }
        let skip: UInt64 = dots ? 0 : 2
        let (first, overflow) = start.addingReportingOverflow(skip)
        guard !overflow else { throw FSError(.invalidDirectoryCookie) }
        var index = first
        while true {
            var entry = BtrfsEntry()
            let status = btrfs_fskit_entry(handle, index, &entry)
            if status == BTRFS_END { return }
            try check(status)
            guard let name = entry.name else { throw POSIXError(.EIO) }
            let bytes = Data(bytes: name, count: entry.name_len)
            index += 1
            if try !pack(entry.inode, entry.kind, FSFileName(data: bytes), index - skip) { return }
        }
    }
}

/// A block resource never establishes that a zoned filesystem is an emulated image.
enum Source {
    case block(FSBlockDeviceResource, TransferRanges)
    case zoned(FSPathURLResource)

    func matches(_ resource: FSResource) -> Bool {
        switch self {
        case .block(let device, _): return (resource as? FSBlockDeviceResource)?.bsdName == device.bsdName
        case .zoned(let image): return (resource as? FSPathURLResource)?.url == image.url
        }
    }

    func probe() throws -> Reader {
        switch self {
        case .block: return try Reader(self, request: .probe)
        case .zoned: return try Reader(self, request: .zonedProbe)
        }
    }
}

private final class ImageAccess {
    let url: URL
    private let scoped: Bool

    init(_ url: URL) {
        self.url = url
        scoped = url.startAccessingSecurityScopedResource()
    }

    deinit { if scoped { url.stopAccessingSecurityScopedResource() } }
}

/// A mounted generation and the resource shared by its requests.
final class Reader {
    private let device: Device?
    private let image: ImageAccess?
    let fixedOwner: Bool
    private let handle: OpaquePointer
    private var closed = false
    let writable: Bool
    let pendingLog: Bool
    let degraded: Bool
    let root: UInt64
    let totalBytes: UInt64
    let uuid: UUID
    let label: String

    init(_ source: Source, request: MountRequest) throws {
        defer { withExtendedLifetime(source) {} }
        let policy = request.policy ?? "permissive"
        guard !policy.utf8.contains(0) else { throw POSIXError(.EINVAL) }
        writable = request.writable
        fixedOwner = policy.hasPrefix("act-as:")
        var info = BtrfsInfo()
        var options = BtrfsOptions(subvolume: request.subvolume ?? 0, ignore_log: request.ignoreLog,
                                   buffered: request.buffered, degraded: request.degraded,
                                   replay_log: request.replayLog,
                                   staging_mib: request.stagingMiB ?? 0)
        let status: BtrfsStatus
        switch source {
        case .zoned(let resource):
            guard request.emulatedZoned, !request.writable, !resource.isWritable, resource.url.isFileURL else {
                throw POSIXError(.ENOTSUP)
            }
            device = nil
            let access = ImageAccess(resource.url)
            image = access
            status = try access.url.withUnsafeFileSystemRepresentation { path in
                guard let path else { throw POSIXError(.EINVAL) }
                return policy.withCString { btrfs_fskit_open_zoned(path, $0, &options, &info) }
            }
        case .block(let resource, let ranges):
            guard !request.emulatedZoned else { throw POSIXError(.ENOTSUP) }
            image = nil
            let (size, overflow) = resource.blockCount.multipliedReportingOverflow(by: resource.blockSize)
            guard !overflow, size > 0, size <= Int64.max else { throw POSIXError(.EINVAL) }
            let device = Device(resource)
            self.device = device
            if request.writable {
                guard resource.isWritable else { throw POSIXError(.EROFS) }
                guard let sector = UInt32(exactly: resource.physicalBlockSize), sector > 0,
                      sector <= 4096, 4096 % sector == 0, 4096 % resource.blockSize == 0 else {
                    throw POSIXError(.ENOTSUP)
                }
                device.released.enter()
                let context = Unmanaged.passRetained(device).toOpaque()
                status = policy.withCString {
                    btrfs_fskit_open_writable(context, readDevice, writeDevice, flushDevice,
                                             releaseDevice, size, sector, $0, &options, ranges.handle, &info)
                }
                if status != BTRFS_OK { device.released.wait() }
            } else {
                let context = Unmanaged.passUnretained(device).toOpaque()
                status = policy.withCString {
                    btrfs_fskit_open_with_policy(context, readDevice, size, $0, &options, ranges.handle, &info)
                }
            }
        }
        // An unrecognized format is distinct from a device I/O error during probing.
        if status == BTRFS_CORRUPT { throw POSIXError(.EINVAL) }
        try check(status)
        guard let handle = info.handle else { throw POSIXError(.EIO) }
        self.handle = handle
        root = info.root
        pendingLog = info.pending_log
        degraded = info.degraded
        totalBytes = info.total_bytes
        uuid = UUID(uuid: info.uuid)
        let bytes = UnsafeRawBufferPointer(start: info.label, count: info.label_len)
        label = bytes.isEmpty ? "Btrfs" : String(decoding: bytes, as: UTF8.self)
    }

    // Called with admission stopped and all active requests drained.
    func finish() throws {
        guard !closed else { return }
        closed = true
        let status = btrfs_fskit_close(handle)
        // A cancelled publication can outlive the handle. Don't admit a new
        // mount until all callbacks have stopped using this resource.
        device?.released.wait()
        try check(status)
    }

    deinit {
        // A probe or rejected mount never reaches the volume's normal teardown.
        do { try finish() } catch { NSLog("btrfs: failed to close resource: %@", error.localizedDescription) }
    }

    var availableBytes: UInt64 {
        withExtendedLifetime(self) { btrfs_fskit_available_bytes(handle) }
    }

    func sync() throws {
        defer { withExtendedLifetime(self) {} }
        try check(btrfs_fskit_sync(handle))
    }

    func checkWrite(_ inode: UInt64) throws {
        defer { withExtendedLifetime(self) {} }
        try check(btrfs_fskit_check_write(handle, inode))
    }

    func write(_ inode: UInt64, at offset: off_t, contents: Data) throws -> Int {
        defer { withExtendedLifetime(self) {} }
        guard offset >= 0 else { throw POSIXError(.EINVAL) }
        if contents.isEmpty {
            try checkWrite(inode)
            return 0
        }
        return try contents.withUnsafeBytes { bytes in
            guard let address = bytes.baseAddress else { throw POSIXError(.EINVAL) }
            var count = 0
            try check(btrfs_fskit_write(handle, inode, UInt64(offset), address, bytes.count, &count))
            return count
        }
    }

    func setLabel(_ name: FSFileName) throws {
        defer { withExtendedLifetime(self) {} }
        try name.data.withUnsafeBytes { bytes in
            try check(btrfs_fskit_set_label(handle, BtrfsBytes(data: bytes.baseAddress, length: bytes.count)))
        }
    }

    func setAttributes(_ inode: UInt64, changes: inout BtrfsSetAttributes) throws {
        defer { withExtendedLifetime(self) {} }
        try check(btrfs_fskit_set_attributes(handle, inode, &changes))
    }

    func open(_ inode: UInt64, modes: FSVolume.OpenModes) throws {
        defer { withExtendedLifetime(self) {} }
        guard modes.isSubset(of: [.read, .write]) else { throw POSIXError(.ENOTSUP) }
        try check(btrfs_fskit_open_item(handle, inode, modes.contains(.read), modes.contains(.write)))
    }

    func close(_ inode: UInt64, retaining modes: FSVolume.OpenModes) throws {
        defer { withExtendedLifetime(self) {} }
        try check(btrfs_fskit_close_item(handle, inode, !modes.isEmpty))
    }

    func preallocate(_ inode: UInt64, length: Int, persist: Bool) throws -> Int {
        defer { withExtendedLifetime(self) {} }
        guard length > 0 else { throw POSIXError(.EINVAL) }
        var allocated: UInt64 = 0
        try check(btrfs_fskit_preallocate(handle, inode, UInt64(length), persist, &allocated))
        return Int(allocated)
    }

    func reclaim(_ inode: UInt64) {
        withExtendedLifetime(self) { btrfs_fskit_reclaim(handle, inode) }
    }

    func metadata(_ inode: UInt64) throws -> BtrfsMetadata {
        defer { withExtendedLifetime(self) {} }
        var result = BtrfsMetadata()
        try check(btrfs_fskit_metadata(handle, inode, &result))
        return result
    }

    func lookup(_ parent: UInt64, name: FSFileName) throws -> UInt64 {
        defer { withExtendedLifetime(self) {} }
        return try name.data.withUnsafeBytes { bytes in
            guard !bytes.isEmpty, let address = bytes.baseAddress else { throw POSIXError(.ENOENT) }
            var inode: UInt64 = 0
            try check(btrfs_fskit_lookup(handle, parent, address, bytes.count, &inode))
            return inode
        }
    }

    func snapshot(_ parent: UInt64, cookie: FSDirectoryCookie, verifier: FSDirectoryVerifier) throws -> DirectorySnapshot {
        defer { withExtendedLifetime(self) {} }
        let rewind = cookie.rawValue == FSDirectoryCookie.initial.rawValue
        guard rewind || verifier.rawValue != 0 else { throw FSError(.invalidDirectoryCookie) }
        return try DirectorySnapshot(volume: handle, parent: parent, resume: rewind ? 0 : verifier.rawValue)
    }

    func create(_ parent: UInt64, name: FSFileName, kind: BtrfsKind, attributes: BtrfsSetAttributes,
                target: FSFileName?) throws -> UInt64 {
        defer { withExtendedLifetime(self) {} }
        var attrs = attributes
        var inode: UInt64 = 0
        try name.withBytes { component in
            if let target {
                try target.withBytes { bytes in
                    var contents = bytes
                    try check(btrfs_fskit_create(handle, parent, component, kind, &attrs, &contents, &inode))
                }
            } else {
                try check(btrfs_fskit_create(handle, parent, component, kind, &attrs, nil, &inode))
            }
        }
        return inode
    }

    func link(_ inode: UInt64, parent: UInt64, name: FSFileName) throws {
        defer { withExtendedLifetime(self) {} }
        try name.withBytes { try check(btrfs_fskit_link(handle, inode, parent, $0)) }
    }

    func remove(_ inode: UInt64, parent: UInt64, name: FSFileName) throws {
        defer { withExtendedLifetime(self) {} }
        try name.withBytes { try check(btrfs_fskit_remove(handle, inode, parent, $0)) }
    }

    func rename(_ inode: UInt64, parent: UInt64, name: FSFileName, destination: UInt64,
                newName: FSFileName, over: UInt64?, flags: UInt32 = 0) throws {
        defer { withExtendedLifetime(self) {} }
        try name.withBytes { from in
            try newName.withBytes { to in
                if var over {
                    try check(btrfs_fskit_rename(handle, inode, parent, from, destination, to, &over, flags))
                } else {
                    try check(btrfs_fskit_rename(handle, inode, parent, from, destination, to, nil, flags))
                }
            }
        }
    }

    private func data(_ load: (UnsafeMutablePointer<BtrfsBytes>) -> BtrfsStatus) throws -> Data {
        defer { withExtendedLifetime(self) {} }
        var bytes = BtrfsBytes()
        try check(load(&bytes))
        defer { btrfs_fskit_free_bytes(bytes) }
        if bytes.length == 0 { return Data() }
        guard let address = bytes.data else { throw POSIXError(.EIO) }
        return Data(bytes: address, count: bytes.length)
    }

    func readLink(_ inode: UInt64) throws -> FSFileName {
        let target = try data { btrfs_fskit_read_link(handle, inode, $0) }
        return FSFileName(data: target)
    }

    func getXattr(_ inode: UInt64, name: FSFileName) throws -> Data {
        try name.data.withUnsafeBytes { bytes in
            guard !bytes.isEmpty, let address = bytes.baseAddress else { throw POSIXError(.ENOATTR) }
            return try data { btrfs_fskit_get_xattr(handle, inode, address, bytes.count, $0) }
        }
    }

    func setXattr(_ inode: UInt64, name: FSFileName, value: Data?, policy: FSVolume.SetXattrPolicy) throws {
        defer { withExtendedLifetime(self) {} }
        let operation: UInt32
        switch policy {
        case .alwaysSet: operation = BTRFS_XATTR_SET
        case .mustCreate: operation = BTRFS_XATTR_CREATE
        case .mustReplace: operation = BTRFS_XATTR_REPLACE
        case .delete: operation = BTRFS_XATTR_DELETE
        @unknown default: throw POSIXError(.ENOTSUP)
        }
        try name.data.withUnsafeBytes { bytes in
            guard !bytes.isEmpty, let address = bytes.baseAddress else { throw POSIXError(.EINVAL) }
            guard let value else {
                return try check(btrfs_fskit_set_xattr(handle, inode, address, bytes.count, nil, operation))
            }
            try value.withUnsafeBytes { data in
                var input = BtrfsBytes(data: data.baseAddress, length: data.count)
                try check(btrfs_fskit_set_xattr(handle, inode, address, bytes.count, &input, operation))
            }
        }
    }

    func listXattrs(_ inode: UInt64) throws -> [FSFileName] {
        let names = try data { btrfs_fskit_list_xattrs(handle, inode, $0) }
        return names.split(separator: 0).map { FSFileName(data: $0) }
    }

    func read(_ inode: UInt64, at offset: off_t, length: Int,
              into buffer: FSMutableFileDataBuffer) throws -> Int {
        defer { withExtendedLifetime(self) {} }
        guard offset >= 0, length >= 0, length <= buffer.length else { throw POSIXError(.EINVAL) }
        if length == 0 { return 0 }
        var count = 0
        let status = buffer.withUnsafeMutableBytes { bytes -> BtrfsStatus in
            guard length <= bytes.count, let address = bytes.baseAddress else { return BTRFS_IO }
            return btrfs_fskit_read(handle, inode, UInt64(offset), address, length, &count)
        }
        try check(status)
        return count
    }
}
