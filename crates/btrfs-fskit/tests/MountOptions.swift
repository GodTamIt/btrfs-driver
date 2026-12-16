// Compile with Extension/MountRequest.swift. No FSKit resource or signing needed.
@main
struct MountOptionsTests {
    static func main() throws {
        let initial = MountRequest()
        let plain = try initial.applying([], final: true)
        precondition(MountRequest.probe.ignoreLog && !plain.ignoreLog)
        precondition(!plain.writable && !plain.buffered && plain.subvolume == nil)

        let load = try initial.applying(["--rdonly", "-o", "subvolid=258,nosuid,nologreplay"])
        let activation = try load.applying(["-S", "258", "-P=act-as:uid=1;gid=2"])
        let selected = try activation.applying(["-o=subvol=258"], final: true)
        precondition(!selected.writable && selected.ignoreLog && selected.subvolume == 258)
        precondition(selected.policy == "act-as:uid=1;gid=2")
        let degraded = try initial.applying(["-o", "degraded,ro"], final: true)
        precondition(degraded.degraded && !plain.degraded && !degraded.writable)
        let zoned = try initial.applying(["-Z"]).applying(["-o", "ro,emulated-zoned"], final: true)
        precondition(zoned.emulatedZoned && !zoned.writable && !zoned.degraded)
        precondition(MountRequest.zonedProbe.emulatedZoned && !MountRequest.probe.emulatedZoned)
        let writer = try initial.applying(["-P=act-as:uid=1;gid=2"]).applying(["-W"], final: true)
        precondition(writer.writable && writer.policy == "act-as:uid=1;gid=2")
        let ordinary = try initial.applying(["-W"], final: true)
        precondition(ordinary.buffered)
        let synchronous = try initial.applying(["-Y"]).applying(["-W"], final: true)
        precondition(synchronous.writable && !synchronous.buffered)
        let buffered = try initial.applying(["--buffered"]).applying(["-W", "-S=5"], final: true)
        precondition(buffered.writable && buffered.buffered && buffered.subvolume == 5)
        let budget = try initial.applying(["-T", "512"]).applying(["-W", "-T=512"], final: true)
        precondition(budget.stagingMiB == 512)
        let short = try initial.applying(["-o", "-W,-B,-S=257"], final: true)
        precondition(short.writable && short.buffered && short.subvolume == 257)
        let fixed = try initial.applying(["-o", "rdonly,-S5,-P=act-as:uid=1;gid=2"], final: true)
        precondition(fixed.subvolume == 5 && fixed.policy == "act-as:uid=1;gid=2")

        func reject(_ options: [String], after prior: MountRequest = MountRequest()) {
            do {
                _ = try prior.applying(options, final: true)
                preconditionFailure("accepted \(options)")
            } catch is MountRequest.Failure {} catch { preconditionFailure("unexpected error: \(error)") }
        }
        for bad in ["subvol=path", "subvol=", "subvolid=+5", "subvolid=0", "subvolid=-1",
                    "subvolid=18446744073709551616", "subvolid=5,subvol=5", "subvoluuid=other",
                    "nologreplay=false", "--buffered", "-B", "-S"] {
            reject([bad])
        }
        let replay = try initial.applying(["-R"]).applying(["-W"], final: true)
        precondition(replay.writable && replay.replayLog && !replay.ignoreLog)
        reject(["-R"])
        reject(["-W", "-L", "-R"])
        reject(["-T=16"])
        reject(["-W", "-T=0"])
        reject(["-W", "-T=17592186044416"])
        reject(["-T=8"], after: budget)
        reject(["-Y"])
        reject(["-Y"], after: buffered)
        reject(["-B"], after: synchronous)
        reject(["-o", "rdonly,-S"])
        reject(["-o", "rdonly,-P"])
        reject(["subvol=259"], after: load)
        reject(["-W"], after: load)
        reject(["-W"], after: try initial.applying(["-L"]))
        reject(["-W"], after: try initial.applying(["-D"]))
        reject(["-W"], after: try initial.applying(["--rdonly"]))
        reject(["-W", "-P=mapped"])
        reject(["-Z", "-W"])
        reject(["-D"], after: zoned)
        reject(["-R"], after: writer)
        reject(["-P=permissive"], after: writer)
        reject(["-W", "-o", "unknown"])
        reject(["-P", "permissive"], after: selected)
    }
}
