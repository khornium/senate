import SenateCore
import SwiftUI
import UIKit

/// Pairing with a Mac: scan the QR code `senate setup remote pair --ios --qr`
/// shows there (or paste its code), then show the comparison code while
/// the Mac's administrator types it there. The device's key is made here
/// and kept in the keychain.
struct PairingView: View {
    @Environment(MachineStore.self) private var machines
    @Environment(Router.self) private var router
    @Environment(\.dismiss) private var dismiss

    let initialCode: String?

    @State private var code = ""
    @State private var deviceName = deviceSlug(UIDevice.current.name)
    @State private var scanning = false
    @State private var offer: PairingOfferView?
    @State private var problem: String?
    @State private var comparison: Comparison?
    @State private var pairing: Task<Void, Never>?

    struct Comparison: Equatable {
        let code: String
        let scopes: RemoteScopes
        /// nil: a permanent grant.
        let expires: Date?
    }

    var body: some View {
        Form {
            if let comparison {
                comparisonSection(comparison)
            } else {
                Section {
                    Button {
                        scanning = true
                    } label: {
                        Label(String(localized: "Scan the pairing QR code"), systemImage: "qrcode.viewfinder")
                    }
                    TextField(String(localized: "Or paste the pairing code"), text: $code, axis: .vertical)
                        .lineLimit(1...4)
                        .font(.footnote.monospaced())
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                } header: {
                    Text("Pair with a Mac")
                } footer: {
                    Text("On the Mac, run senate setup remote pair --ios --qr (add --app-speaker for desk decisions and approvals). Both devices must be on the same network.")
                }
                if let offer {
                    Section(String(localized: "The Mac")) {
                        LabeledContent(String(localized: "Address"), value: offer.at)
                        LabeledContent(String(localized: "Key")) {
                            Text(offer.hostPin.prefix(16)).font(.footnote.monospaced())
                        }
                    }
                }
                Section {
                    TextField(String(localized: "This device's name"), text: $deviceName)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                } footer: {
                    Text("Lowercase letters, digits and dashes; the Mac lists the device under it.")
                }
                Section {
                    Button(String(localized: "Pair")) { start() }
                        .disabled(offer == nil || deviceName.isEmpty || pairing != nil)
                }
            }
            if let problem {
                Section { Text(problem).foregroundStyle(.red) }
            }
        }
        .navigationTitle(String(localized: "Pair"))
        .toolbar {
            if !machines.machines.isEmpty {
                ToolbarItem(placement: .cancellationAction) {
                    Button(String(localized: "Cancel")) { close() }
                }
            }
        }
        .onChange(of: code) { inspect() }
        // A link opened (or scanned by the camera app) while this shows.
        .task(id: router.pairingCode ?? initialCode) {
            if let link = router.pairingCode ?? initialCode, code.isEmpty || link != code { code = link }
        }
        .task(id: offer?.hostPin) {
            if router.autoPair, offer != nil, pairing == nil, comparison == nil {
                router.autoPair = false
                start()
            }
        }
        .sheet(isPresented: $scanning) {
            NavigationStack {
                QRScanner { scanned in
                    code = scanned
                    scanning = false
                }
                .ignoresSafeArea()
                .navigationTitle(String(localized: "Scan"))
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button(String(localized: "Cancel")) { scanning = false }
                    }
                }
            }
        }
        .onDisappear { pairing?.cancel() }
    }

    private func comparisonSection(_ c: Comparison) -> some View {
        Section {
            Text(c.code)
                .font(.system(.title, design: .monospaced, weight: .semibold))
                .textSelection(.enabled)
                .frame(maxWidth: .infinity)
                .padding(.vertical, 8)
                .accessibilityLabel(c.code.map(String.init).joined(separator: " "))
            LabeledContent(String(localized: "Grant"), value: Machine.Scopes(c.scopes).summary)
            LabeledContent(String(localized: "Until"),
                           value: c.expires?.formatted(date: .abbreviated, time: .shortened) ?? String(localized: "Permanent"))
            HStack {
                ProgressView()
                Text("Waiting for the Mac…").foregroundStyle(.secondary)
            }
        } header: {
            Text("Comparison code")
        } footer: {
            Text("Type this code where the Mac's administrator command asks for it. Pairing ends in two minutes.")
        }
    }

    private func inspect() {
        problem = nil
        let trimmed = code.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { offer = nil; return }
        do {
            offer = try parseOfferCode(code: trimmed)
        } catch {
            offer = nil
            problem = String(localized: "That is not a pairing code.")
        }
    }

    private func start() {
        guard let offer else { return }
        let code = code.trimmingCharacters(in: .whitespacesAndNewlines)
        let name = deviceSlug(deviceName)
        problem = nil
        pairing = Task {
            let listener = EnrollEvents()
            let comparisons = Task { @MainActor in
                for await c in listener.stream {
                    comparison = Comparison(code: c.0, scopes: c.1, expires: c.2.map { Date(timeIntervalSince1970: TimeInterval($0)) })
                }
            }
            defer { comparisons.cancel() }
            do {
                let device = try await enrollRemote(code: code, deviceName: name, listener: listener)
                try machines.add(Machine(enrolled: device, name: offer.at))
                router.pairingCode = nil
                close()
            } catch {
                comparison = nil
                problem = (error as? CoreError).map { e in
                    switch e {
                    case let .Invalid(m), let .Failed(m), let .Setup(m): m
                    default: e.localizedDescription
                    }
                } ?? error.localizedDescription
            }
            pairing = nil
        }
    }

    private func close() {
        router.pairing = false
        dismiss()
    }
}

/// The comparison code, from the core's thread to the view.
nonisolated final class EnrollEvents: EnrollListener {
    let stream: AsyncStream<(String, RemoteScopes, Int64?)>
    private let continuation: AsyncStream<(String, RemoteScopes, Int64?)>.Continuation

    init() {
        (stream, continuation) = AsyncStream.makeStream()
    }

    func onComparison(code: String, scopes: RemoteScopes, expires: Int64?) {
        continuation.yield((code, scopes, expires))
    }
}
