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
    private func source(for resource: FSResource) throws -> Source {
        if let image = resource as? FSPathURLResource, image.url.isFileURL, !image.isWritable {
            return .zoned(image)
        }
        guard let device = resource as? FSBlockDeviceResource else { throw POSIXError(.ENOTSUP) }
        if let existing = partitions.object(forKey: device) { return .block(device, existing) }
        let ranges = TransferRanges()
        partitions.setObject(ranges, forKey: device)
        return .block(device, ranges)
    }

    func probeResource(resource: FSResource,
                       replyHandler reply: @escaping @Sendable (FSProbeResult?, Error?) -> Void) {
        do {
            let result = try lock.withLock { () -> FSProbeResult in
                guard loaded == nil else { throw POSIXError(.EBUSY) }
                let reader = try source(for: resource).probe()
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
        do {
            let request = try MountRequest().applying(options)
            let volume = try lock.withLock {
                guard loaded == nil else { throw POSIXError(.EBUSY) }
                let volume = try BtrfsVolume.load(source: source(for: resource), request: request)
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
            guard let volume = loaded, volume.source.matches(resource) else { return POSIXError(.EINVAL) }
            let error = volume.shutdown()
            loaded = nil
            return error
        }
        reply(error)
    }
}
