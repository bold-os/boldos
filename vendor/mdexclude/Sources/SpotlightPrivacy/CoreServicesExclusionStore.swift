import Foundation

/// An exclusion store that calls the private CoreServices functions
/// that System Settings uses for Spotlight Search Privacy.
///
/// The functions are undocumented, so the store resolves them at run time
/// and reports `SpotlightPrivacyError.unavailable` if they are missing.
public struct CoreServicesExclusionStore: ExclusionStore {
    public static let defaultFrameworkPath =
        "/System/Library/Frameworks/CoreServices.framework/CoreServices"

    private typealias CopyExclusionList = @convention(c) () -> Unmanaged<CFTypeRef>?
    // BoldOS: the function returns a Boolean (one byte), not an Int32. Reading it as Int32 took the upper bits of the
    // register as well, which the ABI leaves undefined. Its value says nothing: it was false on every call on
    // macOS 27.2.1, also when the change was made. The caller verifies by reading the list back.
    private typealias SetExclusion = @convention(c) (CFString, UInt8) -> UInt8

    private let copyExclusionList: CopyExclusionList
    private let setExclusionFunction: SetExclusion
    private let readAttempts: Int

    public init(
        frameworkPath: String = defaultFrameworkPath,
        readAttempts: Int = 3
    ) throws(SpotlightPrivacyError) {
        guard let handle = dlopen(frameworkPath, RTLD_NOW) else {
            let reason = dlerror().map { String(cString: $0) } ?? "unknown error"
            throw .unavailable("cannot load \(frameworkPath): \(reason)")
        }
        // The handle stays open for the life of the process.
        guard let copy = dlsym(handle, "_MDCopyExclusionList") else {
            throw .unavailable("_MDCopyExclusionList is not in \(frameworkPath)")
        }
        guard let set = dlsym(handle, "_MDSetExclusion") else {
            throw .unavailable("_MDSetExclusion is not in \(frameworkPath)")
        }
        self.copyExclusionList = unsafeBitCast(copy, to: CopyExclusionList.self)  // sound: BoldOS: the C signature declared above
        self.setExclusionFunction = unsafeBitCast(set, to: SetExclusion.self)  // sound: BoldOS: the C signature declared above
        self.readAttempts = max(1, readAttempts)
    }

    public func exclusions() throws(SpotlightPrivacyError) -> [String] {
        var result: CFTypeRef?
        for attempt in 1...readAttempts {
            if let list = copyExclusionList() {
                result = list.takeRetainedValue()
                break
            }
            if attempt < readAttempts {
                usleep(useconds_t(100_000 * attempt))
            }
        }
        guard let result else {
            throw .readFailed("_MDCopyExclusionList returned NULL after \(readAttempts) attempt(s)")
        }
        guard CFGetTypeID(result) == CFArrayGetTypeID() else {
            throw .readFailed("_MDCopyExclusionList did not return a CFArray")
        }
        guard let paths = result as? [String] else {
            throw .readFailed("_MDCopyExclusionList returned an entry that is not a string")
        }
        return paths
    }

    public func setExclusion(_ path: String, excluded: Bool) throws(SpotlightPrivacyError) {
        // BoldOS: the return value is ignored (see SetExclusion). SearchPrivacy reads the list back.
        _ = setExclusionFunction(path as CFString, excluded ? 1 : 0)
    }
}
