import Foundation
import FSKit

/// FSKit can supply options at load, activation or mount. A read-only request
/// at any stage is binding and never overridden by a subsequent flag.
struct MountRequest {
    private(set) var policy: String?
    private(set) var writable = false
    private var readOnly = false
    private var unsupported = false

    func applying(_ options: FSTaskOptions) throws -> Self {
        var request = self
        var arguments = options.taskOptions.makeIterator()
        var policy: String?
        while let argument = arguments.next() {
            if argument.hasPrefix("-P") {
                guard policy == nil else { throw POSIXError(.EINVAL) }
                if argument == "-P" {
                    guard let value = arguments.next() else { throw POSIXError(.EINVAL) }
                    policy = value
                } else {
                    policy = String(argument.dropFirst(argument.hasPrefix("-P=") ? 3 : 2))
                }
                continue
            }
            let flags: String
            if argument == "-o" {
                guard let value = arguments.next() else { throw POSIXError(.EINVAL) }
                flags = value
            } else if argument.hasPrefix("-o") {
                flags = String(argument.dropFirst(argument.hasPrefix("-o=") ? 3 : 2))
            } else {
                flags = argument
            }
            for flag in flags.split(separator: ",", omittingEmptySubsequences: false) {
                switch flag {
                case "-W": request.writable = true
                case "--rdonly", "-r", "ro", "rdonly", "readonly", "read-only": request.readOnly = true
                case "-f": throw POSIXError(.ENOTSUP)
                case "rw", "nosuid", "nodev", "noexec", "nobrowse", "noowners": break
                default: request.unsupported = true
                }
            }
        }
        if let policy {
            guard request.policy == nil || request.policy == policy else { throw POSIXError(.EINVAL) }
            request.policy = policy
        }
        if request.writable {
            guard !request.readOnly else { throw POSIXError(.EROFS) }
            guard !request.unsupported, (request.policy ?? "permissive") == "permissive" else {
                throw POSIXError(.ENOTSUP)
            }
        }
        return request
    }
}

@main
struct BtrfsExtension: UnaryFileSystemExtension {
    var fileSystem: BtrfsFileSystem { BtrfsFileSystem() }
}

final class BtrfsFileSystem: FSUnaryFileSystem, FSUnaryFileSystemOperations {
    private let lock = NSLock()
    private var loaded: BtrfsVolume?
    private let partitions = NSMapTable<FSBlockDeviceResource, TransferRanges>(
        keyOptions: [.weakMemory, .objectPointerPersonality], valueOptions: .strongMemory)

    // Called under lock. A BSD device name can be reused for a different resource.
    private func ranges(for device: FSBlockDeviceResource) -> TransferRanges {
        if let existing = partitions.object(forKey: device) { return existing }
        let result = TransferRanges()
        partitions.setObject(result, forKey: device)
        return result
    }

    func probeResource(resource: FSResource,
                       replyHandler reply: @escaping @Sendable (FSProbeResult?, Error?) -> Void) {
        guard let device = resource as? FSBlockDeviceResource else { return reply(.notRecognized, nil) }
        do {
            let result = try lock.withLock { () -> FSProbeResult in
                guard loaded == nil else { throw POSIXError(.EBUSY) }
                let reader = try Reader(device, ranges: ranges(for: device))
                let id = FSContainerIdentifier(uuid: reader.uuid)
                return .usable(name: reader.label, containerID: id)
            }
            reply(result, nil)
        } catch let error as POSIXError where error.code == .EINVAL || error.code == .ENOTSUP {
            reply(.notRecognized, nil)
        } catch {
            reply(nil, error)
        }
    }

    func loadResource(resource: FSResource, options: FSTaskOptions,
                      replyHandler reply: @escaping @Sendable (FSVolume?, Error?) -> Void) {
        guard let device = resource as? FSBlockDeviceResource else { return reply(nil, POSIXError(.ENODEV)) }
        do {
            let request = try MountRequest().applying(options)
            let volume = try lock.withLock {
                guard loaded == nil else { throw POSIXError(.EBUSY) }
                let volume = try BtrfsVolume(device: device, ranges: ranges(for: device), request: request)
                loaded = volume
                containerStatus = .ready
                return volume
            }
            reply(volume, nil)
        } catch {
            reply(nil, error)
        }
    }

    func unloadResource(resource: FSResource, options: FSTaskOptions,
                        replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        let unloaded = lock.withLock {
            guard let device = resource as? FSBlockDeviceResource,
                  let volume = loaded, volume.deviceName == device.bsdName else { return false }
            volume.shutdown()
            loaded = nil
            return true
        }
        reply(unloaded ? nil : POSIXError(.EINVAL))
    }
}
