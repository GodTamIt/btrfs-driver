import Foundation
import FSKit

// Rust may issue physical reads from different FSKit request threads. Don't
// rely on concurrent access to a single resource being safe.
private final class Device {
    let resource: FSBlockDeviceResource
    let lock = NSLock()

    init(_ resource: FSBlockDeviceResource) {
        self.resource = resource
    }
}

private func readDevice(_ context: UnsafeMutableRawPointer, _ offset: UInt64,
                        _ buffer: UnsafeMutableRawPointer, _ length: Int) -> Bool {
    // Reader retains Device through close. The Rust slice is exclusive only
    // until this synchronous callback returns; neither pointer escapes.
    let device = Unmanaged<Device>.fromOpaque(context).takeUnretainedValue()
    let bytes = UnsafeMutableRawBufferPointer(start: buffer, count: length)
    guard let start = off_t(exactly: offset) else { return false }
    return device.lock.withLock {
        do {
            let count = try device.resource.read(into: bytes, startingAt: start, length: length)
            return count == length
        } catch {
            return false
        }
    }
}

private func check(_ status: BtrfsStatus) throws {
    switch status {
    case BTRFS_OK: return
    case BTRFS_UNSUPPORTED: throw POSIXError(.ENOTSUP)
    case BTRFS_NOT_FOUND: throw POSIXError(.ENOENT)
    case BTRFS_NOT_DIRECTORY: throw POSIXError(.ENOTDIR)
    case BTRFS_IS_DIRECTORY: throw POSIXError(.EISDIR)
    case BTRFS_BAD_COOKIE: throw FSError(.invalidDirectoryCookie)
    default: throw POSIXError(.EIO)
    }
}

/// Owns a shared read view. No pointers borrowed from that view escape to FSKit.
final class Reader {
    private let device: Device
    private let handle: OpaquePointer
    let root: UInt64
    let totalBytes: UInt64
    let uuid: UUID
    let label: String

    init(_ resource: FSBlockDeviceResource) throws {
        let (size, overflow) = resource.blockCount.multipliedReportingOverflow(by: resource.blockSize)
        guard !overflow, size > 0, size <= Int64.max else { throw POSIXError(.EINVAL) }
        let device = Device(resource)
        var info = BtrfsInfo()
        try withExtendedLifetime(device) {
            let context = Unmanaged.passUnretained(device).toOpaque()
            let status = btrfs_fskit_open(context, readDevice, size, &info)
            // An unrecognized format at probe time isn't a device I/O error.
            if status == BTRFS_CORRUPT { throw POSIXError(.EINVAL) }
            try check(status)
        }
        guard let handle = info.handle else { throw POSIXError(.EIO) }
        self.device = device
        self.handle = handle
        root = info.root
        totalBytes = info.total_bytes
        uuid = UUID(uuid: info.uuid)
        let bytes = UnsafeRawBufferPointer(start: info.label, count: info.label_len)
        label = bytes.isEmpty ? "Btrfs" : String(decoding: bytes, as: UTF8.self)
    }

    deinit {
        withExtendedLifetime(device) { btrfs_fskit_close(handle) }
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

    func entry(_ parent: UInt64, at index: UInt64, dots: Bool) throws -> (UInt64, FSFileName)? {
        defer { withExtendedLifetime(self) {} }
        var entry = BtrfsEntry()
        let status = btrfs_fskit_entry(handle, parent, index, dots, &entry)
        if status == BTRFS_END { return nil }
        try check(status)
        guard let name = entry.name else { throw POSIXError(.EIO) }
        return (entry.inode, FSFileName(data: Data(bytes: name, count: entry.name_len)))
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
