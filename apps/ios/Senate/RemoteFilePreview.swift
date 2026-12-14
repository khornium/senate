import QuickLook
import SenateCore
import SwiftUI
import UIKit

/// A `file:` link in a session's conversation names a path on the machine
/// that runs the session, never on this device.
nonisolated enum RemoteFileLink {
    /// The absolute path a `file:` link names, without query or fragment
    /// (`#L12-L20`); nil for any other link or a relative path.
    static func path(_ href: String) -> String? {
        guard href.utf8.count < 4096, let url = URL(string: href), url.scheme?.lowercased() == "file",
              var parts = URLComponents(url: url, resolvingAgainstBaseURL: false)
        else { return nil }
        parts.fragment = nil
        parts.query = nil
        guard [nil, "", "localhost"].contains(parts.host?.lowercased()) else { return nil }
        let path = parts.percentEncodedPath.removingPercentEncoding ?? parts.path
        guard path.hasPrefix("/"), path.count > 1, !path.contains("\0") else { return nil }
        return path
    }
}

/// Opens a session's file named by a `file:` link: fetched from its
/// machine (`sessionFetchFile`) into a preview folder of its own, then
/// shown in Quick Look, whose toolbar shares it, saves it to Files or sends
/// it by AirDrop. What cannot be fetched (a folder, a file outside the
/// session's workspace and drops) has its path copied instead.
@Observable
final class RemoteFileOpener {
    /// The name being fetched now, and how far (nil before the first byte).
    private(set) var loading: String?
    private(set) var fraction: Double?
    @ObservationIgnored private var source: PreviewSource?
    /// Shows a fetched file; Quick Look when unset (tests set it).
    @ObservationIgnored var presenter: ((URL) -> Void)?

    /// The folder previews are fetched into; emptied before each.
    static var previewRoot: URL {
        FileManager.default.temporaryDirectory.appendingPathComponent("senate-preview", isDirectory: true)
    }

    func open(_ path: String, sessionId: String, store: CoreStore) {
        guard loading == nil else { return }
        guard let core = store.core else {
            store.banner = String(localized: "Not connected to a Mac.")
            return
        }
        let name = (path as NSString).lastPathComponent
        loading = name
        fraction = nil
        Task {
            defer {
                loading = nil
                fraction = nil
            }
            do {
                let dir = try Self.newPreviewDirectory()
                let listener = TransferProgress { got, total in
                    guard total > 0 else { return }
                    let f = Double(got) / Double(total)
                    Task { @MainActor in self.fraction = f }
                }
                let fetched = try await core.sessionFetchFile(sessionId: sessionId, remotePath: path,
                                                              destinationDir: dir.path, listener: listener)
                present(URL(fileURLWithPath: fetched.localPath))
            } catch {
                UIPasteboard.general.string = path
                store.banner = String(localized: "\(name) can't be opened here (\(store.describe(error))). Its path is copied.")
            }
        }
    }

    /// A new, empty preview folder (the previous previews go).
    private static func newPreviewDirectory() throws -> URL {
        let fm = FileManager.default
        try? fm.removeItem(at: previewRoot)
        let dir = previewRoot.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try fm.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    private func present(_ file: URL) {
        if let presenter { return presenter(file) }
        guard let top = Self.topViewController() else { return }
        let source = PreviewSource(file)
        self.source = source
        let preview = QLPreviewController()
        preview.dataSource = source
        top.present(preview, animated: true)
    }

    private static func topViewController() -> UIViewController? {
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        let window = scenes.flatMap(\.windows).first(where: \.isKeyWindow) ?? scenes.first?.windows.first
        var top = window?.rootViewController
        while let next = top?.presentedViewController { top = next }
        return top
    }
}

/// Quick Look's one item.
final class PreviewSource: NSObject, QLPreviewControllerDataSource {
    let file: URL
    init(_ file: URL) { self.file = file }

    func numberOfPreviewItems(in _: QLPreviewController) -> Int { 1 }
    func previewController(_: QLPreviewController, previewItemAt _: Int) -> any QLPreviewItem { file as NSURL }
}

/// The fetch under way, over the conversation.
struct RemoteFileHUD: View {
    let opener: RemoteFileOpener

    var body: some View {
        if let name = opener.loading {
            VStack(spacing: 10) {
                if let fraction = opener.fraction {
                    ProgressView(value: fraction).frame(width: 160)
                } else {
                    ProgressView()
                }
                Text("Opening \(name)…").font(.callout).lineLimit(1).truncationMode(.middle)
            }
            .padding(20)
            .frame(maxWidth: 260)
            .background(.regularMaterial, in: .rect(cornerRadius: 16))
            .transition(.opacity)
        }
    }
}
