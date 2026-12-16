import Foundation
import FSKit

extension MountRequest {
    func applying(_ options: FSTaskOptions, final: Bool = false) throws -> Self {
        do {
            return try applying(options.taskOptions, final: final)
        } catch Failure.invalid {
            throw POSIXError(.EINVAL)
        } catch Failure.readOnly {
            throw POSIXError(.EROFS)
        } catch Failure.unsupported {
            throw POSIXError(.ENOTSUP)
        }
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
                let reader = try Reader(device, ranges: ranges(for: device), request: .probe)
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
        let error = lock.withLock { () -> Error? in
            guard let device = resource as? FSBlockDeviceResource,
                  let volume = loaded, volume.deviceName == device.bsdName else { return POSIXError(.EINVAL) }
            let error = volume.shutdown()
            loaded = nil
            return error
        }
        reply(error)
    }
}
