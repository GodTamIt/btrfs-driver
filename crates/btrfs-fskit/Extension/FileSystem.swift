import Foundation
import FSKit

extension FSTaskOptions {
    /// A missing option inherits the policy from the previous lifecycle stage.
    func permissionPolicy() throws -> String? {
        var policy: String?
        var arguments = taskOptions.makeIterator()
        while let argument = arguments.next() {
            guard argument.hasPrefix("-P") else { continue }
            guard policy == nil else { throw POSIXError(.EINVAL) }
            if argument == "-P" {
                guard let value = arguments.next() else { throw POSIXError(.EINVAL) }
                policy = value
            } else {
                policy = String(argument.dropFirst(argument.hasPrefix("-P=") ? 3 : 2))
            }
        }
        return policy
    }
}

@main
struct BtrfsExtension: UnaryFileSystemExtension {
    var fileSystem: BtrfsFileSystem { BtrfsFileSystem() }
}

final class BtrfsFileSystem: FSUnaryFileSystem, FSUnaryFileSystemOperations {
    private let lock = NSLock()
    private var loadedDevice: String?

    func probeResource(resource: FSResource,
                       replyHandler reply: @escaping @Sendable (FSProbeResult?, Error?) -> Void) {
        guard let device = resource as? FSBlockDeviceResource else { return reply(.notRecognized, nil) }
        do {
            let reader = try Reader(device)
            let id = FSContainerIdentifier(uuid: reader.uuid)
            reply(.usable(name: reader.label, containerID: id), nil)
        } catch let error as POSIXError where error.code == .EINVAL || error.code == .ENOTSUP {
            reply(.notRecognized, nil)
        } catch {
            reply(nil, error)
        }
    }

    func loadResource(resource: FSResource, options: FSTaskOptions,
                      replyHandler reply: @escaping @Sendable (FSVolume?, Error?) -> Void) {
        guard let device = resource as? FSBlockDeviceResource else { return reply(nil, POSIXError(.ENODEV)) }
        // Force-loading bypasses recognition for formatting.
        guard !options.taskOptions.contains("-f") else { return reply(nil, POSIXError(.ENOTSUP)) }
        do {
            let volume = try ReadOnlyVolume(device: device, loadPolicy: options.permissionPolicy())
            try lock.withLock {
                guard loadedDevice == nil else { throw POSIXError(.EBUSY) }
                loadedDevice = device.bsdName
                containerStatus = .ready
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
                  loadedDevice == device.bsdName else { return false }
            loadedDevice = nil
            return true
        }
        reply(unloaded ? nil : POSIXError(.EINVAL))
    }
}
