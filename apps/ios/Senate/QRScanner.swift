import AVFoundation
import SwiftUI
import UIKit

/// The camera, reading the first QR code that holds a Senate pairing link
/// or code.
struct QRScanner: UIViewControllerRepresentable {
    let found: (String) -> Void

    func makeUIViewController(context _: Context) -> ScannerController {
        ScannerController(found: found)
    }

    func updateUIViewController(_: ScannerController, context _: Context) {}
}

final class ScannerController: UIViewController, AVCaptureMetadataOutputObjectsDelegate {
    private let session = AVCaptureSession()
    private let found: (String) -> Void
    private var done = false
    private var preview: AVCaptureVideoPreviewLayer?

    init(found: @escaping (String) -> Void) {
        self.found = found
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder _: NSCoder) { fatalError() }

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .black
        guard let camera = AVCaptureDevice.default(for: .video),
              let input = try? AVCaptureDeviceInput(device: camera),
              session.canAddInput(input) else {
            let label = UILabel()
            label.text = String(localized: "The camera is not available. Paste the code instead.")
            label.textColor = .white
            label.numberOfLines = 0
            label.textAlignment = .center
            label.frame = view.bounds.insetBy(dx: 24, dy: 0)
            label.autoresizingMask = [.flexibleWidth, .flexibleHeight]
            view.addSubview(label)
            return
        }
        session.addInput(input)
        let output = AVCaptureMetadataOutput()
        guard session.canAddOutput(output) else { return }
        session.addOutput(output)
        output.setMetadataObjectsDelegate(self, queue: .main)
        output.metadataObjectTypes = [.qr]
        let preview = AVCaptureVideoPreviewLayer(session: session)
        preview.videoGravity = .resizeAspectFill
        view.layer.addSublayer(preview)
        self.preview = preview
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        preview?.frame = view.bounds
    }

    /// The capture session starts and stops off the main thread, one at a
    /// time; it is only ever touched there after setup.
    private let queue = DispatchQueue(label: "ai.elata.senate.ios.scanner")

    override func viewWillAppear(_ animated: Bool) {
        super.viewWillAppear(animated)
        let session = UncheckedSendable(session)
        queue.async { session.value.startRunning() }
    }

    override func viewWillDisappear(_ animated: Bool) {
        super.viewWillDisappear(animated)
        let session = UncheckedSendable(session)
        queue.async { session.value.stopRunning() }
    }

    nonisolated func metadataOutput(
        _: AVCaptureMetadataOutput, didOutput objects: [AVMetadataObject], from _: AVCaptureConnection
    ) {
        let texts = objects.compactMap { ($0 as? AVMetadataMachineReadableCodeObject)?.stringValue }
        MainActor.assumeIsolated {
            guard !done, let text = texts.first(where: Self.looksLikePairing) else { return }
            done = true
            UINotificationFeedbackGenerator().notificationOccurred(.success)
            found(text)
        }
    }

    /// A `senate://pair?code=` link, or a bare code (base64url).
    nonisolated static func looksLikePairing(_ text: String) -> Bool {
        if text.lowercased().hasPrefix("senate://pair?code=") { return true }
        return text.count > 64 && text.allSatisfy { $0.isLetter || $0.isNumber || $0 == "-" || $0 == "_" }
    }
}
