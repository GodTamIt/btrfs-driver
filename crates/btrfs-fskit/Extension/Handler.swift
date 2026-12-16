#if FSKIT_HANDLER
import Foundation
import FSKit

@available(macOS 27, *)
final class HandlerVolume: BtrfsVolume, FSVolume.Handler, FSVolume.OpenCloseHandler,
                           FSVolume.ReadWriteHandler, FSVolume.XattrHandler,
                           FSVolume.PreallocateHandler, FSVolume.RenameHandler {
    // Handler results include attributes of several objects. A second mutation
    // must not retire a handle between the operation and its result snapshot.
    private let operations = DispatchQueue(label: "btrfs.results", attributes: .concurrent)

    private func perform<T>(_ reply: (T?, Error?) -> Void, writing: Bool = false,
                            _ body: (Reader) throws -> T?) {
        do {
            let result = try withReader(writing: writing) { reader in
                try operations.sync(flags: writing ? .barrier : []) { try body(reader) }
            }
            guard let result else { throw POSIXError(.EIO) }
            reply(result, nil)
        } catch { reply(nil, error) }
    }

    private func node(_ item: FSItem) throws -> Item {
        guard let item = item as? Item else { throw POSIXError(.EINVAL) }
        return item
    }

    private func snapshot(_ item: Item, _ result: FSVolumeHandlerResult.Type,
                          _ reader: Reader) throws -> FSItem.Attributes {
        try attributes(result.requestedAttributes, inode: item.inode, parent: item.parent, reader: reader)
    }

    // Last unlink retires an unopened inode. Keep its pre-removal metadata
    // for the result; an open orphan or surviving alias has live attributes.
    private func removed(_ item: Item, before: FSItem.Attributes, result: FSVolumeHandlerResult.Type,
                         reader: Reader) throws -> FSItem.Attributes {
        do { return try snapshot(item, result, reader) }
        catch let error as POSIXError where error.code == .ENOENT {
            before.linkCount = 0
            return before
        }
    }

    func activateVolume(options: FSTaskOptions,
                        replyHandler reply: @escaping @Sendable (FSActivateResult?, Error?) -> Void) {
        start(options: options) { root, error in
            guard let root, let result = FSActivateResult(rootItem: root) else {
                return reply(nil, error ?? POSIXError(.EIO))
            }
            reply(result, nil)
        }
    }

    func deactivateVolume(options: FSDeactivateOptions, replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        stop(options: options, replyHandler: reply)
    }

    func lookupItem(named name: FSFileName, in directory: FSItem, context: FSContext,
                    replyHandler reply: @escaping @Sendable (FSLookupItemResult?, Error?) -> Void) {
        perform(reply) { reader in
            let parent = try node(directory).inode
            let child = item(try reader.lookup(parent, name: name), parent: parent)
            return try FSLookupItemResult(foundItem: child, itemName: name,
                                          itemAttributes: snapshot(child, FSLookupItemResult.self, reader))
        }
    }

    func getAttributes(_ request: FSItem.GetAttributesRequest, of item: FSItem, context: FSContext,
                       replyHandler reply: @escaping @Sendable (FSGetAttributesResult?, Error?) -> Void) {
        perform(reply) { reader in
            let item = try node(item)
            return try FSGetAttributesResult(attributes: attributes(request, inode: item.inode,
                                                                    parent: item.parent, reader: reader))
        }
    }

    func setAttributes(_ request: FSItem.SetAttributesRequest, on item: FSItem, context: FSContext,
                       replyHandler reply: @escaping @Sendable (FSSetAttributesResult?, Error?) -> Void) {
        request.consumedAttributes = []
        perform(reply, writing: true) { reader in
            let item = try node(item)
            _ = try update(request, item: item, reader: reader)
            return try FSSetAttributesResult(attributes: snapshot(item, FSSetAttributesResult.self, reader), freeSpace: nil)
        }
    }

    func enumerateDirectory(_ directory: FSItem, startingAt cookie: FSDirectoryCookie,
                            verifier: FSDirectoryVerifier, attributes request: FSItem.GetAttributesRequest?,
                            packer: FSDirectoryEntryPacker, context: FSContext,
                            replyHandler reply: @escaping @Sendable (FSEnumerateDirectoryResult?, Error?) -> Void) {
        enumerate(directory, startingAt: cookie, verifier: verifier, attributes: request, packer: packer) { value, error in
            guard error == nil, let result = FSEnumerateDirectoryResult(verifier: value.rawValue) else {
                return reply(nil, error ?? POSIXError(.EIO))
            }
            reply(result, nil)
        }
    }

    func openItem(_ item: FSItem, modes: FSVolume.OpenModes, context: FSContext,
                  replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        do {
            try withReader(writing: modes.contains(.write)) { try $0.open(node(item).inode, modes: modes) }
            reply(nil)
        } catch { reply(error) }
    }

    func closeItem(_ item: FSItem, modes: FSVolume.OpenModes, context: FSContext,
                   replyHandler reply: @escaping @Sendable (Error?) -> Void) {
        do {
            try withReader { reader in
                try operations.sync(flags: .barrier) { try reader.close(node(item).inode, retaining: modes) }
            }
            reply(nil)
        } catch { reply(error) }
    }

    func read(from item: FSItem, at offset: off_t, length: Int, into buffer: FSMutableFileDataBuffer,
              replyHandler reply: @escaping @Sendable (FSReadFileResult?, Error?) -> Void) {
        perform(reply) { reader in
            let item = try node(item)
            let count = try reader.read(item.inode, at: offset, length: length, into: buffer)
            return try FSReadFileResult(bytesRead: count, itemAttributes: snapshot(item, FSReadFileResult.self, reader))
        }
    }

    func write(contents: Data, to item: FSItem, at offset: off_t,
               replyHandler reply: @escaping @Sendable (FSWriteFileResult?, Error?) -> Void) {
        perform(reply, writing: true) { reader in
            let item = try node(item)
            let count = try reader.write(item.inode, at: offset, contents: contents)
            return try FSWriteFileResult(bytesWritten: count, itemAttributes: snapshot(item, FSWriteFileResult.self, reader),
                                         freeSpace: nil)
        }
    }

    func readSymbolicLink(_ item: FSItem, context: FSContext,
                          replyHandler reply: @escaping @Sendable (FSReadSymlinkResult?, Error?) -> Void) {
        perform(reply) { reader in
            let item = try node(item)
            return try FSReadSymlinkResult(contents: reader.readLink(item.inode),
                                           symlinkAttributes: snapshot(item, FSReadSymlinkResult.self, reader))
        }
    }

    func createItem(named name: FSFileName, type: FSItem.ItemType, in directory: FSItem,
                    attributes: FSItem.SetAttributesRequest, context: FSContext,
                    replyHandler reply: @escaping @Sendable (FSCreateItemResult?, Error?) -> Void) {
        attributes.consumedAttributes = []
        perform(reply, writing: true) { reader in
            let parent = try node(directory)
            let child = try makeItem(name, type: type, in: parent, attributes: attributes, target: nil, reader: reader)
            return try FSCreateItemResult(newItem: child, newItemName: name,
                                          newItemAttributes: snapshot(child, FSCreateItemResult.self, reader),
                                          directoryAttributes: snapshot(parent, FSCreateItemResult.self, reader), freeSpace: nil)
        }
    }

    func createSymbolicLink(named name: FSFileName, in directory: FSItem, attributes: FSItem.SetAttributesRequest,
                            linkContents: FSFileName, context: FSContext,
                            replyHandler reply: @escaping @Sendable (FSCreateSymlinkResult?, Error?) -> Void) {
        attributes.consumedAttributes = []
        perform(reply, writing: true) { reader in
            let parent = try node(directory)
            let child = try makeItem(name, type: .symlink, in: parent, attributes: attributes,
                                     target: linkContents, reader: reader)
            return try FSCreateSymlinkResult(newItem: child, newItemName: name,
                                             newItemAttributes: snapshot(child, FSCreateSymlinkResult.self, reader),
                                             directoryAttributes: snapshot(parent, FSCreateSymlinkResult.self, reader), freeSpace: nil)
        }
    }

    func createLink(to item: FSItem, named name: FSFileName, in directory: FSItem, context: FSContext,
                    replyHandler reply: @escaping @Sendable (FSCreateLinkResult?, Error?) -> Void) {
        perform(reply, writing: true) { reader in
            let source = try node(item), parent = try node(directory)
            try reader.link(source.inode, parent: parent.inode, name: name)
            return try FSCreateLinkResult(linkName: name, linkAttributes: snapshot(source, FSCreateLinkResult.self, reader),
                                          directoryAttributes: snapshot(parent, FSCreateLinkResult.self, reader), freeSpace: nil)
        }
    }

    func removeItem(_ item: FSItem, named name: FSFileName, from directory: FSItem, context: FSContext,
                    replyHandler reply: @escaping @Sendable (FSRemoveItemResult?, Error?) -> Void) {
        perform(reply, writing: true) { reader in
            let item = try node(item), parent = try node(directory)
            let type = FSRemoveItemResult.self
            let before = try snapshot(item, type, reader)
            try reader.remove(item.inode, parent: parent.inode, name: name)
            return try FSRemoveItemResult(itemAttributes: removed(item, before: before, result: type, reader: reader),
                                          directoryAttributes: snapshot(parent, type, reader), freeSpace: nil)
        }
    }

    func renameItem(_ item: FSItem, inDirectory source: FSItem, named name: FSFileName, to newName: FSFileName,
                    inDirectory destination: FSItem, overItem: FSItem?, context: FSContext,
                    replyHandler reply: @escaping @Sendable (FSRenameItemResult?, Error?) -> Void) {
        rename(item, source, name, newName, destination, overItem, flags: 0, reply: reply)
    }

    #if FSKIT_RENAME_FLAGS
    @available(macOS 27.3, *)
    var supportedRenameFlags: FSVolume.RenameFlags { [.exclusive, .swap] }

    @available(macOS 27.3, *)
    func renameItem(_ item: FSItem, inDirectory source: FSItem, named name: FSFileName, to newName: FSFileName,
                    inDirectory destination: FSItem, overItem: FSItem?, flags: FSVolume.RenameFlags, context: FSContext,
                    replyHandler reply: @escaping @Sendable (FSRenameItemResult?, Error?) -> Void) {
        let operation: UInt32
        switch flags {
        case []: operation = 0
        case .exclusive: operation = BTRFS_RENAME_EXCLUSIVE
        case .swap: operation = BTRFS_RENAME_SWAP
        default: return reply(nil, POSIXError(.EINVAL))
        }
        rename(item, source, name, newName, destination, overItem, flags: operation, reply: reply)
    }
    #endif

    private func rename(_ item: FSItem, _ source: FSItem, _ name: FSFileName, _ newName: FSFileName,
                        _ destination: FSItem, _ overItem: FSItem?, flags: UInt32,
                        reply: (FSRenameItemResult?, Error?) -> Void) {
        perform(reply, writing: true) { reader in
            let item = try node(item), source = try node(source), destination = try node(destination)
            let type = FSRenameItemResult.self
            let old = try overItem.map(node)
            let before = try old.map { try snapshot($0, type, reader) }
            try reader.rename(item.inode, parent: source.inode, name: name, destination: destination.inode,
                              newName: newName, over: old?.inode, flags: flags)
            var over: FSItem.Attributes?
            if let old, let before { over = try removed(old, before: before, result: type, reader: reader) }
            return try FSRenameItemResult(newName: newName, renamedItemAttributes: snapshot(item, type, reader),
                                          sourceDirectoryAttributes: snapshot(source, type, reader),
                                          destinationDirectoryAttributes: snapshot(destination, type, reader),
                                          overItemAttributes: over, freeSpace: nil)
        }
    }

    func getXattr(named name: FSFileName, of item: FSItem, context: FSContext,
                  replyHandler reply: @escaping @Sendable (FSGetXattrResult?, Error?) -> Void) {
        perform(reply) { try FSGetXattrResult(xattrValue: $0.getXattr(node(item).inode, name: name)) }
    }

    func listXattrs(of item: FSItem, context: FSContext,
                    replyHandler reply: @escaping @Sendable (FSListXattrsResult?, Error?) -> Void) {
        perform(reply) { try FSListXattrsResult(xattrNames: $0.listXattrs(node(item).inode)) }
    }

    func setXattr(named name: FSFileName, to value: Data?, on item: FSItem, policy: FSVolume.SetXattrPolicy,
                  context: FSContext, replyHandler reply: @escaping @Sendable (FSSetXattrResult?, Error?) -> Void) {
        perform(reply, writing: true) { reader in
            try reader.setXattr(node(item).inode, name: name, value: value, policy: policy)
            return FSSetXattrResult(freeSpace: nil)
        }
    }

    func preallocateSpace(for item: FSItem, at offset: off_t, length: Int, flags: FSVolume.PreallocateFlags,
                          context: FSContext, replyHandler reply: @escaping @Sendable (FSPreallocateResult?, Error?) -> Void) {
        perform(reply, writing: true) { reader in
            let item = try node(item)
            guard flags.contains(.fromEOF), flags.isSubset(of: [.fromEOF, .all, .persist]) else {
                throw POSIXError(.ENOTSUP)
            }
            let count = try reader.preallocate(item.inode, length: length, persist: flags.contains(.persist))
            return try FSPreallocateResult(bytesAllocated: count, itemAttributes: snapshot(item, FSPreallocateResult.self, reader),
                                           freeSpace: nil)
        }
    }

    func setVolumeName(_ name: FSFileName, context: FSContext,
                       replyHandler reply: @escaping @Sendable (FSVolumeRenameResult?, Error?) -> Void) {
        perform(reply, writing: true) { try FSVolumeRenameResult(newName: setName(name, reader: $0)) }
    }
}
#endif
