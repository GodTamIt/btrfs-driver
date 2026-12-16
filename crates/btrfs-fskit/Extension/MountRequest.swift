/// FSKit can supply options at load, activation or mount. A read-only request
/// at any stage is binding and never overridden by a subsequent flag.
struct MountRequest {
    enum Failure: Error { case invalid, readOnly, unsupported }

    private(set) var policy: String?
    private(set) var subvolume: UInt64?
    private(set) var stagingMiB: UInt64?
    private(set) var writable = false
    private var deferWrites: Bool?
    var buffered: Bool { writable && deferWrites != false }
    private(set) var ignoreLog = false
    private(set) var replayLog = false
    private(set) var degraded = false
    private(set) var emulatedZoned = false
    private var readOnly = false
    private var unsupported = false

    // Probing identifies a container. Never merge this choice into a mount.
    static let probe = MountRequest(ignoreLog: true, degraded: true)
    static let zonedProbe = MountRequest(ignoreLog: true, emulatedZoned: true)

    func applying(_ options: [String], final: Bool = false) throws -> Self {
        var request = self
        var arguments = options.makeIterator()
        var policy: String?
        var subvolume: UInt64?

        func select(_ value: Substring) throws {
            guard subvolume == nil, !value.isEmpty,
                  value.utf8.allSatisfy({ (48...57).contains($0) }),
                  let id = UInt64(value), id != 0 else { throw Failure.invalid }
            subvolume = id
        }

        func setBudget(_ value: Substring) throws {
            guard value.utf8.allSatisfy({ (48...57).contains($0) }),
                  let mib = UInt64(value), mib > 0, mib <= UInt64.max >> 20,
                  request.stagingMiB == nil || request.stagingMiB == mib else { throw Failure.invalid }
            request.stagingMiB = mib
        }

        func setPolicy(_ value: Substring) throws {
            guard policy == nil, !value.isEmpty, !value.utf8.contains(0) else { throw Failure.invalid }
            policy = String(value)
        }

        while let argument = arguments.next() {
            if argument == "-T" {
                guard let value = arguments.next() else { throw Failure.invalid }
                try setBudget(value[...])
                continue
            }
            if argument == "-P" || argument == "-S" {
                guard let value = arguments.next() else { throw Failure.invalid }
                if argument == "-P" { try setPolicy(value[...]) } else { try select(value[...]) }
                continue
            }
            let flags: String
            if argument == "-o" {
                guard let value = arguments.next() else { throw Failure.invalid }
                flags = value
            } else if argument.hasPrefix("-o") {
                flags = String(argument.dropFirst(argument.hasPrefix("-o=") ? 3 : 2))
            } else {
                flags = argument
            }
            for flag in flags.split(separator: ",", omittingEmptySubsequences: false) {
                switch flag {
                case "-W": request.writable = true
                case "-R": request.replayLog = true
                case "-D", "degraded", "--degraded": request.degraded = true
                case "-Z", "emulated-zoned", "--emulated-zoned": request.emulatedZoned = true
                case "-B", "--buffered":
                    guard request.deferWrites != false else { throw Failure.invalid }
                    request.deferWrites = true
                case "-Y", "--sync", "sync", "synchronous":
                    guard request.deferWrites != true else { throw Failure.invalid }
                    request.deferWrites = false
                case "-L", "nologreplay", "--nologreplay": request.ignoreLog = true
                case "--rdonly", "-r", "ro", "rdonly", "readonly", "read-only": request.readOnly = true
                case "-f": throw Failure.unsupported
                case "rw", "nosuid", "nodev", "noexec", "nobrowse", "noowners": break
                default:
                    let name = flag.hasPrefix("--") ? flag.dropFirst(2) : flag
                    if flag.hasPrefix("-T") {
                        let suffix = flag.dropFirst(2)
                        try setBudget(suffix.first == "=" ? suffix.dropFirst() : suffix)
                    } else if flag.hasPrefix("-S") || flag.hasPrefix("-P") {
                        let suffix = flag.dropFirst(2)
                        let value = suffix.first == "=" ? suffix.dropFirst() : suffix
                        if flag.hasPrefix("-P") { try setPolicy(value) } else { try select(value) }
                    } else if name.hasPrefix("subvolid=") || name.hasPrefix("subvol=") {
                        try select(name.drop(while: { $0 != "=" }).dropFirst())
                    } else if name.hasPrefix("subvol") || name.hasPrefix("nologreplay") || name.hasPrefix("buffered") {
                        throw Failure.unsupported
                    } else {
                        request.unsupported = true
                    }
                }
            }
        }
        if let policy {
            guard request.policy == nil || request.policy == policy else { throw Failure.invalid }
            request.policy = policy
        }
        if let subvolume {
            guard request.subvolume == nil || request.subvolume == subvolume else { throw Failure.invalid }
            request.subvolume = subvolume
        }
        if request.emulatedZoned && (request.degraded || request.writable) { throw Failure.unsupported }
        if request.writable {
            guard !request.readOnly else { throw Failure.readOnly }
            let policy = request.policy ?? "permissive"
            guard !request.ignoreLog, !request.degraded, !request.unsupported,
                  policy == "permissive" || (policy.hasPrefix("act-as:") && !request.replayLog) else {
                throw Failure.unsupported
            }
        } else if final && (request.replayLog || request.deferWrites != nil || request.stagingMiB != nil) {
            throw Failure.invalid
        }
        return request
    }
}
