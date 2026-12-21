import Darwin
import Foundation

enum DemoWorkspace {
    enum CopyError: LocalizedError {
        case occupied(URL)
        case invalidBundle

        var errorDescription: String? {
            switch self {
            case let .occupied(url): return String(localized: "路径已被占用：\(url.path)")
            case .invalidBundle: return String(localized: "应用包中的示例工作区无效")
            }
        }
    }

    static func bundledURL(in bundle: Bundle = .main) -> URL? {
        guard let url = bundle.url(forResource: "demo-workspace", withExtension: nil),
              (try? isWorkspace(url)) == true else { return nil }
        return url
    }

    static func prepare(destinationRoot: URL, bundledDemoURL: URL) throws -> URL {
        let files = FileManager.default
        let root = destinationRoot.standardizedFileURL
        try createRoot(root, using: files)
        let destination = root.appendingPathComponent("demo", isDirectory: true)
        if try entryMode(at: destination) != nil {
            guard try isWorkspace(destination) else { throw CopyError.occupied(destination) }
            return destination
        }

        guard try isWorkspace(bundledDemoURL) else { throw CopyError.invalidBundle }
        let staging = root.appendingPathComponent(".demo.tmp-\(UUID().uuidString)", isDirectory: true)
        try files.createDirectory(at: staging, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        defer { try? files.removeItem(at: staging) }
        try copyContents(from: bundledDemoURL, to: staging, using: files)

        if renamex_np(staging.path, destination.path, UInt32(RENAME_EXCL)) == 0 { return destination }
        let renameError = posixError()
        guard renameError.code == .EEXIST else { throw renameError }
        guard try isWorkspace(destination) else { throw CopyError.occupied(destination) }
        return destination
    }

    private static func createRoot(_ root: URL, using files: FileManager) throws {
        var parent = URL(fileURLWithPath: "/", isDirectory: true)
        for (index, component) in root.pathComponents.dropFirst().enumerated() {
            // macOS provides these two aliases for its private temporary directories.
            if index == 0 && (component == "tmp" || component == "var") {
                parent = URL(fileURLWithPath: "/private/\(component)", isDirectory: true)
            } else {
                parent.appendPathComponent(component, isDirectory: true)
            }
            if try entryMode(at: parent) == nil {
                do {
                    try files.createDirectory(at: parent, withIntermediateDirectories: false)
                } catch let error as CocoaError where error.code == .fileWriteFileExists {
                    // Another copy may have created the directory in the meantime.
                }
            }
            guard try entryMode(at: parent).map({ $0 & S_IFMT }) == S_IFDIR else {
                throw CopyError.occupied(parent)
            }
        }
    }

    private static func copyContents(from source: URL, to target: URL, using files: FileManager) throws {
        for child in try files.contentsOfDirectory(at: source, includingPropertiesForKeys: nil) {
            let copy = target.appendingPathComponent(child.lastPathComponent)
            guard let mode = try entryMode(at: child) else { throw CopyError.invalidBundle }
            switch mode & S_IFMT {
            case S_IFDIR:
                try files.createDirectory(at: copy, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
                try copyContents(from: child, to: copy, using: files)
            case S_IFREG:
                try files.copyItem(at: child, to: copy)
                guard fchmodat(AT_FDCWD, copy.path, mode & 0o777 | S_IWUSR, AT_SYMLINK_NOFOLLOW) == 0 else {
                    throw posixError()
                }
            default:
                throw CopyError.invalidBundle
            }
        }
    }

    private static func isWorkspace(_ url: URL) throws -> Bool {
        guard try entryMode(at: url).map({ $0 & S_IFMT }) == S_IFDIR else { return false }
        return try entryMode(at: url.appendingPathComponent("quant-bench.toml")).map { $0 & S_IFMT } == S_IFREG
    }

    private static func entryMode(at url: URL) throws -> mode_t? {
        var info = stat()
        if lstat(url.path, &info) == 0 { return info.st_mode }
        let error = posixError()
        if error.code == .ENOENT { return nil }
        throw error
    }

    private static func posixError() -> POSIXError {
        POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
    }
}
